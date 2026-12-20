//! MCP tool response formatting, `structuredContent` envelope wrapping, and error responses.
//!
//! All payload compacting, healthy `doctor` projection, `previewOverlap` deduplication,
//! canonical key ordering, and compact screen checks live in [`crate::shared::present`].

use crate::jobs::StreamSelection;
use crate::shared::error_code::{ErrorCode, all_batch_items_rejected};
use crate::shared::present::{PresentOptions, present_value};
use crate::shared::settings::{
    configured_preview_bytes, configured_structured_content, use_compact,
};
use agyrs_core::budget::{
    json_string_encoded_len, mcp_result_wire_len, slice_prefix_for_json_budget,
};
use agyrs_core::limits::{HostKind, HostProfile};
use serde_json::{Map, Value, json};

pub(crate) fn resolve_compact_text_budget(
    compact_enabled: bool,
    structured_enabled: bool,
    preview_bytes: usize,
    inline_max_bytes: usize,
) -> Option<usize> {
    (compact_enabled && !structured_enabled).then_some(preview_bytes.min(inline_max_bytes))
}

fn include_structured(host: HostProfile) -> bool {
    configured_structured_content().unwrap_or(host.kind != HostKind::Codex)
}

pub fn compact_text_budget(host: HostProfile) -> Option<usize> {
    resolve_compact_text_budget(
        use_compact(None),
        include_structured(host),
        configured_preview_bytes(),
        host.inline_max_bytes,
    )
}

fn stream_name(sel: Option<StreamSelection>) -> Option<&'static str> {
    match sel {
        Some(StreamSelection::Stdout) => Some("stdout"),
        Some(StreamSelection::Stderr) => Some("stderr"),
        Some(StreamSelection::Both) | None => None,
    }
}

/// Apply the unified presentation pipeline to an MCP tool payload.
pub(crate) fn present_mcp_payload(
    payload: Value,
    compact: bool,
    omit_unselected_cursors: bool,
    selected_stream: Option<StreamSelection>,
) -> Value {
    present_value(
        payload,
        PresentOptions::new(
            compact,
            omit_unselected_cursors,
            stream_name(selected_stream),
        ),
    )
}

fn wrap_presented_text(
    text: String,
    presented: Value,
    is_error: bool,
    include_structured: bool,
) -> Value {
    let mut out = Map::new();
    out.insert(
        "content".to_string(),
        json!([{ "type": "text", "text": text }]),
    );
    if is_error {
        out.insert("isError".to_string(), Value::Bool(true));
    } else if include_structured {
        out.insert("structuredContent".to_string(), presented);
    }
    Value::Object(out)
}

fn wrap_tool_result(presented: Value, is_error: bool, include_structured: bool) -> Value {
    let text = serde_json::to_string(&presented).expect("JSON Value serializes to string");
    wrap_presented_text(text, presented, is_error, include_structured)
}

/// Conservative estimate of the complete JSON-RPC frame sent by the shared MCP transport.
///
/// The transport adds `resultType` for the modern protocol and the request id is not known at
/// this layer.  A numeric zero keeps the calculation deterministic while the extra reserve covers
/// the decoration and ordinary numeric/string request ids.  The content text is still measured
/// with [`json_string_encoded_len`] so quotes, backslashes, and control characters are counted
/// after the second JSON serialization.
fn response_wire_len(result: &Value) -> usize {
    let text_wire = result
        .get("content")
        .and_then(Value::as_array)
        .and_then(|parts| parts.first())
        .and_then(|part| part.get("text"))
        .and_then(Value::as_str)
        .map(json_string_encoded_len)
        .unwrap_or_default();
    let exact = mcp_result_wire_len(result);
    // Keep the explicit encoded-text calculation in the accounting path. `exact` also includes
    // the envelope and structuredContent, while `text_wire` catches an unexpected non-string
    // content shape without making the helper optimistic.
    exact.max(text_wire)
}

#[derive(Clone)]
enum PayloadPath {
    Key(String),
    Index(usize),
}

fn is_clip_field(key: Option<&str>) -> bool {
    matches!(
        key,
        Some(
            "stdout"
                | "stderr"
                | "stdout_tail"
                | "stderr_tail"
                | "output"
                | "body"
                | "diagnostic"
                | "error"
                | "message"
                | "text"
                | "verify_summary"
        )
    )
}

