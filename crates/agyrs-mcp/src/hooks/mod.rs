//! Antigravity lifecycle hooks (`PreToolUse`, `PostToolUse`, `PreInvocation`, and `SessionStart` IPC parsing).

mod ast_notice;
pub(crate) mod codex;
mod git_drift;
mod payload;
mod policy;
mod read_preview;
mod reads;
mod warm;
pub use policy::publish_hook_policy;
pub(crate) use reads::read_slices;

#[cfg(test)]
pub(crate) use payload::resolve_hook_post_tool_target;
pub(crate) use payload::{
    SESSION_START_STDIN_CAP, parse_session_start_ipc_context, read_hook_stdin,
};

use crate::ipc::client::{
    SessionAck, announce_session_in_dir, has_unacknowledged_live_server, session_ack_is_live,
};
use agyrs_core::SyntaxIssue;
use agyrs_core::paths::{
    canonicalize_best_effort, is_safe_private_storage_dir, is_same_dir, normalize_lexical,
    resolve_checked_path, resolve_plugin_data_dir, short_path_hash, short_str_hash,
    strip_windows_verbatim, to_posix_path,
};
use agyrs_edits::{
    ExternalBeforeSnapshot, capture_external_before_blob, check_read_only_path,
    commit_external_after_snapshot,
};
use ast_notice::{capture_pre_edit_ast, evaluate_post_edit_notice};
use git_drift::{GitDriftFingerprint, compute_git_drift_fingerprint};
use payload::{
    HOOK_TOOL_STDIN_CAP, collect_safe_session_roots, extract_hook_conversation_id,
    extract_hook_tool_name, hook_failed, resolve_hook_context_from_value,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::time::Duration;

const PENDING_TTL: std::time::Duration = std::time::Duration::from_secs(10 * 60);
const STALE_HOOK_STATE_TTL: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 60 * 60);
const MAX_PENDING_SCAN_FILES: usize = 256;
const MAX_HOOK_STATE_SCAN_ENTRIES: usize = 4096;
const MAX_NOTICE_LINES: usize = 6;
const MAX_NOTICE_LINE_CHARS: usize = 320;
const HOOK_STATE_DIR_NAME: &str = "hook-state";
const SESSION_ANNOUNCE_PREFIX: &str = "announce-";
const ALLOW_JSON: &str = r#"{"decision":"allow"}"#;

const PRE_TOOL_GUARDED_TOOLS: &[&str] = &[
    "edit_file",
    "write_file",
    "write_to_file",
    "replace_file_content",
    "multi_replace_file_content",
];

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

pub(crate) async fn run_session_start(raw: &str, roots: &[PathBuf]) -> String {
    let Some(root) = roots.first().cloned() else {
        return agyrs_snapshot::run_session_start_from_stdin(raw).await;
    };
    let status = if agyrs_lsp::is_lsp_disabled() {
        "disabled".to_owned()
    } else {
        let detection = tokio::task::spawn_blocking(move || {
            let snapshot = agyrs_lsp::LspManager::new_ephemeral().status_snapshot(&[root]);
            let languages: Vec<_> = snapshot
                .servers
                .iter()
                .filter(|server| server.installed)
                .map(|server| server.language.as_str())
                .collect();
            if languages.is_empty() {
                "none detected".into()
            } else {
                languages.join(", ")
            }
        });
        match tokio::time::timeout(Duration::from_millis(150), detection).await {
            Ok(Ok(summary)) => summary,
            _ => "detection incomplete".to_owned(),
        }
    };
    agyrs_snapshot::run_session_start_with_lsp(raw, Some(&status)).await
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingHookState {
    created_at_ms: u64,
    ws_root: PathBuf,
    target_path: PathBuf,
    conversation_id: Option<String>,
    before_snapshot: ExternalBeforeSnapshot,
    #[serde(default)]
    before_revision: Option<String>,
    before_syntax_issues: Option<Vec<SyntaxIssue>>,
    before_exported_sigs: Option<Vec<(String, String)>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct NoticeQueue {
    lines: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    warm: Vec<warm::Pending>,
}

fn resolve_safe_hook_state_dir(
    ws_root: Option<&Path>,
    state_dir_override: Option<&Path>,
) -> Option<PathBuf> {
    let dir = match state_dir_override {
        Some(dir) => dir.to_path_buf(),
        None => resolve_plugin_data_dir()?.join(HOOK_STATE_DIR_NAME),
    };
    if let Some(ws) = ws_root
        && !is_safe_private_storage_dir(&dir, ws)
    {
        return None;
    }
    Some(dir)
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn log_hook_failure(op: &str, path: &Path, err: &dyn std::fmt::Display) {
    let mut stderr = std::io::stderr().lock();
    let _ = std::io::Write::write_fmt(
        &mut stderr,
        format_args!("[agyrs-hook] {op} ({}): {err}\n", path.display()),
    );
}

fn ensure_state_dir(dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    let meta = fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "hook state dir must be a real directory",
        ));
    }
    Ok(())
}

fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let Some(parent) = path.parent() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "state path missing parent directory",
        ));
    };
    ensure_state_dir(parent)?;
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("state");
    let tmp_path = parent.join(format!("{file_name}.tmp.{}.{seq}", std::process::id()));
    {
        let mut opts = OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        let mut file = opts.open(&tmp_path)?;
        file.write_all(bytes)?;
        file.flush()?;
    }
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(value).map_err(std::io::Error::other)?;
    write_bytes_atomic(path, &bytes)
}

fn consume_file_atomic(path: &Path) -> Option<String> {
    let parent = path.parent()?;
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("state");
    let claimed = parent.join(format!("{file_name}.claim.{}.{seq}", std::process::id()));
    fs::rename(path, &claimed).ok()?;
    let text = fs::read_to_string(&claimed).ok();
    let _ = fs::remove_file(&claimed);
    text
}

fn cleanup_stale_pending_files(state_dir: &Path) {
    let Ok(entries) = fs::read_dir(state_dir) else {
        return;
    };
    let now = SystemTime::now();
    let mut removed = 0usize;
    for entry in entries.take(MAX_HOOK_STATE_SCAN_ENTRIES).flatten() {
        if removed >= MAX_PENDING_SCAN_FILES {
            break;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let ttl = if name_str.ends_with(".json")
            && (name_str.starts_with("pending-") || name_str.starts_with("patch-"))
        {
            PENDING_TTL
        } else if name_str.starts_with("reads-") && name_str.ends_with(".json") {
            reads::TTL
        } else if name_str.contains(".tmp.") || name_str.contains(".claim.") {
            PENDING_TTL
        } else if name_str.ends_with(".json")
            && (name_str.starts_with(SESSION_ANNOUNCE_PREFIX)
                || name_str.starts_with("drift-")
                || name_str.starts_with("policy-")
                || name_str.starts_with("notice-"))
        {
            STALE_HOOK_STATE_TTL
        } else {
            continue;
        };
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let Ok(modified) = meta.modified() else {
            continue;
        };
        if now.duration_since(modified).is_ok_and(|age| age > ttl)
            && fs::remove_file(entry.path()).is_ok()
        {
            removed += 1;
        }
    }
}

fn normalized_target_key(path: &Path) -> String {
    let canon = strip_windows_verbatim(canonicalize_best_effort(path));
    let posix = to_posix_path(&canon.to_string_lossy());
    posix.to_ascii_lowercase()
}

fn pending_keys_for(
    conv_id: Option<&str>,
    tool_call_id: Option<&str>,
    ws_root: &Path,
    abs_target: &Path,
) -> (Option<String>, String) {
    let conv_part = conv_id.unwrap_or("");
    let id_key = tool_call_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|id| short_str_hash(&format!("call\0{conv_part}\0{id}")));
    let path_key = short_str_hash(&format!(
        "path\0{conv_part}\0{}\0{}",
        short_path_hash(ws_root),
        normalized_target_key(abs_target)
    ));
    (id_key, path_key)
}

