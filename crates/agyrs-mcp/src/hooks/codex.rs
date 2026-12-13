//! Codex lifecycle adapter. A native patch is checkpointed once in each affected root.

use super::payload::{self, ResolvedHookContext};
use super::{
    PENDING_TTL, PendingHookState, capture_pending, check_hook_policy, cleanup_stale_pending_files,
    collect_safe_session_roots, normalize_root_key, now_unix_ms, publish_post_edit_notice,
    resolve_safe_hook_state_dir, run_hook_pre_invocation_with, run_session_start,
    write_json_atomic,
};
use agyrs_core::paths::{canonicalize_best_effort, resolve_checked_path};
use agyrs_core::rev::sha256_hex;
use agyrs_edits::{commit_external_batch, external_batch_transaction};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

fn context(phase: &str, messages: Vec<String>) -> Value {
    if messages.is_empty() {
        return json!({});
    }
    json!({"hookSpecificOutput": {
        "hookEventName": phase, "additionalContext": messages.join("\n")
    }})
}

fn messages(raw: &str) -> Vec<String> {
    let Ok(payload) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    payload["injectSteps"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|step| step.pointer("/systemMessage/systemMessage")?.as_str())
        .filter(|message| !message.trim().is_empty())
        .map(str::to_owned)
        .collect()
}

fn deny(reason: &str) -> Value {
    json!({"hookSpecificOutput": {
        "hookEventName":"PreToolUse", "permissionDecision":"deny", "permissionDecisionReason": reason
    }})
}

#[derive(Default)]
struct Group {
    targets: Vec<ResolvedHookContext>,
    renames: Vec<(PathBuf, PathBuf)>,
}

fn groups(
    event: &Value,
    cwd: &Path,
    command: &str,
    session: Option<&str>,
) -> Result<BTreeMap<PathBuf, Group>, String> {
    let declared = payload::extract_workspace_strings(event);
    let mut groups = BTreeMap::<PathBuf, Group>::new();
    let mut seen = HashSet::new();
    let mut update = None;
    for line in command.lines() {
        let Some((op, raw)) = line.split_once(": ") else {
            continue;
        };
        if !matches!(
            op,
            "*** Add File" | "*** Update File" | "*** Delete File" | "*** Move to"
        ) || raw.trim().is_empty()
        {
            continue;
        }
        // Codex paths are relative to the call cwd even if a nested root has a file of the same name.
        let path = resolve_checked_path(raw.trim(), cwd)?;
        let mut target = payload::resolve_hook_context(
            &path.to_string_lossy(),
            cwd.to_str(),
            &declared,
            session.map(str::to_owned),
            None,
        )
        .ok_or_else(|| format!("Cannot resolve patch target {}", path.display()))?;
        target.ws_root = canonicalize_best_effort(&target.ws_root);
        let root = target.ws_root.clone();
        let group = groups.entry(root.clone()).or_default();
        if op == "*** Move to"
            && let Some((source_root, source_path)) = update.take()
            && source_root == root
        {
            group.renames.push((source_path, path.clone()));
        }
        update = (op == "*** Update File").then(|| (root, path.clone()));
        // Match the journal's Windows identity for non-ASCII case-only renames.
        if seen.insert(normalize_root_key(&path).to_lowercase()) {
            group.targets.push(target);
        }
    }
    Ok(groups)
}

struct Batch<'a> {
    root: &'a Path,
    session: Option<&'a str>,
    dir: PathBuf,
    pending: PathBuf,
    id: Option<&'a str>,
}

impl Batch<'_> {
    fn load(&self, group: &Group) -> Result<Vec<PendingHookState>, String> {
        let raw =
            fs::read(&self.pending).map_err(|err| format!("missing pre-edit snapshot ({err})"))?;
        let states: Vec<PendingHookState> =
            serde_json::from_slice(&raw).map_err(|err| err.to_string())?;
        if states.len() != group.targets.len()
            || states.iter().zip(&group.targets).any(|(state, target)| {
                state.ws_root != self.root
                    || state.conversation_id.as_deref() != self.session
                    || state.target_path != state.before_snapshot.path
                    || super::normalized_target_key(&state.target_path)
                        != super::normalized_target_key(&target.target_path)
                    || now_unix_ms().saturating_sub(state.created_at_ms)
                        > PENDING_TTL.as_millis() as u64
            })
        {
            return Err("expired or incomplete pre-edit snapshots".into());
        }
        Ok(states)
    }

    fn recorded(&self) -> Result<Option<u64>, String> {
        match self.id {
            Some(id) => external_batch_transaction(self.root, self.session, id),
            None => Ok(None),
        }
    }

    async fn handle(&self, group: &Group, pre: bool) -> Result<Option<u64>, String> {
        if let Some(tx) = self.recorded()? {
            return Ok(Some(tx));
        }
        if pre {
            cleanup_stale_pending_files(&self.dir);
            if self.id.is_some() && self.load(group).is_ok() {
                return Ok(None);
            }
            let states = group
                .targets
                .iter()
                .map(capture_pending)
                .collect::<Result<Vec<_>, _>>()?;
            write_json_atomic(&self.pending, &states).map_err(|err| err.to_string())?;
            return Ok(None);
        }
        // Retain snapshots through a failed commit. A retry checks the durable call ID first.
        let states = match self.load(group) {
            Ok(states) => states,
            // A concurrent PostToolUse may already have committed and retired the snapshots.
            Err(error) => return self.recorded()?.map(Some).ok_or(error),
        };
        let snapshots = states
            .iter()
            .map(|state| state.before_snapshot.clone())
            .collect::<Vec<_>>();
        let tx =
            commit_external_batch(self.root, self.session, self.id, &snapshots, &group.renames)?;
        let _ = fs::remove_file(&self.pending);
        for state in states {
            publish_post_edit_notice(&self.dir, self.session, &state, None).await;
        }
        Ok(Some(tx))
    }
}