fn find_longest_clip_path(
    value: &Value,
    key: Option<&str>,
    path: &mut Vec<PayloadPath>,
    best: &mut Option<(Vec<PayloadPath>, usize)>,
) {
    match value {
        Value::String(text) if is_clip_field(key) && text.len() > 64 => {
            if best.as_ref().is_none_or(|(_, len)| text.len() > *len) {
                *best = Some((path.clone(), text.len()));
            }
        }
        Value::Object(map) => {
            for (child_key, child) in map {
                path.push(PayloadPath::Key(child_key.clone()));
                find_longest_clip_path(child, Some(child_key), path, best);
                path.pop();
            }
        }
        Value::Array(items) => {
            for (index, child) in items.iter().enumerate() {
                path.push(PayloadPath::Index(index));
                find_longest_clip_path(child, key, path, best);
                path.pop();
            }
        }
        _ => {}
    }
}

fn string_at_path_mut<'a>(value: &'a mut Value, path: &[PayloadPath]) -> Option<&'a mut String> {
    let mut current = value;
    for segment in path {
        current = match segment {
            PayloadPath::Key(key) => current.get_mut(key)?,
            PayloadPath::Index(index) => current.get_mut(*index)?,
        };
    }
    match current {
        Value::String(text) => Some(text),
        _ => None,
    }
}

fn path_is_batch_result(path: &[PayloadPath]) -> bool {
    path.windows(2).any(
        |parts| matches!(parts, [PayloadPath::Key(key), PayloadPath::Index(_)] if key == "results"),
    )
}

fn slice_suffix_for_json_budget(text: &str, max_encoded_bytes: usize) -> &str {
    if max_encoded_bytes <= 2 || text.is_empty() {
        return "";
    }
    let mut encoded = 2usize;
    let mut start = text.len();
    for (idx, ch) in text.char_indices().rev() {
        let cost = json_string_encoded_len(&text[idx..idx + ch.len_utf8()]).saturating_sub(2);
        if encoded.saturating_add(cost) > max_encoded_bytes {
            break;
        }
        encoded += cost;
        start = idx;
    }
    &text[start..]
}

fn clip_json_string(text: &str, max_encoded_bytes: usize, keep_tail: bool) -> String {
    if json_string_encoded_len(text) <= max_encoded_bytes {
        return text.to_owned();
    }
    if max_encoded_bytes <= 2 {
        return String::new();
    }
    // Tail-selected streams must remain a byte-for-byte suffix so callers can recognize the
    // selected marker and continue through log_read. A wrapper-level emergency fit has already
    // marked the surrounding payload as truncated, so inserting a notice into the stream would
    // make repeated fitting non-idempotent and corrupt the suffix on the next pass.
    if keep_tail {
        return slice_suffix_for_json_budget(text, max_encoded_bytes).to_owned();
    }
    const NOTICE: &str = "... [truncated for wire budget]";
    let notice_len = json_string_encoded_len(NOTICE);
    if notice_len >= max_encoded_bytes {
        return if keep_tail {
            slice_suffix_for_json_budget(text, max_encoded_bytes).to_owned()
        } else {
            slice_prefix_for_json_budget(text, max_encoded_bytes).to_owned()
        };
    }
    let prefix_budget = max_encoded_bytes
        .saturating_sub(notice_len)
        .saturating_add(2);
    if keep_tail {
        let tail = slice_suffix_for_json_budget(text, prefix_budget);
        format!("{NOTICE}{tail}")
    } else {
        let prefix = slice_prefix_for_json_budget(text, prefix_budget);
        format!("{prefix}{NOTICE}")
    }
}

fn retain_continuation_fields(original: &Value) -> Value {
    let mut out = Map::new();
    if let Some(map) = original.as_object() {
        for key in [
            "ok",
            "exit_code",
            "error_code",
            "status",
            "wait_reason",
            "log_id",
            "audit_id",
            "read_hint",
            "cursor",
            "stdout_offset",
            "stderr_offset",
            "next_offset",
            "next_stderr_offset",
            "remaining",
            "complete",
        ] {
            if let Some(value) = map.get(key) {
                out.insert(key.to_owned(), value.clone());
            }
        }
    }
    out.insert("truncated".to_owned(), Value::Bool(true));
    out.insert(
        "hint".to_owned(),
        Value::String("Output truncated for the MCP wire budget. Use log_read with the supplied continuation.".to_owned()),
    );
    Value::Object(out)
}