fn notice_conv_hash(conv_id: Option<&str>, ws_root: Option<&Path>) -> String {
    if let Some(id) = conv_id.map(str::trim).filter(|s| !s.is_empty()) {
        short_str_hash(id)
    } else if let Some(ws) = ws_root {
        short_path_hash(ws)
    } else {
        short_str_hash("default")
    }
}

fn clamp_notice_line(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    if chars.len() <= MAX_NOTICE_LINE_CHARS {
        line.to_string()
    } else {
        let mut s: String = chars
            .into_iter()
            .take(MAX_NOTICE_LINE_CHARS.saturating_sub(3))
            .collect();
        s.push_str("...");
        s
    }
}

// Notice and read state share a stable workspace/session lock across atomic replacements.
fn lock_notice_queue(state_dir: &Path, scope: &str) -> std::io::Result<fs::File> {
    ensure_state_dir(state_dir)?;
    // Keep persistent lock files out of the bounded pending-snapshot scan.
    let locks = state_dir.join("notice-locks");
    ensure_state_dir(&locks)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(locks.join(format!("{scope}.lock")))?;
    file.lock()?;
    Ok(file)
}

fn append_notice(
    state_dir: &Path,
    conv_hash: &str,
    line: Option<String>,
    warm: Option<warm::Pending>,
) {
    if line.is_none() && warm.is_none() {
        return;
    }
    let _guard = match lock_notice_queue(state_dir, conv_hash) {
        Ok(guard) => guard,
        Err(err) => {
            log_hook_failure("lock notice queue", state_dir, &err);
            return;
        }
    };
    let path = state_dir.join(format!("notice-{conv_hash}.json"));
    let mut queue = fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<NoticeQueue>(&raw).ok())
        .unwrap_or_default();
    if let Some(clamped) = line.map(|line| clamp_notice_line(&line))
        && !queue.lines.contains(&clamped)
    {
        if queue.lines.len() >= MAX_NOTICE_LINES {
            queue.lines.remove(0);
        }
        queue.lines.push(clamped);
    }
    if let Some(pending) = warm {
        pending.enqueue(&mut queue.warm);
    }
    if let Err(err) = write_json_atomic(&path, &queue) {
        log_hook_failure("write notice queue", &path, &err);
    }
}

fn drain_notices(state_dir: &Path, conv_hash: &str) -> NoticeQueue {
    let path = state_dir.join(format!("notice-{conv_hash}.json"));
    if !path.is_file() {
        return NoticeQueue::default();
    }
    let _guard = match lock_notice_queue(state_dir, conv_hash) {
        Ok(guard) => guard,
        Err(err) => {
            log_hook_failure("lock notice queue", state_dir, &err);
            return NoticeQueue::default();
        }
    };
    consume_file_atomic(&path)
        .and_then(|raw| serde_json::from_str::<NoticeQueue>(&raw).ok())
        .unwrap_or_default()
}

pub(crate) fn run_hook_pre_tool_sync(raw: &str, state_dir_override: Option<&Path>) -> String {
    let trimmed = raw.trim_start_matches('\u{feff}').trim();
    let ctx = match serde_json::from_str::<Value>(trimmed) {
        Ok(payload) => {
            let tool_name = extract_hook_tool_name(&payload);
            if let Some(tool_name) = tool_name
                && !PRE_TOOL_GUARDED_TOOLS.contains(&tool_name)
            {
                return ALLOW_JSON.to_string();
            }
            let Some(ctx) = resolve_hook_context_from_value(&payload) else {
                if tool_name.is_some() {
                    return json!({
                        "decision": "deny",
                        "reason": "Cannot verify target path for guarded edit tool."
                    })
                    .to_string();
                }
                return ALLOW_JSON.to_string();
            };
            ctx
        }
        Err(error) => {
            let fields = payload::scan_truncated_hook_payload(trimmed);
            let name = fields
                .as_ref()
                .and_then(|fields| fields.tool_name.as_deref());
            if name.is_some_and(|name| !PRE_TOOL_GUARDED_TOOLS.contains(&name)) {
                return ALLOW_JSON.to_string();
            }
            let guarded = name.is_some();
            if let Some(ctx) = fields.and_then(payload::resolve_truncated_context) {
                ctx
            } else if guarded
                || raw.len() >= HOOK_TOOL_STDIN_CAP
                || (!trimmed.is_empty() && error.is_eof())
            {
                return json!({
                    "decision": "deny",
                    "reason": "Incomplete edit request: cannot verify the target. Retry with a smaller edit."
                })
                .to_string();
            } else {
                return ALLOW_JSON.to_string();
            }
        }
    };

    let state_dir = resolve_safe_hook_state_dir(Some(&ctx.ws_root), state_dir_override);
    if let Err(reason) = check_hook_policy(&ctx, state_dir.as_deref()) {
        return json!({ "decision": "deny", "reason": reason }).to_string();
    }
    let Some(state_dir) = state_dir else {
        return ALLOW_JSON.to_string();
    };
    cleanup_stale_pending_files(&state_dir);
    let pending = match capture_pending(&ctx) {
        Ok(pending) => pending,
        Err(err) => {
            log_hook_failure("capture external before snapshot", &ctx.target_path, &err);
            return ALLOW_JSON.to_string();
        }
    };
    let (id_key, path_key) = pending_keys_for(
        ctx.conversation_id.as_deref(),
        ctx.tool_call_id.as_deref(),
        &ctx.ws_root,
        &pending.target_path,
    );
    let key = id_key.unwrap_or(path_key);
    let pending_path = state_dir.join(format!("pending-{key}.json"));
    if let Err(err) = write_json_atomic(&pending_path, &pending) {
        log_hook_failure("write pending hook state", &pending_path, &err);
    }
    ALLOW_JSON.to_string()
}

fn check_hook_policy(
    ctx: &payload::ResolvedHookContext,
    state_dir: Option<&Path>,
) -> Result<(), String> {
    let extra_ro = if let Some(dir) = state_dir {
        let mut policy_roots: Vec<&Path> = ctx.policy_roots.iter().map(PathBuf::as_path).collect();
        for r in &ctx.extra_roots {
            if !policy_roots.contains(&r.as_path()) {
                policy_roots.push(r.as_path());
            }
        }
        policy::read_extra_read_only_dirs(dir, &policy_roots)
            .map_err(|err| format!("Cannot read workspace read-only policy: {err}"))?
    } else {
        Vec::new()
    };

    for root in &ctx.policy_roots {
        check_read_only_path(root, &ctx.target_path, &extra_ro)?;
    }
    Ok(())
}

fn capture_pending(ctx: &payload::ResolvedHookContext) -> Result<PendingHookState, String> {
    let before_snapshot = capture_external_before_blob(
        &ctx.ws_root,
        ctx.conversation_id.as_deref(),
        &ctx.target_path,
    )?;

    let abs_target = before_snapshot.path.clone();
    let baseline = capture_pre_edit_ast(
        &abs_target,
        before_snapshot.existed,
        before_snapshot.is_dir,
        before_snapshot.link_target.is_some(),
    );
    Ok(PendingHookState {
        created_at_ms: now_unix_ms(),
        ws_root: ctx.ws_root.clone(),
        target_path: abs_target,
        conversation_id: ctx.conversation_id.clone(),
        before_snapshot,
        before_revision: baseline.revision,
        before_syntax_issues: baseline.issues,
        before_exported_sigs: baseline.exported_sigs,
    })
}

