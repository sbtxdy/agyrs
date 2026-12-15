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
use agyrs_edits::{
    ExternalBeforeSnapshot, commit_external_batch, environment_session_id,
    external_batch_transaction,
};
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

fn invalid_patch(phase: &str, reason: &str) -> Value {
    if phase == "PreToolUse" {
        return deny(reason);
    }
    context(
        phase,
        vec![format!("[agyrs] partial patch checkpoint: {reason}")],
    )
}

#[derive(Default)]
struct Group {
    targets: Vec<ResolvedHookContext>,
    renames: Vec<(PathBuf, PathBuf)>,
}

impl Group {
    fn deduplicate_snapshots(&mut self) {
        let mut seen = HashSet::new();
        self.targets
            .retain(|target| seen.insert(ExternalBeforeSnapshot::path_key(&target.target_path)));
    }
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
        // Keep each spelling for the policy check and cache invalidation.
        if seen.insert(path) {
            group.targets.push(target);
        }
    }
    if groups.is_empty() {
        return Err("apply_patch tool_input.command contains no file operations".into());
    }
    Ok(groups)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PatchStage {
    Before,
    Failed,
    After,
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
                    || !state.before_snapshot.matches_path(&target.target_path)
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

    fn handle(&self, group: &Group, stage: PatchStage) -> Result<Option<u64>, String> {
        if stage == PatchStage::Failed {
            // A partial host write can be followed by a corrected PostToolUse. Leave the
            // original snapshots available until their existing PENDING_TTL expires.
            return Err("host reported failure, check disk before retrying".into());
        }
        if let Some(tx) = self.recorded()? {
            return Ok(Some(tx));
        }
        if stage == PatchStage::Before {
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
            publish_post_edit_notice(&self.dir, self.session, &state);
        }
        Ok(Some(tx))
    }
}

fn single_root_receipt_enabled() -> bool {
    match agyrs_core::env_flags::read_optional_env_bool("AGYRS_CODEX_PATCH_RECEIPT") {
        Ok(setting) => setting.unwrap_or(true),
        Err(error) => {
            eprintln!("[agyrs-hook] {error}");
            true
        }
    }
}

const MAX_PENDING_ROOTS: usize = 4;

async fn notify_patch_roots<F>(
    groups: &BTreeMap<PathBuf, Group>,
    notify: impl Fn(PathBuf, Vec<PathBuf>) -> F,
) where
    F: Future<Output = ()> + Send + 'static,
{
    let mut roots = groups.iter();
    let mut pending = tokio::task::JoinSet::new();
    loop {
        for (root, group) in roots.by_ref().take(MAX_PENDING_ROOTS - pending.len()) {
            let paths = group
                .targets
                .iter()
                .map(|target| target.target_path.clone())
                .collect();
            pending.spawn(notify(root.clone(), paths));
        }
        match pending.join_next().await {
            Some(Ok(())) => {}
            Some(Err(error)) => eprintln!("[agyrs-hook] cache invalidation failed: {error}"),
            None => break,
        }
    }
}