fn fit_presented_to_wire(
    mut presented: Value,
    is_error: bool,
    include_structured: bool,
    max_wire_bytes: usize,
) -> Value {
    for _ in 0..64 {
        let candidate = wrap_tool_result(presented.clone(), is_error, include_structured);
        if response_wire_len(&candidate) <= max_wire_bytes {
            return presented;
        }
        let mut path = Vec::new();
        let mut best = None;
        find_longest_clip_path(&presented, None, &mut path, &mut best);
        let Some((path, _)) = best else {
            break;
        };
        let has_cursor = presented.get("cursor").is_some();
        let Some(text) = string_at_path_mut(&mut presented, &path) else {
            break;
        };
        let current = json_string_encoded_len(text);
        let target = current.saturating_div(2).max(64);
        // A wrapper-level emergency fit must keep the end of every stream field. Explicit tail
        // selections and batch failure diagnostics commonly remain in `stdout`/`stderr` rather
        // than the optional `*_tail` field, so prefix clipping can lose the only actionable marker.
        let keep_tail = path.last().is_some_and(|segment| {
            matches!(segment, PayloadPath::Key(key) if matches!(key.as_str(), "stdout_tail" | "stderr_tail"))
        }) || (path_is_batch_result(&path)
            || has_cursor)
            && path.last().is_some_and(|segment| {
                matches!(segment, PayloadPath::Key(key) if matches!(key.as_str(), "stdout" | "stderr"))
            });
        let next = clip_json_string(text, target, keep_tail);
        if next == *text {
            break;
        }
        *text = next;
    }

    let fallback = retain_continuation_fields(&presented);
    if response_wire_len(&wrap_tool_result(
        fallback.clone(),
        is_error,
        include_structured,
    )) <= max_wire_bytes
    {
        return fallback;
    }
    // A very small host limit can leave no room for a full continuation envelope. Keep the
    // machine-readable truncation marker valid JSON and let the caller retry through paging.
    json!({"truncated": true})
}

fn wrap_tool_result_for_host(
    presented: Value,
    is_error: bool,
    include_structured: bool,
    host: HostProfile,
) -> Value {
    let direct = wrap_tool_result(presented.clone(), is_error, include_structured);
    if response_wire_len(&direct) <= host.inline_max_bytes {
        return direct;
    }

    // The text form is the compatibility path for existing clients. Drop the duplicate
    // structuredContent only when retaining both copies would exceed the host cap.
    let include_structured = include_structured
        && response_wire_len(&wrap_tool_result(presented.clone(), is_error, false))
            > host.inline_max_bytes;
    let fitted = fit_presented_to_wire(
        presented,
        is_error,
        include_structured,
        host.inline_max_bytes,
    );
    let result = wrap_tool_result(fitted, is_error, include_structured);
    if response_wire_len(&result) <= host.inline_max_bytes {
        result
    } else {
        wrap_tool_result(json!({"truncated": true}), is_error, false)
    }
}

/// Format a normal MCP JSON tool result, attaching `structuredContent` when enabled.
pub fn tool_ok_json(payload: Value, host: HostProfile) -> Value {
    tool_read_ok_json(payload, host, false, None)
}

/// Variant of [`tool_ok_json`] used by `log_read` and `job_wait` so unselected empty streams
/// can be omitted cleanly in compact terminal reads.
pub(crate) fn tool_read_ok_json(
    payload: Value,
    host: HostProfile,
    omit_unselected_cursors: bool,
    selected_stream: Option<StreamSelection>,
) -> Value {
    let presented = present_mcp_payload(
        payload,
        use_compact(None),
        omit_unselected_cursors,
        selected_stream,
    );
    wrap_tool_result_for_host(presented, false, include_structured(host), host)
}

fn tool_error_text(text: String) -> Value {
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": true,
    })
}

/// Format an invalid-arguments MCP `-32602` tool error result (without `structuredContent`).
pub fn tool_invalid_params(tool_name: &str, message: &str) -> Value {
    tool_error_text(format!(
        "MCP error -32602: Invalid arguments for tool {tool_name}: {message}"
    ))
}