fn consume_matching_pending(
    state_dir: &Path,
    conv_id: Option<&str>,
    tool_call_id: Option<&str>,
    ws_root: &Path,
    target_path: &Path,
) -> Option<PendingHookState> {
    let abs_target = if target_path.is_absolute() {
        canonicalize_best_effort(target_path)
    } else {
        let joined = resolve_checked_path(&target_path.to_string_lossy(), ws_root).ok()?;
        canonicalize_best_effort(&joined)
    };
    let (id_key, path_key) = pending_keys_for(conv_id, tool_call_id, ws_root, &abs_target);
    if let Some(id_k) = id_key
        && let Some(raw) = consume_file_atomic(&state_dir.join(format!("pending-{id_k}.json")))
        && let Ok(parsed) = serde_json::from_str::<PendingHookState>(&raw)
    {
        return Some(parsed);
    }
    let raw = consume_file_atomic(&state_dir.join(format!("pending-{path_key}.json")))?;
    serde_json::from_str::<PendingHookState>(&raw).ok()
}

// IDs can appear after a large tool argument cut off by the stdin cap. Consume a
// path match only if the bounded scan establishes a single live candidate.
fn consume_truncated_pending(
    dir: &Path,
    ctx: &payload::ResolvedHookContext,
) -> Option<PendingHookState> {
    let conv = ctx.conversation_id.as_deref();
    let call = ctx.tool_call_id.as_deref();
    if conv.is_some() && call.is_some() {
        return consume_matching_pending(dir, conv, call, &ctx.ws_root, &ctx.target_path);
    }
    let target = normalized_target_key(&ctx.ws_root.join(&ctx.target_path));
    let mut candidate = None;
    let mut pending_seen = 0usize;
    for (i, entry) in fs::read_dir(dir).ok()?.enumerate() {
        if i == MAX_HOOK_STATE_SCAN_ENTRIES {
            return None;
        }
        let entry = entry.ok()?;
        let name = entry.file_name();
        let name = name.to_str()?;
        if !name.starts_with("pending-") || !name.ends_with(".json") {
            continue;
        }
        if pending_seen == MAX_PENDING_SCAN_FILES {
            return None;
        }
        pending_seen += 1;
        let raw = fs::read_to_string(entry.path()).ok()?;
        let pending: PendingHookState = serde_json::from_str(&raw).ok()?;
        if now_unix_ms().saturating_sub(pending.created_at_ms) > PENDING_TTL.as_millis() as u64
            || conv.is_some_and(|id| pending.conversation_id.as_deref() != Some(id))
            || !is_same_dir(&pending.ws_root, &ctx.ws_root)
            || normalized_target_key(&pending.target_path) != target
        {
            continue;
        }
        if call.is_some() {
            let (key, _) = pending_keys_for(
                pending.conversation_id.as_deref(),
                call,
                &ctx.ws_root,
                &ctx.target_path,
            );
            if key.is_none_or(|key| name != format!("pending-{key}.json")) {
                continue;
            }
        }
        if candidate.replace(entry.path()).is_some() {
            return None;
        }
    }
    serde_json::from_str(&consume_file_atomic(&candidate?)?).ok()
}

fn scoped_notice_hash(root: &Path, conversation: Option<&str>) -> String {
    short_str_hash(&format!(
        "{}\0{}",
        short_path_hash(root),
        conversation.unwrap_or_default()
    ))
}

fn finalize_pending_post_edit(dir: &Path, conv_override: Option<&str>, pending: PendingHookState) {
    let eff_conv = conv_override.or(pending.conversation_id.as_deref());
    if let Err(err) = commit_external_after_snapshot(
        &pending.ws_root,
        eff_conv,
        &pending.target_path,
        pending.before_snapshot.clone(),
    ) {
        log_hook_failure("commit external checkpoint", &pending.target_path, &err);
    }
    publish_post_edit_notice(dir, eff_conv, &pending);
}

fn publish_post_edit_notice(dir: &Path, eff_conv: Option<&str>, pending: &PendingHookState) {
    let conv_hash = scoped_notice_hash(&pending.ws_root, eff_conv);
    let notice = evaluate_post_edit_notice(
        &pending.ws_root,
        &pending.target_path,
        pending.before_syntax_issues.as_deref(),
        pending.before_exported_sigs.as_deref(),
        pending.before_revision.as_deref(),
    );
    let Some(notice) = notice else { return };
    let warm = eff_conv.and_then(|_| warm::Pending::new(pending, notice.changed_rev));
    append_notice(dir, &conv_hash, notice.message, warm);
}

pub(crate) async fn run_hook_post_tool_with(
    raw: &str,
    ipc_dir_override: Option<&Path>,
    state_dir_override: Option<&Path>,
) -> String {
    let trimmed = raw.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return "{}".to_string();
    }

    if let Ok(payload) = serde_json::from_str::<Value>(trimmed) {
        let Some(ctx) = resolve_hook_context_from_value(&payload) else {
            return "{}".to_string();
        };
        let state_dir = resolve_safe_hook_state_dir(Some(&ctx.ws_root), state_dir_override);
        if hook_failed(&payload["error"]) {
            if let Some(ref dir) = state_dir {
                let _ = consume_matching_pending(
                    dir,
                    ctx.conversation_id.as_deref(),
                    ctx.tool_call_id.as_deref(),
                    &ctx.ws_root,
                    &ctx.target_path,
                );
            }
            return "{}".to_string();
        }
        crate::ipc::client::notify_external_writes_in_dir(
            &ctx.ws_root,
            std::slice::from_ref(&ctx.target_path),
            ipc_dir_override,
        )
        .await;
        if let Some(ref dir) = state_dir
            && let Some(pending) = consume_matching_pending(
                dir,
                ctx.conversation_id.as_deref(),
                ctx.tool_call_id.as_deref(),
                &ctx.ws_root,
                &ctx.target_path,
            )
        {
            finalize_pending_post_edit(dir, ctx.conversation_id.as_deref(), pending);
        }
        return "{}".to_string();
    }

    if let Some(ctx) = payload::resolve_truncated_post_tool(trimmed) {
        crate::ipc::client::notify_external_writes_in_dir(
            &ctx.ws_root,
            std::slice::from_ref(&ctx.target_path),
            ipc_dir_override,
        )
        .await;
        if let Some(dir) = resolve_safe_hook_state_dir(Some(&ctx.ws_root), state_dir_override)
            && let Some(pending) = consume_truncated_pending(&dir, &ctx)
        {
            finalize_pending_post_edit(&dir, ctx.conversation_id.as_deref(), pending);
        }
    }
    "{}".to_string()
}

/// Servers that accepted this conversation's workspace roots via `RegisterSession`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SessionAnnounceMarker {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ws_root: Option<PathBuf>,
    #[serde(default)]
    ws_roots: Vec<PathBuf>,
    servers: Vec<SessionAck>,
}