async fn patch(event: &Value, session: Option<&str>, phase: &str, invalidate_only: bool) -> Value {
    if event["tool_name"] != "apply_patch"
        || event["tool_target_is_remote"] == true
        || event["review_only"] == true
    {
        return json!({});
    }
    let Some(command) = event["tool_input"]["command"]
        .as_str()
        .filter(|command| !command.trim().is_empty())
    else {
        return invalid_patch(phase, "apply_patch requires a non-empty tool_input.command");
    };
    let Some(cwd) = event["cwd"]
        .as_str()
        .map(Path::new)
        .filter(|path| path.is_absolute())
    else {
        return json!({});
    };
    let stage = if phase == "PreToolUse" {
        PatchStage::Before
    } else if payload::hook_failed(&event["error"]) || event["tool_response"]["success"] == false {
        PatchStage::Failed
    } else {
        PatchStage::After
    };
    let mut groups = match groups(event, cwd, command, session) {
        Ok(groups) => groups,
        Err(err) => return invalid_patch(phase, &err),
    };
    if stage == PatchStage::Before {
        for (root, group) in &groups {
            let dir = resolve_safe_hook_state_dir(Some(root), None);
            for target in &group.targets {
                if let Err(err) = check_hook_policy(target, dir.as_deref()) {
                    return deny(&err);
                }
            }
        }
    } else {
        // A failed or truncated patch can still have written files in several roots.
        notify_patch_roots(&groups, |root, paths| async move {
            crate::ipc::client::notify_external_writes(&root, &paths).await;
        })
        .await;
    }
    if invalidate_only {
        // A complete redelivery can still use the original pre-edit snapshots.
        return incomplete(Some(phase));
    }
    let call = event["tool_use_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let id = call.map(|s| sha256_hex(s.as_bytes()));
    let command_hash = sha256_hex(command.as_bytes());
    let mut report = Vec::new();
    let multiple_roots = groups.len() > 1;
    for (root, group) in &mut groups {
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
        let batch = Batch {
            root,
            session,
            dir,
            pending,
            id: id.as_deref(),
        };
        group.deduplicate_snapshots();
        match batch.handle(group, stage) {
            Ok(Some(tx)) if stage == PatchStage::After => {
                if multiple_roots {
                    report.push(format!("[agyrs] {}: t{tx:03}", root.display()));
                } else if single_root_receipt_enabled() {
                    let count = group.targets.len();
                    let unit = if count == 1 { "file" } else { "files" };
                    report.push(format!(
                        "[agyrs] t{tx:03} · {count} {unit} · checkpoint recorded"
                    ));
                }
            }
            Ok(_) => {}
            Err(err) => report.push(format!(
                "[agyrs] {}: partial patch checkpoint ({err})",
                root.display()
            )),
        }
    }
    if stage != PatchStage::Before && session.is_some() {
        let raw = run_hook_pre_invocation_with(&event.to_string(), None, None).await;
        report.extend(messages(&raw));
    }
    context(phase, report)
}

async fn run(mut event: Value, invalidate_only: bool) -> Value {
    let session = event["session_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
        .map(str::to_owned)
        .or_else(environment_session_id);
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
        phase @ ("PreToolUse" | "PostToolUse") => {
            patch(&event, session.as_deref(), phase, invalidate_only).await
        }
        _ => json!({}),
    }
}

// Only consume complete key/value pairs. A quoted string or nested object in patch
// text must never supply a hook name, workspace, or call ID for the outer event.
fn object_prefix(raw: &str) -> (Value, Option<(String, &str)>) {
    let mut fields = json!({});
    let mut rest = raw.strip_prefix('{').unwrap_or_default();
    loop {
        let mut keys = serde_json::Deserializer::from_str(rest).into_iter::<String>();
        let Some(Ok(key)) = keys.next() else { break };
        let Some(value) = rest[keys.byte_offset()..].trim_start().strip_prefix(':') else {
            break;
        };
        let mut values = serde_json::Deserializer::from_str(value).into_iter::<Value>();
        let Some(Ok(field)) = values.next() else {
            return (fields, Some((key, value.trim_start())));
        };
        fields[key] = field;
        let Some(next) = value[values.byte_offset()..].trim_start().strip_prefix(',') else {
            break;
        };
        rest = next;
    }
    (fields, None)
}

fn incomplete(phase: Option<&str>) -> Value {
    match phase {
        Some("PreToolUse") => deny("Incomplete Codex hook event. Retry with a smaller patch."),
        Some("PostToolUse") => context(
            "PostToolUse",
            vec!["[agyrs] partial patch checkpoint (awaiting complete PostToolUse)".into()],
        ),
        _ => json!({}),
    }
}

async fn run_input(raw: &str, expected: Option<&str>) -> Value {
    let raw = raw.trim_start_matches('\u{feff}').trim();
    let error = match serde_json::from_str::<Value>(raw) {
        Ok(event) => {
            if !event.is_object() || expected.is_some_and(|phase| event["hook_event_name"] != phase)
            {
                return incomplete(expected);
            }
            return run(event, false).await;
        }
        Err(error) => error,
    };
    let (mut event, unfinished) = object_prefix(raw);
    let name = event["hook_event_name"].as_str();
    let phase = expected.or(name);
    if !error.is_eof()
        || phase != Some("PostToolUse")
        || name.is_some_and(|name| name != "PostToolUse")
        || !event["tool_input"]["command"].is_string()
        || !event["tool_name"].is_string()
        || !event["cwd"].is_string()
    {
        return incomplete(phase);
    }
    // The response can dwarf the patch. Only trust an explicit outcome if the
    // response was cut short, e.g. after `success` and inside a large output.
    let mut incomplete_metadata = false;
    if let Some((key, value)) = unfinished {
        match key.as_str() {
            "tool_response" => event["tool_response"] = object_prefix(value).0,
            "error" | "tool_use_id" | "session_id" => incomplete_metadata = true,
            _ => {}
        }
    }
    let unknown =
        !event["tool_response"]["success"].is_boolean() && !payload::hook_failed(&event["error"]);
    event["hook_event_name"] = json!("PostToolUse");
    run(event, incomplete_metadata || unknown).await
}

pub(crate) async fn run_cli(expected: Option<&str>) -> String {
    let raw =
        payload::read_hook_stdin(Duration::from_millis(1500), payload::HOOK_TOOL_STDIN_CAP).await;
    run_input(&raw, expected).await.to_string()
}

#[cfg(test)]
mod tests {
    use super::super::tests::HookSandbox;
    use super::*;

    #[tokio::test]
    async fn patch_invalidation_limits_concurrent_roots_and_waits_for_every_group() {
        let sandbox = HookSandbox::new("patch-roots");
        let cwd = canonicalize_best_effort(&sandbox.0);
        let mut roots = Vec::new();
        let mut command = String::new();
        for index in 0..=MAX_PENDING_ROOTS {
            let root = cwd.join(index.to_string());
            fs::create_dir(&root).expect("create workspace");
            roots.push(root);
            command.push_str(&format!("*** Add File: {index}/file.txt\n"));
        }
        let event = json!({"workspacePaths": roots});
        let groups = groups(&event, &cwd, &command, None).expect("parse patch");
        assert_eq!(groups.len(), MAX_PENDING_ROOTS + 1);
        let (started, mut arrivals) = tokio::sync::mpsc::unbounded_channel();
        let (finished, completions) = tokio::sync::mpsc::unbounded_channel();
        let notifications = notify_patch_roots(&groups, move |root, paths| {
            assert_eq!(paths, [root.join("file.txt")]);
            let (release, wait) = tokio::sync::oneshot::channel();
            started
                .send((root, release))
                .expect("report scheduled root");
            let finished = finished.clone();
            async move {
                wait.await.expect("release notification");
                finished.send(()).expect("record completion");
            }
        });
        let check = async {
            let mut waiting = BTreeMap::new();
            for _ in 0..MAX_PENDING_ROOTS {
                let (root, release) = arrivals.recv().await.expect("first batch");
                waiting.insert(root, release);
            }
            assert!(arrivals.try_recv().is_err());
            let (_, release) = waiting.pop_last().expect("one pending root");
            release.send(()).expect("free a slot");
            let (last, release) = arrivals.recv().await.expect("next root");
            assert_eq!(&last, groups.last_key_value().expect("last group").0);
            release.send(()).expect("release last root");
            for release in waiting.into_values() {
                release.send(()).expect("release remaining roots");
            }
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(notifications, check);
        })
        .await
        .expect("root notifications must make progress concurrently");
        assert_eq!(completions.len(), groups.len());
    }

    #[tokio::test]
    async fn missing_patch_body_denies_pre_and_reports_post_without_a_permission_decision() {
        let cwd = std::env::current_dir().expect("cwd");
        for input in [
            Value::Null,
            json!({}),
            json!({"command": false}),
            json!({"command": "   \r\n"}),
            json!({"command": "*** Begin Patch\n*** End Patch\n"}),
        ] {
            let mut event = json!({
                "cwd": cwd, "hook_event_name": "PreToolUse",
                "tool_name": "apply_patch", "tool_input": input
            });
            let pre = run_input(&event.to_string(), Some("PreToolUse")).await;
            let output = &pre["hookSpecificOutput"];
            assert_eq!(output["permissionDecision"], "deny");
            assert!(
                output["permissionDecisionReason"]
                    .as_str()
                    .is_some_and(|s| s.contains("tool_input.command"))
            );
            event["hook_event_name"] = json!("PostToolUse");
            let post = run_input(&event.to_string(), None).await;
            let output = &post["hookSpecificOutput"];
            assert_eq!(output["hookEventName"], "PostToolUse");
            assert!(output.get("permissionDecision").is_none());
            assert!(
                output["additionalContext"]
                    .as_str()
                    .is_some_and(|s| s.contains("tool_input.command"))
            );
        }
    }

    #[tokio::test]
    async fn skip_remote_and_review_events_before_validating_patch_body() {
        for field in ["review_only", "tool_target_is_remote"] {
            let mut event = json!({"hook_event_name": "PreToolUse", "tool_name": "apply_patch"});
            event[field] = json!(true);
            assert_eq!(run_input(&event.to_string(), None).await, json!({}));
        }
    }

    #[test]
    fn failed_patch_keeps_original_snapshot_until_expiry() {
        let sandbox = HookSandbox::new("codex-failed");
        let root = canonicalize_best_effort(&sandbox.0);
        let event = json!({"workspace_roots": [&root]});
        let (root, group) = groups(&event, &root, "*** Add File: 文件 A.txt\n", Some("test"))
            .expect("patch")
            .pop_first()
            .expect("one root");
        let batch = Batch {
            root: &root,
            session: Some("test"),
            dir: sandbox.0.clone(),
            pending: sandbox.0.join("patch-test.json"),
            id: Some("call"),
        };
        let path = &group.targets[0].target_path;
        let created_at_ms = now_unix_ms();
        let mut states = json!([{
            "ws_root": root, "target_path": path, "conversation_id": "test",
            "created_at_ms": created_at_ms,
            "before_snapshot": {"path": path, "existed": false, "is_dir": false}
        }]);
        write_json_atomic(&batch.pending, &states).expect("pending");
        let error = batch
            .handle(&group, PatchStage::Failed)
            .expect_err("failed patch");
        assert!(error.contains("host reported failure"));
        let retained = batch.load(&group).expect("retained pending");
        assert_eq!(retained[0].created_at_ms, created_at_ms);
        states[0]["created_at_ms"] = json!(now_unix_ms() - PENDING_TTL.as_millis() as u64 - 1);
        write_json_atomic(&batch.pending, &states).expect("expired pending");
        assert!(batch.load(&group).expect_err("expired").contains("expired"));
    }

    #[tokio::test]
    async fn truncated_events_only_deny_pre_tool_use() {
        for phase in ["SessionStart", "UserPromptSubmit"] {
            let raw = format!(r#"{{"hook_event_name":"{phase}","text":"..."#);
            assert_eq!(run_input(&raw, None).await, json!({}));
        }
        let nested = r#"{"tool_input":{"hook_event_name":"PreToolUse"},"note":"..."#;
        assert_eq!(run_input(nested, None).await, json!({}));
        for (raw, phase) in [
            (r#"{"hook_event_name":"PreToolUse","tool_input":{"#, None),
            ("", Some("PreToolUse")),
            (r#"{"hook_event_name":"PostToolUse"}"#, Some("PreToolUse")),
        ] {
            let result = run_input(raw, phase).await;
            assert_eq!(result["hookSpecificOutput"]["permissionDecision"], "deny");
        }
        let post = run_input(nested, Some("PostToolUse")).await;
        let output = &post["hookSpecificOutput"];
        assert_eq!(output["hookEventName"], "PostToolUse");
        assert!(output.get("permissionDecision").is_none());
    }

    #[test]
    fn case_only_moves_and_repeated_headers_share_one_target() {
        let root = std::env::current_dir().unwrap();
        let patch = "*** Update File: Ä.txt\n*** Move to: ä.txt\n*** Update File: ./Ä.txt\n";
        let mut result = groups(&json!({}), &root, patch, None).unwrap();
        let group = result.values_mut().next().unwrap();
        group.deduplicate_snapshots();
        assert_eq!(group.targets.len(), 1);
        assert_eq!(group.renames, [(root.join("Ä.txt"), root.join("ä.txt"))]);
    }
}