pub(crate) fn retired_diagnostic_hint(tool_name: &str) -> Option<&'static str> {
    // Tool registries may add the `agyrs_` namespace once or more than once
    // before dispatch reaches this helper. Keep retired-tool diagnostics
    // stable across those namespaced forms.
    let bare = tool_name.trim_start_matches("agyrs_");
    match bare {
        "doctor" => Some(
            "MCP error -32602: Tool 'doctor' not found; moved to CLI: run 'agyrs doctor --json'.",
        ),
        "port_listeners" => Some(
            "MCP error -32602: Tool 'port_listeners' not found; moved to CLI: run 'agyrs port-listeners <PORT> --json'.",
        ),
        "file_locks" => Some(
            "MCP error -32602: Tool 'file_locks' not found; moved to CLI: run 'agyrs file-locks <PATH> --json'.",
        ),
        "job_write" => Some(
            "MCP error -32602: Tool 'job_write' is retired; send one-shot stdin with job_start or exec instead.",
        ),
        _ => None,
    }
}

/// Format an unknown-tool MCP `-32602` tool error result (without `structuredContent`).
pub(crate) fn tool_not_found(tool_name: &str) -> Value {
    if let Some(hint) = retired_diagnostic_hint(tool_name) {
        return tool_error_text(hint.to_string());
    }
    tool_error_text(format!("MCP error -32602: Tool {tool_name} not found"))
}

/// Returns `true` when a shell MCP payload represents a tool-level failure (missing handle,
/// invalid/missing cwd, runtime unavailable, spawn failure, or job limit) rather than a command
/// that ran and exited non-zero or a readiness wait timeout.
pub(crate) fn is_tool_level_error_payload(payload: &Value) -> bool {
    let Some(obj) = payload.as_object() else {
        return false;
    };
    if let Some(code) = obj.get("error_code").and_then(Value::as_str) {
        return ErrorCode::from_code_str(code).is_some_and(ErrorCode::is_tool_level_error);
    }
    if obj.get("ok") == Some(&Value::Bool(false))
        && let Some(results) = obj.get("results").and_then(Value::as_array)
    {
        if obj
            .get("total")
            .and_then(Value::as_u64)
            .is_some_and(|n| n > results.len() as u64)
        {
            return payload["all_rejected"] == true;
        }
        return all_batch_items_rejected(results);
    }
    false
}

/// Format a structured JSON tool error payload.
/// Always sets `isError: true` and omits `structuredContent`.
#[cfg(test)]
fn tool_error_json(payload: Value, compact: Option<bool>) -> Value {
    tool_error_json_for_host(payload, compact, HostProfile::resolve(""))
}