fn normalize_root_key(path: &Path) -> String {
    let norm = normalize_lexical(&strip_windows_verbatim(path.to_path_buf()));
    let posix = to_posix_path(&norm.to_string_lossy());
    let is_drive_root = posix.len() == 3
        && posix.as_bytes()[0].is_ascii_alphabetic()
        && posix.as_bytes()[1] == b':'
        && posix.as_bytes()[2] == b'/';
    let trimmed = if posix.len() > 1 && !is_drive_root {
        posix.trim_end_matches('/')
    } else {
        posix.as_str()
    };
    trimmed.to_ascii_lowercase()
}

fn same_root_path(a: &Path, b: &Path) -> bool {
    normalize_root_key(a) == normalize_root_key(b) || is_same_dir(a, b)
}

fn same_root_list(saved: &[PathBuf], current: &[PathBuf]) -> bool {
    !saved.is_empty()
        && saved.len() == current.len()
        && current
            .iter()
            .all(|c| saved.iter().any(|s| same_root_path(s, c)))
        && saved
            .iter()
            .all(|s| current.iter().any(|c| same_root_path(s, c)))
}

/// Re-announces the workspace roots when no live server has acknowledged them for this
/// conversation, when the root set changed, or when a newly started eligible server appears.
/// `SessionStart` alone misses resumed conversations and servers that start after the hook.
async fn ensure_session_announced(
    ws_roots: &[PathBuf],
    conv_id: Option<&str>,
    state_dir: &Path,
    conv_hash: &str,
    ipc_dir_override: Option<&Path>,
) {
    let marker_path = state_dir.join(format!("{SESSION_ANNOUNCE_PREFIX}{conv_hash}.json"));
    let prior = fs::read_to_string(&marker_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<SessionAnnounceMarker>(&raw).ok());
    if prior.is_some_and(|m| {
        same_root_list(&m.ws_roots, ws_roots)
            && !m.servers.is_empty()
            && m.servers.iter().all(session_ack_is_live)
            && !has_unacknowledged_live_server(ws_roots, &m.servers, ipc_dir_override)
    }) {
        return;
    }
    let acks = announce_session_in_dir(ws_roots, conv_id, ipc_dir_override).await;
    if !acks.is_empty()
        && let Err(err) = write_json_atomic(
            &marker_path,
            &SessionAnnounceMarker {
                ws_root: ws_roots.first().cloned(),
                ws_roots: ws_roots.to_vec(),
                servers: acks,
            },
        )
    {
        log_hook_failure("write session announce marker", &marker_path, &err);
    }
}

pub(crate) async fn run_hook_pre_invocation_with(
    raw: &str,
    ipc_dir_override: Option<&Path>,
    state_dir_override: Option<&Path>,
) -> String {
    let trimmed = raw.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return "{}".to_string();
    }
    let Ok(payload) = serde_json::from_str::<Value>(trimmed) else {
        return "{}".to_string();
    };
    let invocation_num = payload.get("invocationNum").and_then(Value::as_u64);
    let conv_id = extract_hook_conversation_id(&payload);
    let ws_roots = collect_safe_session_roots(&payload);
    let ws_root = ws_roots.first().cloned();
    let Some(state_dir) = resolve_safe_hook_state_dir(ws_root.as_deref(), state_dir_override)
    else {
        return "{}".to_string();
    };
    if !ws_roots
        .iter()
        .all(|ws| is_safe_private_storage_dir(&state_dir, ws))
    {
        return "{}".to_string();
    }
    let conv_hash = notice_conv_hash(conv_id.as_deref(), ws_root.as_deref());

    if !ws_roots.is_empty() {
        ensure_session_announced(
            &ws_roots,
            conv_id.as_deref(),
            &state_dir,
            &conv_hash,
            ipc_dir_override,
        )
        .await;
    }

    let mut notices = Vec::new();
    let mut checks = Vec::new();
    for root in &ws_roots {
        let queue = drain_notices(&state_dir, &scoped_notice_hash(root, conv_id.as_deref()));
        notices.extend(queue.lines);
        checks.extend(
            queue
                .warm
                .into_iter()
                .map(|pending| (root.clone(), pending)),
        );
        if notices.len() >= MAX_NOTICE_LINES {
            notices.truncate(MAX_NOTICE_LINES);
            break;
        }
    }
    if let Some(session) = conv_id.as_deref() {
        warm::collect(checks, session, ipc_dir_override, &mut notices).await;
        reads::collect_changes(&state_dir, &ws_roots, session, &mut notices);
    }

    if invocation_num == Some(0)
        && let Some(ref ws) = ws_root
        && let Some((repo_root, current_fp)) = compute_git_drift_fingerprint(ws)
    {
        let drift_path = state_dir.join(format!("drift-{conv_hash}.json"));
        let prev_fp = fs::read_to_string(&drift_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<GitDriftFingerprint>(&raw).ok());
        match prev_fp {
            Some(prev) if prev != current_fp => {
                if crate::ipc::client::notify_git_drift_with_ack(&repo_root, ipc_dir_override).await
                    && let Err(err) = write_json_atomic(&drift_path, &current_fp)
                {
                    log_hook_failure("write git drift fingerprint", &drift_path, &err);
                }
                notices.truncate(MAX_NOTICE_LINES - 1);
                notices.push(
                    "[agyrs] External git/workspace state changed since the previous turn; re-check affected files before relying on prior reads."
                        .to_string(),
                );
            }
            Some(_) => {}
            None => {
                if let Err(err) = write_json_atomic(&drift_path, &current_fp) {
                    log_hook_failure("write git drift fingerprint", &drift_path, &err);
                }
            }
        }
    }

    if notices.is_empty() {
        return "{}".to_string();
    }
    json!({
        "injectSteps": [{
            "systemMessage": {
                "systemMessage": notices.join("\n")
            }
        }],
        "terminationBehavior": ""
    })
    .to_string()
}

pub(crate) async fn run_hook_pre_tool_cli() -> String {
    let raw = read_hook_stdin(Duration::from_millis(500), HOOK_TOOL_STDIN_CAP).await;
    run_hook_pre_tool_sync(&raw, None)
}

pub(crate) async fn run_hook_post_tool_cli(
    preview_lines: Option<std::num::NonZeroUsize>,
) -> String {
    let raw = read_hook_stdin(Duration::from_millis(500), HOOK_TOOL_STDIN_CAP).await;
    if let Some(lines) = preview_lines {
        return read_preview::post_tool(&raw, lines.get());
    }
    run_hook_post_tool_with(&raw, None, None).await
}