async fn patch(event: &Value, session: Option<&str>, phase: &str) -> Value {
    if event["tool_name"] != "apply_patch"
        || event["tool_target_is_remote"] == true
        || event["review_only"] == true
    {
        return json!({});
    }
    let (Some(command), Some(cwd)) = (
        event["tool_input"]["command"].as_str(),
        event["cwd"]
            .as_str()
            .map(Path::new)
            .filter(|path| path.is_absolute()),
    ) else {
        return json!({});
    };
    let pre = phase == "PreToolUse";
    let failed = !pre
        && (payload::hook_failed(&event["error"]) || event["tool_response"]["success"] == false);
    let groups = match groups(event, cwd, command, session) {
        Ok(groups) => groups,
        Err(err) if pre => return deny(&err),
        Err(err) => {
            return context(
                phase,
                vec![format!("[agyrs] partial patch checkpoint: {err}")],
            );
        }
    };
    if pre {
        for (root, group) in &groups {
            let dir = resolve_safe_hook_state_dir(Some(root), None);
            for target in &group.targets {
                if let Err(err) = check_hook_policy(target, dir.as_deref()) {
                    return deny(&err);
                }
            }
        }
    }
    let call = event["tool_use_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let id = call.map(|s| sha256_hex(s.as_bytes()));
    let command_hash = sha256_hex(command.as_bytes());
    let mut report = Vec::new();
    for (root, group) in &groups {
        if !pre {
            let paths: Vec<_> = group
                .targets
                .iter()
                .map(|target| &target.target_path)
                .collect();
            crate::ipc::client::notify_external_writes_in_dir(root, &paths, None).await;
        }
        let Some(dir) = resolve_safe_hook_state_dir(Some(root), None) else {
            report.push(format!(
                "[agyrs] {}: partial checkpoint (storage unavailable)",
                root.display()
            ));
            continue;
        };
        let key = sha256_hex(
            json!([normalize_root_key(root), session, id, command_hash])
                .to_string()
                .as_bytes(),
        );
        let pending = dir.join(format!("patch-{key}.json"));
        if failed {
            let _ = fs::remove_file(pending);
            report.push(format!(
                "[agyrs] {}: partial patch (host reported failure, check disk before retrying)",
                root.display()
            ));
            continue;
        }
        let batch = Batch {
            root,
            session,
            dir,
            pending,
            id: id.as_deref(),
        };
        match batch.handle(group, pre).await {
            Ok(Some(tx)) if !pre && groups.len() > 1 => {
                report.push(format!("[agyrs] {}: t{tx:03}", root.display()));
            }
            Ok(_) => {}
            Err(err) => report.push(format!(
                "[agyrs] {}: partial patch checkpoint ({err})",
                root.display()
            )),
        }
    }
    if !pre && session.is_some() {
        let raw = run_hook_pre_invocation_with(&event.to_string(), None, None).await;
        report.extend(messages(&raw));
    }
    context(phase, report)
}

async fn run(mut event: Value) -> Value {
    let session = event["session_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
        .map(str::to_owned);
    if let Some(session) = &session {
        event["conversationId"] = json!(session);
    }
    match event["hook_event_name"].as_str().unwrap_or_default() {
        "SessionStart" => {
            let raw = event.to_string();
            let roots = collect_safe_session_roots(&event);
            let (snapshot, ()) = tokio::join!(
                run_session_start(&raw, &roots),
                crate::ipc::client::notify_session_start(&roots, session.as_deref()),
            );
            context("SessionStart", messages(&snapshot))
        }
        "UserPromptSubmit" if session.is_some() => {
            event["invocationNum"] = json!(0);
            let raw = run_hook_pre_invocation_with(&event.to_string(), None, None).await;
            context("UserPromptSubmit", messages(&raw))
        }
        phase @ ("PreToolUse" | "PostToolUse") => patch(&event, session.as_deref(), phase).await,
        _ => json!({}),
    }
}

pub(crate) async fn run_cli() -> String {
    let raw =
        payload::read_hook_stdin(Duration::from_millis(1500), payload::HOOK_TOOL_STDIN_CAP).await;
    match serde_json::from_str(raw.trim_start_matches('\u{feff}').trim()) {
        Ok(event) => run(event).await.to_string(),
        Err(_) => deny("Incomplete Codex hook event. Retry with a smaller patch.").to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn case_only_moves_and_repeated_headers_share_one_target() {
        let root = std::env::current_dir().unwrap();
        let patch = "*** Update File: Ä.txt\n*** Move to: ä.txt\n*** Update File: ./Ä.txt\n";
        let result = groups(&json!({}), &root, patch, None).unwrap();
        let group = result.values().next().unwrap();
        assert_eq!(group.targets.len(), 1);
        assert_eq!(group.renames, [(root.join("Ä.txt"), root.join("ä.txt"))]);
    }
}