/// Host-budgeted variant used by Shell dispatch after a command-level payload is classified as a
/// tool error. It keeps the error response inside the same final JSON-RPC ceiling as successful
/// Shell responses while preserving the public host-independent helper above.
pub(crate) fn tool_error_json_for_host(
    payload: Value,
    compact: Option<bool>,
    host: HostProfile,
) -> Value {
    let presented = present_mcp_payload(payload, use_compact(compact), false, None);
    wrap_tool_result_for_host(presented, true, false, host)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_invalid_params_matches_sdk_format_without_structured_content() {
        let err = tool_invalid_params("exec", "command must be a non-empty string.");
        assert_eq!(err["isError"], Value::Bool(true));
        assert!(err.get("structuredContent").is_none());
        let text = err["content"][0]["text"].as_str().unwrap();
        assert_eq!(
            text,
            "MCP error -32602: Invalid arguments for tool exec: command must be a non-empty string."
        );
    }

    #[test]
    fn tool_error_json_sets_is_error_and_omits_structured_content() {
        let err = tool_error_json(json!({ "ok": false, "hint": "timed out" }), Some(true));
        assert_eq!(err["isError"], Value::Bool(true));
        assert!(err.get("structuredContent").is_none());
        let body: Value =
            serde_json::from_str(err["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(body["ok"], Value::Bool(false));
        assert_eq!(body["hint"], Value::String("timed out".to_string()));
        assert!(body.get("error_code").is_none());
    }

    #[test]
    fn diagnostic_ordering_places_priority_keys_ahead_of_body_and_strips_false_truncated() {
        let payload = json!({
            "owners": [{ "pid": 42 }],
            "port_listeners": [{ "pid": 7, "port": 8080 }],
            "excluded": ["system"],
            "port": 8080,
            "warnings": ["partial scan"],
            "hint": "stop owner",
            "error_code": "PORT_IN_USE",
            "ok": false,
            "path": "C:\\demo.txt",
            "truncated": false
        });
        let presented = present_mcp_payload(payload, true, false, None);
        let keys: Vec<&str> = presented
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            vec![
                "ok",
                "error_code",
                "hint",
                "warnings",
                "port",
                "excluded",
                "port_listeners",
                "owners",
                "path",
            ]
        );
        assert!(!keys.contains(&"truncated"));
    }

    #[test]
    fn compact_terminal_single_stream_read_omits_empty_unselected_stream() {
        let payload = json!({
            "job_id": "job-1",
            "status": "exited",
            "still_running": false,
            "exit_code": 0,
            "stdout": "early",
            "stdout_offset": 0,
            "next_offset": 5,
            "stdout_bytes": 5,
            "stdout_readable_bytes": 5,
            "stdout_log_truncated": false,
            "stderr_bytes": 0,
            "stderr_readable_bytes": 0,
            "stderr_log_truncated": false,
            "log_truncated": false
        });
        let presented = present_mcp_payload(payload, true, true, Some(StreamSelection::Stdout));
        let obj = presented.as_object().unwrap();
        assert_eq!(obj["stdout"], json!("early"));
        assert!(!obj.contains_key("stderr_bytes"));
        assert!(!obj.contains_key("stderr_readable_bytes"));
        assert!(!obj.contains_key("next_offset"));
    }

    #[test]
    fn compact_text_respects_both_host_and_preview_limits() {
        let budget = resolve_compact_text_budget;
        assert_eq!(budget(true, false, 16_384, 9_800), Some(9_800));
        assert_eq!(budget(true, false, 16_384, 16_384), Some(16_384));
        assert_eq!(budget(true, false, 9_216, 16_384), Some(9_216));
        assert_eq!(budget(true, false, 9_216, 1_024), Some(1_024));
        assert_eq!(budget(false, false, 9_216, 9_800), None);
        assert_eq!(budget(true, true, 9_216, 9_800), None);
    }

    #[test]
    fn host_wrapper_fits_dense_content_and_preserves_log_continuation() {
        let host = HostProfile {
            kind: HostKind::Codex,
            inline_max_bytes: 4_096,
        };
        let presented = present_mcp_payload(
            json!({
                "exit_code": 0,
                "stdout": "\"\\\n中文🚀".repeat(1_500),
                "log_id": "log-dense",
                "read_hint": "log_read {\"log_id\":\"log-dense\",\"offset_bytes\":0}"
            }),
            true,
            false,
            None,
        );
        let result = wrap_tool_result_for_host(presented, false, false, host);
        assert!(response_wire_len(&result) <= host.inline_max_bytes);
        let body: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(body["log_id"], "log-dense");
        assert!(
            body["read_hint"]
                .as_str()
                .unwrap()
                .starts_with("log_read {")
        );
        assert!(body["stdout"].as_str().unwrap().contains("truncated"));
    }

    #[test]
    fn host_wrapper_accounts_for_structured_content_duplication() {
        let host = HostProfile {
            kind: HostKind::Generic,
            inline_max_bytes: 4_096,
        };
        let presented = json!({
            "stdout": "\"".repeat(3_000),
            "log_id": "log-structured",
            "read_hint": "log_read {\"log_id\":\"log-structured\",\"offset_bytes\":0}"
        });
        let result = wrap_tool_result_for_host(presented, false, true, host);
        assert!(response_wire_len(&result) <= host.inline_max_bytes);
        let body: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(body["log_id"], "log-structured");
        assert!(
            body["read_hint"]
                .as_str()
                .unwrap()
                .starts_with("log_read {")
        );
        if result.get("structuredContent").is_some() {
            assert!(response_wire_len(&result) <= host.inline_max_bytes);
        }
    }

    #[test]
    fn exec_cancelled_is_treated_as_tool_level_error() {
        assert!(is_tool_level_error_payload(&json!({
            "error_code": "EXEC_CANCELLED",
            "message": "Execution cancelled."
        })));
        assert!(is_tool_level_error_payload(&json!({
            "error_code": "HOST_APPROVAL_REQUIRED",
            "hint": "Blocked high-risk command (git push)."
        })));
        assert!(is_tool_level_error_payload(&json!({
            "ok": false,
            "results": [
                { "error_code": "HOST_APPROVAL_REQUIRED" },
                { "error_code": "JOB_NOT_FOUND" }
            ]
        })));
        assert!(!is_tool_level_error_payload(&json!({
            "ok": false,
            "results": [
                { "exit_code": 0 },
                { "error_code": "HOST_APPROVAL_REQUIRED" }
            ]
        })));
    }
}
