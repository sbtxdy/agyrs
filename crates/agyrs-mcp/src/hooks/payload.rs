//! Hook stdin reading, JSON/truncated-JSON extraction, and workspace path resolution.

use agyrs_core::paths::{
    canonicalize_best_effort, detect_unsafe_fallback_cwd, find_git_root, normalize_abs_target,
    normalize_lexical, normalize_msys_path, rel_posix_under, resolve_checked_path,
};
use serde_json::Value;
use std::path::{Path, PathBuf};
use tokio::io::AsyncReadExt;
use tokio::time::{Duration, timeout};

pub(crate) const SESSION_START_STDIN_CAP: usize = 256 * 1024;
pub(crate) const HOOK_TOOL_STDIN_CAP: usize = 8 * 1024 * 1024;

pub(crate) async fn read_hook_stdin(read_budget: Duration, max_bytes: usize) -> String {
    let mut stdin = tokio::io::stdin();
    let mut buf = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    let _ = timeout(read_budget, async {
        loop {
            match stdin.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let rem = max_bytes.saturating_sub(buf.len());
                    if rem == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n.min(rem)]);
                    if buf.len() >= max_bytes {
                        break;
                    }
                    // Return early once a complete JSON object arrives even if host omits EOF.
                    if let Ok(s) = std::str::from_utf8(&buf) {
                        let trimmed = s.trim_start_matches('\u{feff}').trim();
                        if trimmed.starts_with('{')
                            && trimmed.ends_with('}')
                            && serde_json::from_str::<Value>(trimmed).is_ok_and(|v| v.is_object())
                        {
                            break;
                        }
                    }
                }
            }
        }
    })
    .await;
    String::from_utf8_lossy(&buf).into_owned()
}

pub(crate) fn hook_failed(error: &Value) -> bool {
    match error {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::String(message) => !message.trim().is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
        Value::Number(_) => true,
    }
}

fn extract_hook_target_path(payload: &Value) -> Option<&str> {
    const POINTERS: &[&str] = &[
        "/toolCall/args/Path",
        "/toolCall/args/path",
        "/toolCall/args/file_path",
        "/toolCall/args/target_file",
        "/toolCall/args/TargetFile",
        "/toolCall/args/AbsolutePath",
        "/tool_input/Path",
        "/tool_input/path",
        "/tool_input/file_path",
        "/tool_input/target_file",
        "/tool_input/TargetFile",
        "/tool_input/AbsolutePath",
        "/Path",
        "/path",
        "/file_path",
        "/target_file",
        "/TargetFile",
        "/AbsolutePath",
    ];
    POINTERS.iter().find_map(|ptr| {
        payload
            .pointer(ptr)
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
    })
}

