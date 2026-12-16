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
    wrap_tool_result(presented, false, include_structured(host))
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
    let bare = tool_name.strip_prefix("agyrs_agyrs_").unwrap_or(tool_name);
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
pub fn tool_error_json(payload: Value, compact: Option<bool>) -> Value {
    let presented = present_mcp_payload(payload, use_compact(compact), false, None);
    wrap_tool_result(presented, true, false)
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