pub(crate) async fn run_hook_pre_invocation_cli() -> String {
    let raw = read_hook_stdin(Duration::from_millis(500), SESSION_START_STDIN_CAP).await;
    run_hook_pre_invocation_with(&raw, None, None).await
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) struct HookSandbox(pub(super) PathBuf);

    impl HookSandbox {
        pub(super) fn new(label: &str) -> Self {
            let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("agyrs-hook-{label}-{}-{seq}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create sandbox");
            Self(dir)
        }
    }

    impl Drop for HookSandbox {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn notice_locks_isolate_workspaces_and_sessions() {
        let sb = HookSandbox::new("notice-scope");
        let first = sb.0.join("repo-a");
        let second = sb.0.join("repo-b");
        let held = scoped_notice_hash(&first, Some("alpha"));
        let other_session = scoped_notice_hash(&first, Some("beta"));
        let other_root = scoped_notice_hash(&second, Some("alpha"));
        let guard = lock_notice_queue(&sb.0, &held).expect("lock first queue");
        std::thread::scope(|scope| {
            let (done, ready) = std::sync::mpsc::channel();
            let dir = &sb.0;
            scope.spawn(move || {
                for key in [other_session, other_root] {
                    append_notice(dir, &key, Some(key.clone()), None);
                    assert_eq!(drain_notices(dir, &key).lines, [key]);
                }
                done.send(()).expect("report completion");
            });
            let result = ready.recv_timeout(Duration::from_secs(5));
            drop(guard);
            result.expect("other scopes must make progress before the first lock is released");
        });
    }

    #[test]
    fn concurrent_notice_writers_and_drain_deliver_each_line_once() {
        let sb = HookSandbox::new("notice-race");
        let ready = std::sync::Barrier::new(MAX_NOTICE_LINES + 1);
        let mut seen = std::thread::scope(|scope| {
            for index in 0..MAX_NOTICE_LINES {
                let (dir, ready) = (&sb.0, &ready);
                scope.spawn(move || {
                    ready.wait();
                    append_notice(dir, "race", Some(index.to_string()), None);
                });
            }
            ready.wait();
            drain_notices(&sb.0, "race").lines
        });
        seen.extend(drain_notices(&sb.0, "race").lines);
        seen.sort();
        assert_eq!(
            seen,
            (0..MAX_NOTICE_LINES)
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
        );
        assert!(drain_notices(&sb.0, "race").lines.is_empty());
    }

    #[test]
    fn pre_tool_fast_allows_non_edit_tools_and_denies_policy_read_only_dirs() {
        let sb = HookSandbox::new("pre");
        let ws = sb.0.join("repo");
        let locked = ws.join("frozen");
        let state = sb.0.join("state");
        fs::create_dir_all(&locked).expect("mkdir locked");
        fs::create_dir_all(&state).expect("mkdir state");
        let target = locked.join("spec.md");
        fs::write(&target, "locked").expect("write target");

        let policy_path = state.join(format!("policy-{}.json", short_path_hash(&ws)));
        write_json_atomic(&policy_path, &vec![locked.to_string_lossy().into_owned()])
            .expect("write policy");

        let non_edit = json!({
            "cwd": ws,
            "toolCall": { "id": "c1", "name": "read_file", "args": { "Path": target } }
        })
        .to_string();
        assert_eq!(run_hook_pre_tool_sync(&non_edit, Some(&state)), ALLOW_JSON);

        let blocked = json!({
            "cwd": ws,
            "toolCall": { "id": "c2", "name": "write_to_file", "args": { "TargetFile": target } }
        })
        .to_string();
        let denied: Value =
            serde_json::from_str(&run_hook_pre_tool_sync(&blocked, Some(&state))).expect("json");
        assert_eq!(denied["decision"], "deny");
        assert!(
            denied["reason"]
                .as_str()
                .is_some_and(|r| r.contains("read-only directory")),
            "unexpected deny reason: {denied}"
        );

        let git_edit = json!({
            "cwd": ws,
            "toolCall": { "id": "c3", "name": "edit_file", "args": { "path": ".git/config" } }
        })
        .to_string();
        let denied_git: Value =
            serde_json::from_str(&run_hook_pre_tool_sync(&git_edit, Some(&state))).expect("json");
        assert_eq!(denied_git["decision"], "deny");
        assert!(
            denied_git["reason"]
                .as_str()
                .is_some_and(|r| r.contains(".git"))
        );

        assert_eq!(
            run_hook_pre_tool_sync("{bad json", Some(&state)),
            ALLOW_JSON
        );
    }

    #[test]
    fn truncated_pre_tool_applies_policy_and_rejects_missing_targets() {
        let sb = HookSandbox::new("pre-truncated");
        let state = sb.0.join("state");
        let workspace = sb.0.join("repo");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(&state).unwrap();
        let frozen = workspace.join("frozen");
        fs::create_dir_all(&frozen).unwrap();
        let policy = state.join(format!("policy-{}.json", short_path_hash(&workspace)));
        write_json_atomic(&policy, &vec![frozen]).unwrap();
        for prefix in [
            r#"{"toolCall":{"name":"read_file","args":{"Path":".git/config","text":""#,
            r#"{"tool_name":"read_file","args":{"text":""#,
        ] {
            assert_eq!(run_hook_pre_tool_sync(prefix, Some(&state)), ALLOW_JSON);
        }
        for (path, decision) in [
            (".git/config", "deny"),
            ("frozen/spec.md", "deny"),
            ("source.rs", "allow"),
        ] {
            let prefix = format!(
                r#"{{"cwd":{},"toolCall":{{"name":"write_file","args":{{"path":"{path}","content":"unfinished"#,
                json!(workspace)
            );
            let response = run_hook_pre_tool_sync(&prefix, Some(&state));
            assert_eq!(
                serde_json::from_str::<Value>(&response).unwrap()["decision"],
                decision
            );
        }
        let mut missing = String::from(r#"{"toolCall":{"name":"write_file","args":{"content":""#);
        missing.extend(std::iter::repeat_n(
            'a',
            HOOK_TOOL_STDIN_CAP - missing.len(),
        ));
        let response = run_hook_pre_tool_sync(&missing, Some(&state));
        assert_eq!(
            serde_json::from_str::<Value>(&response).unwrap()["decision"],
            "deny"
        );
    }

    #[test]
    fn truncated_post_consumes_only_the_matching_pending_call() {
        let sb = HookSandbox::new("truncated-id");
        let ws = sb.0.join("repo");
        let state = sb.0.join("state");
        fs::create_dir_all(&ws).unwrap();
        let target = ws.join("x.rs");
        fs::write(&target, "fn test() {}").unwrap();
        for (conv, id) in [("a", "one"), ("b", "two")] {
            let payload = json!({"cwd":ws,"conversationId":conv,"toolCall":{"name":"edit_file","id":id,"args":{"path":target}}});
            assert_eq!(
                run_hook_pre_tool_sync(&payload.to_string(), Some(&state)),
                ALLOW_JSON
            );
        }
        let prefix = format!(
            r#"{{"cwd":{},"toolCall":{{"args":{{"path":{},"body":"cut"#,
            json!(ws),
            json!(target)
        );
        let ctx = payload::resolve_truncated_post_tool(&prefix).unwrap();
        assert!(
            consume_truncated_pending(&state, &ctx).is_none(),
            "ambiguous path across conversations"
        );
        let prefix = format!(
            r#"{{"cwd":{},"conversationId":"b","toolCall":{{"id":"two","args":{{"path":{}}}}},"result":{{"id":"unrelated","body":"cut"#,
            json!(ws),
            json!(target)
        );
        let ctx = payload::resolve_truncated_post_tool(&prefix).unwrap();
        assert_eq!(ctx.tool_call_id.as_deref(), Some("two"));
        let pending = consume_truncated_pending(&state, &ctx).unwrap();
        assert_eq!(pending.conversation_id.as_deref(), Some("b"));
        assert!(consume_matching_pending(&state, Some("a"), Some("one"), &ws, &target).is_some());
    }

    #[tokio::test]
    async fn nested_hook_uses_declared_workspace_for_notices_and_checkpoints() {
        let sandbox = HookSandbox::new("nested");
        let root = sandbox.0.join("work");
        let repo = root.join("child");
        let cwd = repo.join("src");
        let state = sandbox.0.join("state");
        let ipc = sandbox.0.join("no-server");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(&cwd).unwrap();
        let target = cwd.join("nested.rs");
        fs::write(&target, "pub fn greet() {}\n").unwrap();
        let payload = json!({
            "workspacePaths": [root], "cwd": cwd, "conversationId": "nested",
            "toolCall": {"name": "edit_file", "args": {"path": "nested.rs"}}
        });
        let truncated = format!(
            r#"{{"workspacePaths":[{}],"cwd":{},"conversationId":"nested","toolCall":{{"args":{{"path":{},"body":"cut"#,
            json!(root),
            json!(cwd),
            json!(target)
        );
        let context = payload::resolve_truncated_post_tool(&truncated).unwrap();
        assert_eq!(context.ws_root, root);
        assert_eq!(context.target_path, target);
        assert_eq!(
            run_hook_pre_tool_sync(&payload.to_string(), Some(&state)),
            ALLOW_JSON
        );
        fs::write(&target, "pub fn greet(name: &str) {}\n").unwrap();
        run_hook_post_tool_with(&truncated, Some(&ipc), Some(&state)).await;
        let invocation = json!({"workspacePaths": [root], "conversationId": "nested"});
        let notice =
            run_hook_pre_invocation_with(&invocation.to_string(), Some(&ipc), Some(&state)).await;
        assert!(notice.contains("greet [sig changed]"), "{notice}");
        let checkpoint = agyrs_edits::run_checkpoint(
            json!({"action": "diff", "target": "last", "session_id": "nested"}),
            &root,
            agyrs_core::ToolRuntimeConfig {
                workspace_engine: Some(agyrs_core::workspace::WorkspaceEngine::global()),
                ..Default::default()
            },
        )
        .await;
        assert!(!checkpoint.is_error, "{}", checkpoint.text);
        assert!(
            checkpoint
                .text
                .replace('\\', "/")
                .contains("child/src/nested.rs"),
            "{}",
            checkpoint.text
        );

        let mut nested = payload.clone();
        nested["workspacePaths"] = json!([repo, root]);
        let context = resolve_hook_context_from_value(&nested).unwrap();
        assert_eq!(context.ws_root, repo);
        assert_eq!(context.target_path, target);

        let policy_path = state.join(format!("policy-{}.json", short_path_hash(&repo)));
        write_json_atomic(&policy_path, &vec![cwd]).unwrap();
        let relative: Value =
            serde_json::from_str(&run_hook_pre_tool_sync(&payload.to_string(), Some(&state)))
                .unwrap();
        assert_eq!(relative["decision"], "deny");
        let blocked = json!({
            "workspacePaths": [root],
            "toolCall": {"name": "edit_file", "args": {"path": target}}
        });
        let denied: Value =
            serde_json::from_str(&run_hook_pre_tool_sync(&blocked.to_string(), Some(&state)))
                .unwrap();
        assert_eq!(denied["decision"], "deny");
    }

    #[tokio::test]
    async fn signature_hook_reports_top_three_without_cross_workspace_or_cold_lsp() {
        let sandbox = HookSandbox::new("callers");
        let root = sandbox.0.join("repo");
        let other = sandbox.0.join("other");
        let state = sandbox.0.join("state");
        let ipc = sandbox.0.join("no-server");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&other).unwrap();
        let target = root.join("lib.rs");
        let calls = "fn first() { greet(); }\nfn second() { greet(); }\nfn third() { greet(); }\nfn fourth() { greet(); }\n";
        fs::write(&target, format!("pub fn greet() {{}}\n{calls}")).unwrap();
        let payload = json!({"workspacePaths":[root], "conversationId":"flow", "toolCall":{"id":"call-1", "name":"edit_file", "args":{"Path": target}}}).to_string();
        assert_eq!(run_hook_pre_tool_sync(&payload, Some(&state)), ALLOW_JSON);
        fs::write(&target, format!("pub fn greet(name: &str) {{}}\n{calls}")).unwrap();
        assert_eq!(
            run_hook_post_tool_with(&payload, Some(&ipc), Some(&state)).await,
            "{}"
        );
        let invocation = |path: &Path| {
            json!({"workspacePaths":[path],"conversationId":"flow","invocationNum":1}).to_string()
        };
        assert_eq!(
            run_hook_pre_invocation_with(&invocation(&other), Some(&ipc), Some(&state)).await,
            "{}"
        );
        let notice =
            run_hook_pre_invocation_with(&invocation(&root), Some(&ipc), Some(&state)).await;
        assert!(
            notice.contains("greet [sig changed]")
                && notice.contains("Top-3 callers")
                && notice.contains("first")
                && notice.contains("third")
                && !notice.contains("fourth")
                && !notice.contains("warm LSP"),
            "{notice}"
        );
    }

    #[tokio::test]
    async fn session_start_includes_bounded_test_suggestions_and_lsp_discovery() {
        let sandbox = HookSandbox::new("start-summary");
        let root = sandbox.0.join("repo");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("Cargo.toml"), "[package]\nname='demo'\n").unwrap();
        fs::write(
            root.join("package.json"),
            r#"{"name":"demo","scripts":{"test":"do_not_interpolate"}}"#,
        )
        .unwrap();
        let payload = json!({"workspacePaths":[root],"isSubagent":true}).to_string();
        let output = run_session_start(&payload, std::slice::from_ref(&root)).await;
        let data: Value = serde_json::from_str(&output).unwrap();
        let message = data["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap();
        assert!(message.len() <= agyrs_core::limits::MAX_SNAPSHOT_BYTES);
        assert!(
            message.contains("LSP (lazy)")
                && message.contains("npm test")
                && message.contains("cargo test")
                && !message.contains("do_not_interpolate"),
            "{message}"
        );
        assert_eq!(fs::read_dir(&root).unwrap().count(), 2);
    }

    #[tokio::test]
    async fn pre_post_and_pre_invocation_surface_syntax_sig_and_git_drift_notices() {
        let sb = HookSandbox::new("flow");
        let ws = sb.0.join("repo");
        let state = sb.0.join("state");
        fs::create_dir_all(ws.join(".git/refs/heads")).expect("mkdir .git");
        fs::create_dir_all(ws.join("src")).expect("mkdir src");
        fs::create_dir_all(&state).expect("mkdir state");
        fs::write(ws.join(".git/HEAD"), "ref: refs/heads/main\n").expect("write HEAD");
        fs::write(ws.join(".git/refs/heads/main"), "11111111111111111111\n").expect("write ref");
        fs::write(ws.join(".git/index"), b"idx1").expect("write index");

        let lib_rs = ws.join("src/lib.rs");
        fs::write(
            &lib_rs,
            "pub fn greet(name: &str) -> usize {\n    name.len()\n}\n",
        )
        .expect("write lib.rs");

        // 1. Baseline PreInvocation on invocationNum=0 saves git fingerprint silently.
        let pre_inv_0 = json!({
            "invocationNum": 0,
            "conversationId": "conv-flow",
            "workspacePaths": [ws]
        })
        .to_string();
        assert_eq!(
            run_hook_pre_invocation_with(&pre_inv_0, None, Some(&state)).await,
            "{}"
        );

        // 2. Failed PostToolUse discards pending state without writing notices.
        let fail_pre = json!({
            "conversationId": "conv-flow",
            "workspacePaths": [ws],
            "toolCall": {
                "id": "call-fail",
                "name": "edit_file",
                "args": { "Path": lib_rs }
            }
        })
        .to_string();
        assert_eq!(run_hook_pre_tool_sync(&fail_pre, Some(&state)), ALLOW_JSON);
        let fail_post = json!({
            "conversationId": "conv-flow",
            "workspacePaths": [ws],
            "error": "edit failed",
            "toolCall": {
                "id": "call-fail",
                "name": "edit_file",
                "args": { "Path": lib_rs }
            }
        })
        .to_string();
        assert_eq!(
            run_hook_post_tool_with(&fail_post, None, Some(&state)).await,
            "{}"
        );
        assert_eq!(
            run_hook_pre_invocation_with(&pre_inv_0, None, Some(&state)).await,
            "{}"
        );

        // 3. PreToolUse snapshots before-state, then external edit breaks syntax & changes sig.
        let pre_tool = json!({
            "conversationId": "conv-flow",
            "workspacePaths": [ws],
            "toolCall": {
                "id": "call-1",
                "name": "replace_file_content",
                "args": { "AbsolutePath": lib_rs }
            }
        })
        .to_string();
        assert_eq!(run_hook_pre_tool_sync(&pre_tool, Some(&state)), ALLOW_JSON);

        fs::write(
            &lib_rs,
            "pub fn greet(name: &str, ex: bool) -> usize {\n    (\n}\n",
        )
        .expect("write broken lib.rs");
        let post_tool = format!(
            r#"{{"conversationId":"conv-flow","workspacePaths":[{}],"toolCall":{{"args":{{"AbsolutePath":{},"content":"truncated"#,
            json!(ws),
            json!(lib_rs)
        );
        assert_eq!(
            run_hook_post_tool_with(&post_tool, None, Some(&state)).await,
            "{}"
        );

        // 4. PreInvocation with invocationNum=1 consumes notice without triggering drift check.
        fs::write(ws.join(".git/refs/heads/main"), "22222222222222222222\n").expect("bump ref");
        let pre_inv_1 = json!({
            "invocationNum": 1,
            "conversationId": "conv-flow",
            "workspacePaths": [ws]
        })
        .to_string();
        let out_1: Value = serde_json::from_str(
            &run_hook_pre_invocation_with(&pre_inv_1, None, Some(&state)).await,
        )
        .expect("json");
        let msg_1 = out_1["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .expect("notice msg");
        assert!(msg_1.contains("net-new syntax error"), "msg_1={msg_1}");
        assert!(msg_1.contains("greet [sig changed]"), "msg_1={msg_1}");
        assert!(!msg_1.contains("External git"), "msg_1={msg_1}");

        // No resident peer acknowledges the invalidation, so the next turn retries.
        let out_2: Value = serde_json::from_str(
            &run_hook_pre_invocation_with(&pre_inv_0, None, Some(&state)).await,
        )
        .expect("json");
        let msg_2 = out_2["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .expect("drift msg");
        assert!(
            msg_2.contains("External git/workspace state changed"),
            "msg_2={msg_2}"
        );
        let retry =
            run_hook_pre_invocation_with(&pre_inv_0, Some(&sb.0.join("empty-ipc")), Some(&state))
                .await;
        assert!(
            retry.contains("External git/workspace state changed"),
            "{retry}"
        );
    }

    #[test]
    fn parse_session_start_ipc_context_filters_unsafe_dirs_and_keeps_conversation_id() {
        let sb = HookSandbox::new("sess");
        let ws = sb.0.join("project");
        fs::create_dir_all(&ws).expect("mkdir ws");
        let win_dir = std::env::var_os("WINDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let raw = json!({
            "conversationId": "conv-123",
            "workspacePaths": [ws, win_dir, sb.0.join("missing")],
            "cwd": ws
        })
        .to_string();
        let (roots, cid) = parse_session_start_ipc_context(&raw);
        assert_eq!(roots, vec![normalize_lexical(&ws)]);
        assert_eq!(cid.as_deref(), Some("conv-123"));
    }

    #[test]
    fn same_root_path_normalizes_separators_trailing_slashes_and_case() {
        assert!(same_root_path(Path::new("D:/repo/"), Path::new(r"D:\repo")));
        assert!(same_root_path(
            Path::new("d:/repo/sub/.."),
            Path::new(r"D:\REPO\")
        ));
        assert!(same_root_path(Path::new("D:/"), Path::new(r"d:\")));
        assert!(!same_root_path(Path::new("D:/repo"), Path::new("D:/repo2")));

        let legacy_json = r#"{"ws_root":"D:\\repo","servers":[]}"#;
        let parsed: SessionAnnounceMarker =
            serde_json::from_str(legacy_json).expect("deserialize legacy single-root marker");
        assert_eq!(parsed.ws_root, Some(PathBuf::from(r"D:\repo")));
        assert!(parsed.ws_roots.is_empty());
        assert!(!same_root_list(
            &parsed.ws_roots,
            &[PathBuf::from("D:/repo/")]
        ));
    }

    // The hook and both resident IPC servers normally have independent executors.
    // Avoid blocking the client while either server synchronously registers its roots.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pre_invocation_announces_all_multi_roots_and_reannounces_for_new_live_server() {
        use crate::ipc::server::{IpcServerOptions, start_ipc_server_with_options};
        use crate::ipc::{SessionDiscoveryRecord, write_discovery_file_atomic};
        use crate::protocol::McpServer;
        use crate::tools::register_tools_with_mode;
        use parking_lot::Mutex;
        use std::sync::Arc;

        let sb = HookSandbox::new("multi-ann");
        let repo_a = sb.0.join("repoA");
        let repo_b = sb.0.join("repoB");
        let state = sb.0.join("state");
        let ipc_single = sb.0.join("ipc-single");
        let ipc_shared = sb.0.join("ipc-shared");
        let rt_a = sb.0.join("rt-a");
        let rt_b = sb.0.join("rt-b");
        for dir in [
            &repo_a,
            &repo_b,
            &state,
            &ipc_single,
            &ipc_shared,
            &rt_a,
            &rt_b,
        ] {
            fs::create_dir_all(dir).expect("mkdir");
        }

        // 1. Unclaimed single server receives ALL safe workspace roots `[repoA, repoB]`.
        let single_hits: Arc<Mutex<Vec<Vec<PathBuf>>>> = Arc::new(Mutex::new(Vec::new()));
        let single_cb = Arc::clone(&single_hits);
        let srv_single = Arc::new(McpServer::new(register_tools_with_mode(None, false, None)));
        let h_single = start_ipc_server_with_options(
            srv_single,
            IpcServerOptions {
                runtime_dir: Some(ipc_single.clone()),
                initial_roots: None,
                on_session_registered: Some(Arc::new(move |roots, _| {
                    single_cb.lock().push(roots.to_vec());
                })),
                ..Default::default()
            },
        )
        .await
        .expect("start single server");

        let multi_payload = json!({
            "invocationNum": 0,
            "conversationId": "conv-multi-single",
            "workspacePaths": [repo_a, repo_b],
        })
        .to_string();
        assert_eq!(
            run_hook_pre_invocation_with(&multi_payload, Some(&ipc_single), Some(&state)).await,
            "{}"
        );
        {
            let calls = single_hits.lock();
            assert_eq!(
                calls.len(),
                1,
                "expected one RegisterSession call: {calls:?}"
            );
            assert_eq!(calls[0].len(), 2, "expected both roots: {:?}", calls[0]);
            assert!(calls[0].iter().any(|p| same_root_path(p, &repo_a)));
            assert!(calls[0].iter().any(|p| same_root_path(p, &repo_b)));
        }

        // Equivalent spelling with forward slashes + trailing slash hits marker cache without re-announcing.
        let slash_a = format!("{}/", to_posix_path(&repo_a.to_string_lossy()));
        let slash_b = format!("{}/", to_posix_path(&repo_b.to_string_lossy()));
        let alt_payload = json!({
            "invocationNum": 1,
            "conversationId": "conv-multi-single",
            "workspacePaths": [slash_a, slash_b],
        })
        .to_string();
        assert_eq!(
            run_hook_pre_invocation_with(&alt_payload, Some(&ipc_single), Some(&state)).await,
            "{}"
        );
        assert_eq!(
            single_hits.lock().len(),
            1,
            "normalized root spellings must hit announce cache"
        );
        h_single.shutdown().await;

        // 2. When server A is live & cached, a newly started server B must NOT be skipped by the marker.
        let hits_a: Arc<Mutex<Vec<Vec<PathBuf>>>> = Arc::new(Mutex::new(Vec::new()));
        let hits_b: Arc<Mutex<Vec<Vec<PathBuf>>>> = Arc::new(Mutex::new(Vec::new()));
        let cb_a = Arc::clone(&hits_a);
        let cb_b = Arc::clone(&hits_b);

        let srv_a = Arc::new(McpServer::new(register_tools_with_mode(None, false, None)));
        let h_a = start_ipc_server_with_options(
            srv_a,
            IpcServerOptions {
                runtime_dir: Some(rt_a),
                initial_roots: Some(vec![repo_a.clone()]),
                on_session_registered: Some(Arc::new(move |roots, _| {
                    cb_a.lock().push(roots.to_vec());
                })),
                ..Default::default()
            },
        )
        .await
        .expect("start server A");
        let rec_a = SessionDiscoveryRecord::from_json_str(
            &fs::read_to_string(h_a.discovery_path()).expect("read rec A"),
        )
        .expect("parse rec A");
        write_discovery_file_atomic(&ipc_shared.join("session-a.json"), &rec_a)
            .expect("publish rec A");

        let shared_payload = json!({
            "invocationNum": 0,
            "conversationId": "conv-multi-shared",
            "workspacePaths": [repo_a, repo_b],
        })
        .to_string();
        assert_eq!(
            run_hook_pre_invocation_with(&shared_payload, Some(&ipc_shared), Some(&state)).await,
            "{}"
        );
        assert_eq!(hits_a.lock().len(), 1, "server A must be announced");

        // Repeat with only server A live -> cached.
        assert_eq!(
            run_hook_pre_invocation_with(&shared_payload, Some(&ipc_shared), Some(&state)).await,
            "{}"
        );
        assert_eq!(
            hits_a.lock().len(),
            1,
            "cached marker must skip duplicate announce"
        );

        // Start a second live server B for repoB while A stays alive.
        let srv_b = Arc::new(McpServer::new(register_tools_with_mode(None, false, None)));
        let h_b = start_ipc_server_with_options(
            srv_b,
            IpcServerOptions {
                runtime_dir: Some(rt_b),
                initial_roots: Some(vec![repo_b]),
                on_session_registered: Some(Arc::new(move |roots, _| {
                    cb_b.lock().push(roots.to_vec());
                })),
                ..Default::default()
            },
        )
        .await
        .expect("start server B");
        let rec_b = SessionDiscoveryRecord::from_json_str(
            &fs::read_to_string(h_b.discovery_path()).expect("read rec B"),
        )
        .expect("parse rec B");
        write_discovery_file_atomic(&ipc_shared.join("session-b.json"), &rec_b)
            .expect("publish rec B");
        let announced_at = std::time::Instant::now();

        assert_eq!(
            run_hook_pre_invocation_with(&shared_payload, Some(&ipc_shared), Some(&state)).await,
            "{}"
        );
        assert_eq!(
            hits_b.lock().len(),
            1,
            "newly started live server B must not be skipped by cached marker"
        );
        assert_eq!(
            hits_b.lock()[0].len(),
            2,
            "server B must receive full multi-root list"
        );

        // Once both A and B are acknowledged in the refreshed marker, subsequent invocations skip IPC.
        let key = notice_conv_hash(Some("conv-multi-shared"), Some(&repo_a));
        let marker_path = state.join(format!("{SESSION_ANNOUNCE_PREFIX}{key}.json"));
        let marker: SessionAnnounceMarker =
            serde_json::from_slice(&fs::read(&marker_path).expect("multi-server marker"))
                .expect("parse multi-server marker");
        assert_eq!(
            marker.servers.len(),
            2,
            "expected both ACKs after {:?}: {marker:?}",
            announced_at.elapsed()
        );
        assert!(
            marker.servers.iter().all(session_ack_is_live),
            "stale ACK: {marker:?}"
        );
        let count_a_after = hits_a.lock().len();
        assert_eq!(
            run_hook_pre_invocation_with(&shared_payload, Some(&ipc_shared), Some(&state)).await,
            "{}"
        );
        assert_eq!(hits_a.lock().len(), count_a_after);
        assert_eq!(hits_b.lock().len(), 1);

        h_b.shutdown().await;
        h_a.shutdown().await;
    }

    #[test]
    fn guarded_complete_json_without_target_denies_pre_tool_use() {
        let sb = HookSandbox::new("pre-guarded-missing");
        let state = sb.0.join("state");
        fs::create_dir_all(&state).unwrap();
        let guarded_no_path = json!({
            "toolCall": { "name": "edit_file", "args": { "content": "x" } }
        })
        .to_string();
        let denied: Value =
            serde_json::from_str(&run_hook_pre_tool_sync(&guarded_no_path, Some(&state)))
                .expect("json");
        assert_eq!(denied["decision"], "deny");
        assert_eq!(run_hook_pre_tool_sync("{}", Some(&state)), ALLOW_JSON);
    }

    #[test]
    fn hook_state_cleanup_and_truncated_pending_scan_do_not_starve_behind_256_state_files() {
        let sb = HookSandbox::new("state-starve");
        let state = sb.0.join("state");
        let ws = sb.0.join("repo");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&ws).unwrap();
        let target = ws.join("app.rs");
        fs::write(&target, "fn main() {}\n").unwrap();

        for idx in 0..260 {
            let p = state.join(format!("announce-{idx:04}.json"));
            fs::write(&p, "{}").unwrap();
        }
        let stale_announce = state.join("announce-stale.json");
        fs::write(&stale_announce, "{}").unwrap();
        fs::File::options()
            .write(true)
            .open(&stale_announce)
            .unwrap()
            .set_modified(
                SystemTime::now() - STALE_HOOK_STATE_TTL - std::time::Duration::from_secs(60),
            )
            .unwrap();

        let expired_pending = state.join("pending-expired.json");
        fs::write(&expired_pending, "{}").unwrap();
        fs::File::options()
            .write(true)
            .open(&expired_pending)
            .unwrap()
            .set_modified(SystemTime::now() - PENDING_TTL - std::time::Duration::from_secs(60))
            .unwrap();

        let payload = json!({
            "cwd": ws,
            "conversationId": "conv-live",
            "toolCall": { "id": "call-live", "name": "edit_file", "args": { "path": target } }
        })
        .to_string();
        assert_eq!(run_hook_pre_tool_sync(&payload, Some(&state)), ALLOW_JSON);
        assert!(
            !stale_announce.exists(),
            "stale announce file must be removed"
        );
        assert!(
            !expired_pending.exists(),
            "expired pending file must not be starved behind >256 announce files"
        );

        let truncated_post = format!(
            r#"{{"cwd":{},"conversationId":"conv-live","toolCall":{{"args":{{"path":{},"content":"cut"#,
            json!(ws),
            json!(target)
        );
        let ctx = payload::resolve_truncated_post_tool(&truncated_post).expect("truncated ctx");
        assert!(
            consume_truncated_pending(&state, &ctx).is_some(),
            "truncated pending scan must find live pending file behind >256 announce files"
        );
    }
}