pub(crate) fn extract_hook_conversation_id(payload: &Value) -> Option<String> {
    payload
        .get("conversationId")
        .or_else(|| payload.get("conversation_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
        .map(str::to_owned)
}

pub(crate) fn extract_hook_tool_name(payload: &Value) -> Option<&str> {
    payload
        .pointer("/toolCall/name")
        .or_else(|| payload.get("tool_name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn extract_hook_tool_call_id(payload: &Value) -> Option<&str> {
    payload
        .pointer("/toolCall/id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

const WORKSPACE_KEYS: [&str; 4] = [
    "workspacePaths",
    "workspace_paths",
    "workspaceRoots",
    "workspace_roots",
];

pub(super) fn extract_workspace_strings(payload: &Value) -> Vec<String> {
    let mut out = Vec::new();
    for key in WORKSPACE_KEYS {
        let Some(items) = payload.get(key).and_then(Value::as_array) else {
            continue;
        };
        for item in items {
            if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                out.push(s.to_owned());
            }
        }
    }
    out
}

fn skip_ascii_ws(bytes: &[u8], pos: &mut usize) {
    while *pos < bytes.len() && matches!(bytes[*pos], b' ' | b'\t' | b'\r' | b'\n') {
        *pos += 1;
    }
}

fn find_json_string_end(bytes: &[u8], start_quote: usize) -> Option<usize> {
    if bytes.get(start_quote) != Some(&b'"') {
        return None;
    }
    let mut i = start_quote + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'"' => return Some(i),
            _ => i += 1,
        }
    }
    None
}

pub(super) struct TruncatedHookFields {
    pub(super) tool_name: Option<String>,
    conversation_id: Option<String>,
    tool_call_id: Option<String>,
    cwd: Option<String>,
    workspace_paths: Vec<String>,
    target_path: Option<String>,
}

pub(super) fn scan_truncated_hook_payload(trimmed: &str) -> Option<TruncatedHookFields> {
    if !trimmed.starts_with('{') {
        return None;
    }
    const PATH_KEYS: [&str; 6] = [
        "Path",
        "path",
        "file_path",
        "target_file",
        "TargetFile",
        "AbsolutePath",
    ];
    let bytes = trimmed.as_bytes();
    let mut pos = 0usize;
    let mut depth = 0usize;
    let mut cwd: Option<String> = None;
    let mut workspace_paths: Vec<String> = Vec::new();
    let mut in_tool_call = false;
    let mut tool_name = None;
    let mut conversation_id = None;
    let mut tool_call_id = None;
    let mut found_keys: [Option<String>; 6] = [None, None, None, None, None, None];

    while pos < bytes.len() {
        skip_ascii_ws(bytes, &mut pos);
        if pos >= bytes.len() {
            break;
        }
        match bytes[pos] {
            b'{' | b'[' => {
                depth += 1;
                pos += 1;
            }
            b'}' | b']' => {
                if depth == 2 {
                    in_tool_call = false;
                }
                depth = depth.saturating_sub(1);
                pos += 1;
            }
            b'"' => {
                let Some(end) = find_json_string_end(bytes, pos) else {
                    break;
                };
                let key_opt = std::str::from_utf8(&bytes[pos..=end])
                    .ok()
                    .and_then(|s| serde_json::from_str::<String>(s).ok());
                pos = end + 1;
                skip_ascii_ws(bytes, &mut pos);
                if pos < bytes.len() && bytes[pos] == b':' {
                    pos += 1;
                    skip_ascii_ws(bytes, &mut pos);
                    let Some(key) = key_opt else {
                        continue;
                    };
                    if depth == 1 && key == "error" {
                        if pos >= bytes.len() {
                            return None;
                        }
                        if bytes[pos..].starts_with(b"null") {
                            pos += 4;
                        } else if bytes[pos..].starts_with(b"false") {
                            pos += 5;
                        } else if bytes[pos] == b'"' {
                            let vend = find_json_string_end(bytes, pos)?;
                            let val = std::str::from_utf8(&bytes[pos..=vend])
                                .ok()
                                .and_then(|s| serde_json::from_str::<String>(s).ok())?;
                            if !val.trim().is_empty() {
                                return None;
                            }
                            pos = vend + 1;
                        } else if bytes[pos] == b'{' || bytes[pos] == b'[' {
                            let closer = if bytes[pos] == b'{' { b'}' } else { b']' };
                            let mut probe = pos + 1;
                            skip_ascii_ws(bytes, &mut probe);
                            if probe < bytes.len() && bytes[probe] == closer {
                                pos = probe + 1;
                            } else {
                                return None;
                            }
                        } else {
                            return None;
                        }
                    } else if depth == 1 && key == "toolCall" && bytes.get(pos) == Some(&b'{') {
                        in_tool_call = true;
                    } else if bytes.get(pos) == Some(&b'"')
                        && ((depth == 1
                            && matches!(
                                key.as_str(),
                                "conversationId" | "conversation_id" | "cwd" | "tool_name"
                            ))
                            || (in_tool_call
                                && depth == 2
                                && matches!(key.as_str(), "id" | "name")))
                    {
                        let Some(vend) = find_json_string_end(bytes, pos) else {
                            break;
                        };
                        if let Ok(s) = std::str::from_utf8(&bytes[pos..=vend])
                            && let Ok(decoded) = serde_json::from_str::<String>(s)
                            && !decoded.trim().is_empty()
                        {
                            match key.as_str() {
                                "name" => tool_name = Some(decoded.trim().to_owned()),
                                "tool_name" => {
                                    tool_name.get_or_insert_with(|| decoded.trim().to_owned());
                                }
                                "id" => tool_call_id = Some(decoded.trim().to_owned()),
                                "cwd" => {
                                    cwd.get_or_insert(decoded);
                                }
                                _ if !decoded.trim().chars().any(char::is_control) => {
                                    conversation_id = Some(decoded.trim().to_owned())
                                }
                                _ => {}
                            }
                        }
                        pos = vend + 1;
                    } else if depth == 1
                        && WORKSPACE_KEYS.contains(&key.as_str())
                        && bytes.get(pos) == Some(&b'[')
                    {
                        pos += 1;
                        while pos < bytes.len() {
                            skip_ascii_ws(bytes, &mut pos);
                            if pos >= bytes.len() {
                                break;
                            }
                            match bytes[pos] {
                                b']' => {
                                    pos += 1;
                                    break;
                                }
                                b',' => pos += 1,
                                b'"' => {
                                    let Some(vend) = find_json_string_end(bytes, pos) else {
                                        pos = bytes.len();
                                        break;
                                    };
                                    if let Ok(s) = std::str::from_utf8(&bytes[pos..=vend])
                                        && let Ok(decoded) = serde_json::from_str::<String>(s)
                                        && !decoded.trim().is_empty()
                                    {
                                        workspace_paths.push(decoded);
                                    }
                                    pos = vend + 1;
                                }
                                _ => break,
                            }
                        }
                    } else if let Some(slot_idx) = PATH_KEYS.iter().position(|k| *k == key)
                        && bytes.get(pos) == Some(&b'"')
                    {
                        let Some(vend) = find_json_string_end(bytes, pos) else {
                            break;
                        };
                        if found_keys[slot_idx].is_none()
                            && let Ok(s) = std::str::from_utf8(&bytes[pos..=vend])
                            && let Ok(decoded) = serde_json::from_str::<String>(s)
                            && !decoded.trim().is_empty()
                        {
                            found_keys[slot_idx] = Some(decoded);
                        }
                        pos = vend + 1;
                    }
                }
            }
            _ => pos += 1,
        }
    }

    Some(TruncatedHookFields {
        tool_name,
        conversation_id,
        tool_call_id,
        cwd,
        workspace_paths,
        target_path: found_keys.into_iter().flatten().next(),
    })
}

fn contains_target(root: &Path, path: &Path) -> bool {
    rel_posix_under(root, path).is_some()
        || rel_posix_under(
            &canonicalize_best_effort(root),
            &canonicalize_best_effort(path),
        )
        .is_some()
}

fn probe_hook_base(cwd: Option<&str>, workspace_paths: &[String], path: &Path) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    let mut push_candidate = |raw: &str| {
        let norm = normalize_msys_path(raw);
        let p = Path::new(norm.as_ref());
        if p.is_absolute()
            && (!path.is_absolute() || contains_target(p, path))
            && !candidates.iter().any(|existing| existing == p)
        {
            candidates.push(p.to_path_buf());
        }
    };
    if let Some(c) = cwd {
        push_candidate(c);
    }
    for root in workspace_paths {
        push_candidate(root);
    }
    if candidates.is_empty() {
        return path
            .parent()
            .filter(|p| p.is_absolute())
            .map(Path::to_path_buf);
    }
    if path.is_absolute() {
        return candidates
            .into_iter()
            .max_by_key(|p| p.components().count());
    }
    if let Some(found) = candidates
        .iter()
        .find(|root| root.join(path).symlink_metadata().is_ok())
    {
        return Some(found.clone());
    }
    if let Some(found_parent) = candidates.iter().find(|root| {
        normalize_lexical(&root.join(path))
            .parent()
            .is_some_and(|parent| parent.is_dir())
    }) {
        return Some(found_parent.clone());
    }
    candidates.into_iter().next()
}

fn hook_policy_root(ws: PathBuf, path: &Path) -> PathBuf {
    if path.is_absolute()
        && let Some(git_root) = find_git_root(path.parent().unwrap_or(path))
    {
        let canon_ws = canonicalize_best_effort(&ws);
        let canon_git = canonicalize_best_effort(&git_root);
        let canon_target = canonicalize_best_effort(path);
        if rel_posix_under(&canon_ws, &canon_git).is_some()
            && (rel_posix_under(&canon_git, &canon_target).is_some()
                || rel_posix_under(&git_root, path).is_some())
        {
            return git_root;
        }
    }
    ws
}

pub(crate) struct ResolvedHookContext {
    pub(crate) ws_root: PathBuf,
    pub(crate) policy_roots: Vec<PathBuf>,
    pub(crate) extra_roots: Vec<PathBuf>,
    pub(crate) target_path: PathBuf,
    pub(crate) conversation_id: Option<String>,
    pub(crate) tool_call_id: Option<String>,
}

pub(super) fn resolve_hook_context(
    raw_path: &str,
    cwd: Option<&str>,
    workspace_paths: &[String],
    conversation_id: Option<String>,
    tool_call_id: Option<String>,
) -> Option<ResolvedHookContext> {
    let norm_path = normalize_msys_path(raw_path);
    let path = PathBuf::from(norm_path.as_ref());
    let base = probe_hook_base(cwd, workspace_paths, &path)?;
    let absolute = resolve_checked_path(&norm_path, &base).ok();
    let mut extra_roots = Vec::new();
    for raw in workspace_paths {
        let norm = normalize_msys_path(raw);
        let candidate = PathBuf::from(norm.as_ref());
        if candidate.is_absolute() && candidate.is_dir() && !extra_roots.contains(&candidate) {
            extra_roots.push(candidate);
        }
    }
    let ws_root = absolute
        .as_ref()
        .and_then(|target| {
            extra_roots
                .iter()
                .filter(|root| contains_target(root, target))
                .max_by_key(|root| root.components().count())
        })
        .unwrap_or(&base)
        .clone();
    if let Some(raw) = cwd {
        let candidate = PathBuf::from(normalize_msys_path(raw).as_ref());
        if candidate.is_absolute() && candidate.is_dir() && !extra_roots.contains(&candidate) {
            extra_roots.push(candidate);
        }
    }
    let policy_root = hook_policy_root(ws_root.clone(), absolute.as_deref().unwrap_or(&path));
    let mut policy_roots = vec![ws_root.clone()];
    for root in [policy_root, base] {
        if !policy_roots.contains(&root) {
            policy_roots.push(root);
        }
    }
    let target_path = if policy_roots.len() > 1 {
        absolute?
    } else {
        path
    };
    Some(ResolvedHookContext {
        ws_root,
        policy_roots,
        extra_roots,
        target_path,
        conversation_id,
        tool_call_id,
    })
}

pub(crate) fn resolve_hook_context_from_value(payload: &Value) -> Option<ResolvedHookContext> {
    resolve_hook_context(
        extract_hook_target_path(payload)?,
        payload.get("cwd").and_then(Value::as_str),
        &extract_workspace_strings(payload),
        extract_hook_conversation_id(payload),
        extract_hook_tool_call_id(payload).map(str::to_owned),
    )
}

#[cfg(test)]
pub(crate) fn resolve_hook_post_tool_target(input: &str) -> Option<(PathBuf, PathBuf)> {
    let trimmed = input.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(payload) = serde_json::from_str::<Value>(trimmed) {
        if hook_failed(&payload["error"]) {
            return None;
        }
        let ctx = resolve_hook_context_from_value(&payload)?;
        return Some((ctx.ws_root, ctx.target_path));
    }
    resolve_truncated_post_tool(trimmed).map(|ctx| (ctx.ws_root, ctx.target_path))
}

pub(crate) fn resolve_truncated_post_tool(trimmed: &str) -> Option<ResolvedHookContext> {
    resolve_truncated_context(scan_truncated_hook_payload(trimmed)?)
}

pub(super) fn resolve_truncated_context(
    scanned: TruncatedHookFields,
) -> Option<ResolvedHookContext> {
    resolve_hook_context(
        scanned.target_path.as_deref()?,
        scanned.cwd.as_deref(),
        &scanned.workspace_paths,
        scanned.conversation_id,
        scanned.tool_call_id,
    )
}

pub(crate) fn collect_safe_session_roots(payload: &Value) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut push_if_safe = |raw: &Value| {
        let Some(path) = normalize_abs_target(Some(raw)) else {
            return;
        };
        if !path.is_dir() || detect_unsafe_fallback_cwd(&path, None).is_some() {
            return;
        }
        let canon = canonicalize_best_effort(&path);
        let duplicate = roots.iter().any(|existing: &PathBuf| {
            let ex_canon = canonicalize_best_effort(existing);
            if cfg!(windows) {
                ex_canon
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&canon.to_string_lossy())
            } else {
                ex_canon == canon
            }
        });
        if !duplicate {
            roots.push(path);
        }
    };

    for key in WORKSPACE_KEYS {
        if let Some(items) = payload.get(key).and_then(Value::as_array) {
            for item in items {
                push_if_safe(item);
            }
        }
    }
    for key in ["cwd", "projectDir", "project_dir"] {
        if let Some(val) = payload.get(key) {
            push_if_safe(val);
        }
    }
    roots
}

