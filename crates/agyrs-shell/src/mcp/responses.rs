//! MCP tool response formatting, `structuredContent` envelope wrapping, and error responses.
//!
//! All payload compacting, healthy `doctor` projection, `previewOverlap` deduplication,
//! canonical key ordering, and compact screen checks (1024..=9800 B, plugin default 9216 B) live in [`crate::shared::present`].

use crate::jobs::StreamSelection;
use crate::shared::limits::MAX_COMPACT_SCREEN_BYTES;
use crate::shared::present::{PresentOptions, present_value};
use crate::shared::settings::{
    configured_preview_bytes, is_structured_content_enabled, use_compact,
};
use serde_json::{Map, Value, json};

pub(crate) fn resolve_compact_text_budget(
    compact_enabled: bool,
    structured_enabled: bool,
    preview_bytes: usize,
) -> Option<usize> {
    if compact_enabled && !structured_enabled && preview_bytes <= MAX_COMPACT_SCREEN_BYTES {
        Some(preview_bytes)
    } else {
        None
    }
}

/// Returns `Some(budget)` when compact text-only screen fitting is active: compact enabled,
/// `structuredContent` disabled, and `AGYRS_SHELL_DEFAULT_PREVIEW_BYTES` configured within
/// `MIN_PREVIEW_BYTES..=MAX_COMPACT_SCREEN_BYTES` (1,024..=9,800 B). Leaving it unset stays at
/// `DEFAULT_PREVIEW_BYTES` (16 KiB) and returns `None`.
pub fn compact_text_budget(compact: Option<bool>) -> Option<usize> {
    resolve_compact_text_budget(
        use_compact(compact),
        is_structured_content_enabled(),
        configured_preview_bytes(),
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
pub fn tool_ok_json(payload: Value, compact: Option<bool>, omit_unselected_cursors: bool) -> Value {
    tool_read_ok_json(payload, compact, omit_unselected_cursors, None)
}

/// Variant of [`tool_ok_json`] used by `log_read` and `job_wait` so unselected empty streams
/// can be omitted cleanly in compact terminal reads.
pub(crate) fn tool_read_ok_json(
    payload: Value,
    compact: Option<bool>,
    omit_unselected_cursors: bool,
    selected_stream: Option<StreamSelection>,
) -> Value {
    let presented = present_mcp_payload(
        payload,
        use_compact(compact),
        omit_unselected_cursors,
        selected_stream,
    );
    wrap_tool_result(presented, false, is_structured_content_enabled())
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
        "wsl_doctor" => Some(
            "MCP error -32602: Tool 'wsl_doctor' not found; moved to CLI: run 'agyrs wsl-doctor --json'.",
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
        return matches!(
            code,
            "JOB_NOT_FOUND"
                | "LOG_NOT_FOUND"
                | "CWD_REQUIRED"
                | "INVALID_CWD"
                | "CWD_PROBE_TIMEOUT"
                | "BASH_NOT_FOUND"
                | "PWSH_NOT_FOUND"
                | "PYTHON_NOT_FOUND"
                | "PWSH_PROBE_FAILED"
                | "BASH_PROBE_FAILED"
                | "PROGRAM_NOT_FOUND"
                | "PWSH_DETECTION_TIMEOUT"
                | "PYTHON_DETECTION_TIMEOUT"
                | "BASH_DETECTION_TIMEOUT"
                | "WSL_NOT_FOUND"
                | "WSL_DISTRO_NOT_FOUND"
                | "WSL_VERSION_UNSUPPORTED"
                | "WSL_BASH_NOT_FOUND"
                | "WSL_PYTHON_NOT_FOUND"
                | "WSL_JOB_CONTROL_UNAVAILABLE"
                | "WSL_UNAVAILABLE"
                | "WSL_DETECTION_TIMEOUT"
                | "SPAWN_FAILED"
                | "EXEC_FAILED"
                | "EXEC_QUEUE_TIMEOUT"
                | "EXEC_CANCELLED"
                | "TOO_MANY_JOBS"
                | "SERVER_CLOSED"
                | "PATHCONV_PRECHECK_LIMIT"
        );
    }
    if obj.get("ok") == Some(&Value::Bool(false))
        && let Some(results) = obj.get("results").and_then(Value::as_array)
        && !results.is_empty()
    {
        return results
            .iter()
            .all(|item| item.get("error_code").and_then(Value::as_str) == Some("JOB_NOT_FOUND"));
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
    fn resolves_dynamic_compact_text_budget_up_to_cap_and_disables_default_16k() {
        use crate::shared::limits::{
            COMPACT_SCREEN_BYTES, DEFAULT_PLUGIN_COMPACT_SCREEN_BYTES, DEFAULT_PREVIEW_BYTES,
            MAX_COMPACT_SCREEN_BYTES,
        };

        assert_eq!(
            resolve_compact_text_budget(true, false, COMPACT_SCREEN_BYTES),
            Some(4_096)
        );
        assert_eq!(
            resolve_compact_text_budget(true, false, DEFAULT_PLUGIN_COMPACT_SCREEN_BYTES),
            Some(9_216)
        );
        assert_eq!(
            resolve_compact_text_budget(true, false, MAX_COMPACT_SCREEN_BYTES),
            Some(9_800)
        );
        assert_eq!(
            resolve_compact_text_budget(true, false, DEFAULT_PREVIEW_BYTES),
            None
        );
        assert_eq!(
            resolve_compact_text_budget(true, false, MAX_COMPACT_SCREEN_BYTES + 1),
            None
        );
        assert_eq!(
            resolve_compact_text_budget(false, false, DEFAULT_PLUGIN_COMPACT_SCREEN_BYTES),
            None
        );
        assert_eq!(
            resolve_compact_text_budget(true, true, DEFAULT_PLUGIN_COMPACT_SCREEN_BYTES),
            None
        );
    }

    #[test]
    fn exec_cancelled_is_treated_as_tool_level_error() {
        assert!(is_tool_level_error_payload(&json!({
            "error_code": "EXEC_CANCELLED",
            "message": "Execution cancelled."
        })));
    }
}