pub(crate) fn parse_session_start_ipc_context(raw_stdin: &str) -> (Vec<PathBuf>, Option<String>) {
    let trimmed = raw_stdin.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return (Vec::new(), None);
    }
    let Ok(payload) = serde_json::from_str::<Value>(trimmed) else {
        return (Vec::new(), None);
    };
    let roots = collect_safe_session_roots(&payload);
    let conv_id = extract_hook_conversation_id(&payload);
    (roots, conv_id)
}

#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn truncated_hook_scanner_never_panics_and_matches_full_parse(
            ws_leaf in "[a-zA-Z0-9_-]{1,12}",
            file_leaf in "[a-zA-Z0-9_-]{1,12}",
            conv_id in "[a-zA-Z0-9_-]{1,16}",
            call_id in "[a-zA-Z0-9_-]{1,16}",
            body_tail in ".{0,80}",
            cut_ratio in 0usize..=100usize,
        ) {
            let ws = format!("C:/ws/{ws_leaf}");
            let target = format!("{ws}/src/{file_leaf}.rs");
            // Preserve realistic key ordering where `"Path"` precedes a large trailing `"Content"` body.
            let full_json = format!(
                "{{\"conversationId\":{},\"workspacePaths\":[{}],\"toolCall\":{{\"id\":{},\"name\":\"write_file\",\"args\":{{\"Path\":{},\"Content\":{}}}}}}}",
                serde_json::to_string(&conv_id).expect("json conv_id"),
                serde_json::to_string(&ws).expect("json ws"),
                serde_json::to_string(&call_id).expect("json call_id"),
                serde_json::to_string(&target).expect("json target"),
                serde_json::to_string(&body_tail).expect("json body_tail"),
            );

            // Any UTF-8 prefix truncation must never panic.
            let target_byte = (full_json.len() * cut_ratio) / 100;
            let mut cut = target_byte.min(full_json.len());
            while cut > 0 && !full_json.is_char_boundary(cut) {
                cut -= 1;
            }
            let _ = scan_truncated_hook_payload(&full_json[..cut]);

            // Truncating right inside the trailing `"Content"` field must still recover
            // the exact target path, conversationId, and toolCallId that full JSON parsing extracts.
            let content_idx = full_json.find("\"Content\"").expect("Content key exists");
            let truncated = &full_json[..content_idx + 10];
            let scanned = scan_truncated_hook_payload(truncated)
                .expect("truncated payload after Path must recover hook metadata");
            let parsed: Value = serde_json::from_str(&full_json).expect("valid full json");
            prop_assert_eq!(scanned.target_path.as_deref(), extract_hook_target_path(&parsed));
            prop_assert_eq!(scanned.tool_name.as_deref(), extract_hook_tool_name(&parsed));
            prop_assert_eq!(scanned.conversation_id, extract_hook_conversation_id(&parsed));
            prop_assert_eq!(scanned.tool_call_id.as_deref(), extract_hook_tool_call_id(&parsed));
        }
    }
}
