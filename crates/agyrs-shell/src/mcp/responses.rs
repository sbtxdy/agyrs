//! MCP tool response formatting, `structuredContent` envelope wrapping, and error responses.
//!
//! All payload compacting, healthy `doctor` projection, `previewOverlap` deduplication,
//! canonical key ordering, and compact screen checks live in [`crate::shared::present`].

use crate::jobs::StreamSelection;
pub(crate) use crate::shared::error_code::is_tool_level_error_payload;
use crate::shared::present::{PresentOptions, present_value, wrap_tool_result};
use crate::shared::settings::{
    configured_preview_bytes, is_structured_content_enabled, use_compact,
};
use agyrs_core::budget::{
    json_string_encoded_len, mcp_result_wire_len, slice_prefix_for_json_budget,
};
use agyrs_core::limits::HostProfile;
use serde_json::{Map, Value, json};

mod batch;

pub(crate) fn resolve_compact_text_budget(
    compact_enabled: bool,
    structured_enabled: bool,
    preview_bytes: usize,
    inline_max_bytes: usize,
) -> Option<usize> {
    (compact_enabled && !structured_enabled).then_some(preview_bytes.min(inline_max_bytes))
}

pub fn compact_text_budget(host: HostProfile) -> Option<usize> {
    resolve_compact_text_budget(
        use_compact(None),
        is_structured_content_enabled(),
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

/// Conservative estimate of the complete JSON-RPC frame sent by the shared MCP transport.
///
/// The caller has deducted request ID and protocol bytes beyond the shared frame reserve.
/// Measure the content text after JSON escaping, including quotes and control characters.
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
        Value::String(text) if is_clip_field(key) => {
            let encoded = json_string_encoded_len(text);
            if encoded > 64 && best.as_ref().is_none_or(|(_, len)| encoded > *len) {
                *best = Some((path.clone(), encoded));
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

fn rewind_paged_continuation(
    map: &mut Map<String, Value>,
    clipped_stdout: bool,
    clipped_stderr: bool,
) {
    if !clipped_stdout && !clipped_stderr {
        return;
    }
    let mut rewound = false;
    if clipped_stdout && let Some(start) = map.get("stdout_offset").cloned() {
        map.insert("next_offset".to_owned(), start.clone());
        if let Some(args) = map
            .get_mut("cursor")
            .and_then(Value::as_object_mut)
            .and_then(|cursor| cursor.get_mut("arguments"))
            .and_then(Value::as_object_mut)
        {
            args.insert("offset_bytes".to_owned(), start);
        }
        rewound = true;
    }
    if clipped_stderr && let Some(start) = map.get("stderr_offset").cloned() {
        map.insert("next_stderr_offset".to_owned(), start.clone());
        if let Some(args) = map
            .get_mut("cursor")
            .and_then(Value::as_object_mut)
            .and_then(|cursor| cursor.get_mut("arguments"))
            .and_then(Value::as_object_mut)
        {
            args.insert("stderr_offset_bytes".to_owned(), start);
        }
        rewound = true;
    }
    if rewound {
        map.insert("complete".to_owned(), Value::Bool(false));
        map.insert("truncated".to_owned(), Value::Bool(true));
        if map.get("remaining").and_then(Value::as_u64) == Some(0) {
            map.remove("remaining");
        }
        // `read_hint` may carry a stale next offset; drop it so callers use the rewound cursor or
        // `stdout_offset`/`stderr_offset` rather than skipping clipped bytes.
        map.remove("read_hint");
    }
}

const CLIP_NOTICE: &str = "... [truncated for wire budget]";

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
    let notice_len = json_string_encoded_len(CLIP_NOTICE);
    if notice_len >= max_encoded_bytes {
        return slice_prefix_for_json_budget(text, max_encoded_bytes).to_owned();
    }
    let prefix_budget = max_encoded_bytes
        .saturating_sub(notice_len)
        .saturating_add(2);
    let prefix = slice_prefix_for_json_budget(text, prefix_budget);
    format!("{prefix}{CLIP_NOTICE}")
}

fn retain_continuation_fields(
    original: &Value,
    is_error: bool,
    include_structured: bool,
    max_wire_bytes: usize,
    forward_paged: bool,
) -> Value {
    let mut out = Map::new();
    if let Some(map) = original.as_object() {
        if map.contains_key("results")
            || map.contains_key("result_cursor")
            || map.contains_key("failure_summary")
            || map.contains_key("total")
        {
            return batch::retain_batch_continuation_fields(
                map,
                is_error,
                include_structured,
                max_wire_bytes,
            );
        }
        for key in [
            "ok",
            "exit_code",
            "error_code",
            "status",
            "wait_reason",
            "status_known",
            "job_id",
            "still_running",
            "kill_failed",
            "timed_out",
            "discarded",
            "pid",
            "port",
            "owner_pid",
            "owned_by_job",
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
        if forward_paged {
            let had_stdout = map
                .get("stdout")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty());
            let had_stderr = map
                .get("stderr")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty());
            rewind_paged_continuation(&mut out, had_stdout, had_stderr);
        }
    }
    out.insert("truncated".to_owned(), Value::Bool(true));
    let has_continuation = out.get("cursor").is_some_and(Value::is_object)
        || ["log_id", "read_hint"].iter().any(|key| {
            out.get(*key)
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
        });
    out.insert(
        "hint".to_owned(),
        Value::String(
            if has_continuation {
                "Output truncated for the MCP wire budget. Use log_read with the supplied continuation."
            } else {
                "Output truncated for the MCP wire budget. Reduce requested output or raise AGYRS_MAX_INLINE_BYTES."
            }
            .to_owned(),
        ),
    );
    Value::Object(out)
}

fn fit_presented_to_wire(
    mut presented: Value,
    is_error: bool,
    include_structured: bool,
    max_wire_bytes: usize,
    forward_paged: bool,
) -> Value {
    let mut clipped_stdout = false;
    let mut clipped_stderr = false;
    for _ in 0..64 {
        let candidate = wrap_tool_result(presented.clone(), is_error, include_structured);
        if response_wire_len(&candidate) <= max_wire_bytes {
            return presented;
        }
        if let Some(map) = presented.as_object_mut()
            && map.contains_key("job_id")
            && (map.shift_remove("command").is_some() || map.shift_remove("cwd").is_some())
        {
            map.insert("summary_truncated".into(), Value::Bool(true));
            continue;
        }
        let mut path = Vec::new();
        let mut best = None;
        find_longest_clip_path(&presented, None, &mut path, &mut best);
        let Some((path, _)) = best else {
            break;
        };
        let has_cursor = presented.get("cursor").is_some_and(Value::is_object);
        let last_key = path.last().and_then(|segment| match segment {
            PayloadPath::Key(key) => Some(key.clone()),
            PayloadPath::Index(_) => None,
        });
        let Some(text) = string_at_path_mut(&mut presented, &path) else {
            break;
        };
        let current = json_string_encoded_len(text);
        let target = current.saturating_div(2).max(64);
        // Keep the end of tail-selected and batch diagnostic streams so failure markers survive,
        // but never drop the head of a forward-paged log_read stream.
        let keep_tail = matches!(last_key.as_deref(), Some("stdout_tail" | "stderr_tail"))
            || (path_is_batch_result(&path) || (has_cursor && !forward_paged))
                && matches!(last_key.as_deref(), Some("stdout" | "stderr"));
        let next = clip_json_string(text, target, keep_tail);
        if next == *text {
            break;
        }
        *text = next;
        if forward_paged && path.len() == 1 {
            match last_key.as_deref() {
                Some("stdout") => clipped_stdout = true,
                Some("stderr") => clipped_stderr = true,
                _ => {}
            }
            if let Some(map) = presented.as_object_mut() {
                rewind_paged_continuation(map, clipped_stdout, clipped_stderr);
            }
        }
    }

    let fallback = retain_continuation_fields(
        &presented,
        is_error,
        include_structured,
        max_wire_bytes,
        forward_paged,
    );
    if response_wire_len(&wrap_tool_result(
        fallback.clone(),
        is_error,
        include_structured,
    )) <= max_wire_bytes
    {
        return fallback;
    }
    // A verbose read_hint or filter in cursor.arguments must never cost the job control handle.
    if let Some(mut fields) = fallback
        .as_object()
        .filter(|map| map.contains_key("job_id"))
        .cloned()
    {
        for key in ["hint", "read_hint", "cursor"] {
            fields.shift_remove(key);
        }
        let controls = Value::Object(fields);
        if response_wire_len(&wrap_tool_result(
            controls.clone(),
            is_error,
            include_structured,
        )) <= max_wire_bytes
        {
            return controls;
        }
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
    forward_paged: bool,
) -> Value {
    let direct = wrap_tool_result(presented.clone(), is_error, include_structured);
    if response_wire_len(&direct) <= host.inline_max_bytes {
        return direct;
    }

    // The text form is the compatibility path for existing clients. Once the complete
    // envelope is over the host cap, keep one representation while fitting the payload. Keeping
    // `structuredContent` here would duplicate every byte of the presented JSON and can force
    // the fitter to discard the useful result entirely when the text copy alone is already over
    // budget. The compact text body remains valid JSON and carries the continuation handles.
    let include_structured = false;
    let fitted = fit_presented_to_wire(
        presented,
        is_error,
        include_structured,
        host.inline_max_bytes,
        forward_paged,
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
    tool_read_ok_json(payload, host, false, None, false)
}

/// Variant of [`tool_ok_json`] used by `log_read` and `job_wait` so unselected empty streams
/// can be omitted cleanly in compact terminal reads.
pub(crate) fn tool_read_ok_json(
    payload: Value,
    host: HostProfile,
    omit_unselected_cursors: bool,
    selected_stream: Option<StreamSelection>,
    forward_paged: bool,
) -> Value {
    let presented = present_mcp_payload(
        payload,
        use_compact(None),
        omit_unselected_cursors,
        selected_stream,
    );
    wrap_tool_result_for_host(
        presented,
        false,
        is_structured_content_enabled(),
        host,
        forward_paged,
    )
}

fn tool_error_text(text: String) -> Value {
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": true,
    })
}

/// Format an invalid-arguments MCP `-32602` tool error result (without `structuredContent`).
///
/// Messages can quote the caller's input (a regex error repeats the whole pattern). One that
/// would exceed `max_wire_bytes` loses its middle: parsers put the reason at the end.
pub fn tool_invalid_params(tool_name: &str, message: &str, max_wire_bytes: usize) -> Value {
    let frame = |message: &str| {
        tool_error_text(format!(
            "MCP error -32602: Invalid arguments for tool {tool_name}: {message}"
        ))
    };
    let full = frame(message);
    if mcp_result_wire_len(&full) <= max_wire_bytes {
        return full;
    }
    let room = max_wire_bytes.saturating_sub(mcp_result_wire_len(&frame("")));
    // Near the frame limit the usual prefix can consume more space than the reason.
    if room / 2 <= json_string_encoded_len(CLIP_NOTICE) {
        let available =
            max_wire_bytes.saturating_sub(mcp_result_wire_len(&tool_error_text(String::new())));
        // A long request ID can leave just 40 text bytes. Send an intact reason
        // (regex diagnostics end with one), never an arbitrary fragment of a field name.
        let fits = |text: &str| json_string_encoded_len(text) <= available + 2;
        let reason = if fits(message) {
            message
        } else {
            message
                .lines()
                .next_back()
                .filter(|s| !s.is_empty() && fits(s))
                .unwrap_or("Use a shorter JSON-RPC request ID.")
        };
        return tool_error_text(reason.to_owned());
    }
    let head = clip_json_string(message, room / 2, false);
    let tail = clip_json_string(message, (room - room / 2).saturating_sub(2), true);
    frame(&format!("{head}\n{tail}"))
}

/// Format the unknown-tool error with a short migration hint for long request IDs.
pub(crate) fn tool_not_found(tool_name: &str, max_wire_bytes: usize) -> Value {
    let bare = tool_name.trim_start_matches("agyrs_");
    let moved = |command| {
        (
            format!("MCP error -32602: Tool '{bare}' not found. It moved to CLI. Run '{command}'."),
            command,
        )
    };
    let (text, short) = match bare {
        "doctor" => moved("agyrs doctor --json"),
        "port_listeners" => moved("agyrs port-listeners <PORT> --json"),
        "file_locks" => moved("agyrs file-locks <PATH> --json"),
        "job_write" => (
            "MCP error -32602: Tool 'job_write' is retired. Send one-shot stdin with job_start or exec instead.".to_owned(),
            "job_write retired. Use exec with stdin.",
        ),
        _ => (format!("MCP error -32602: Tool {tool_name} not found"), "Tool not found."),
    };
    let result = tool_error_text(text);
    if mcp_result_wire_len(&result) > max_wire_bytes {
        return tool_error_text(short.into());
    }
    result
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
    wrap_tool_result_for_host(presented, true, false, host, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agyrs_core::limits::HostKind;

    #[test]
    fn minimum_reply_retains_actionable_hints_without_cutting_words() {
        let budget = agyrs_core::budget::MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES;
        for (name, expected) in [
            (
                "agyrs_agyrs_job_write",
                "job_write retired. Use exec with stdin.",
            ),
            ("port_listeners", "agyrs port-listeners <PORT> --json"),
            ("doctor", "agyrs doctor --json"),
            ("file_locks", "agyrs file-locks <PATH> --json"),
        ] {
            let err = tool_not_found(name, budget);
            assert!(mcp_result_wire_len(&err) <= budget);
            assert_eq!(err["content"][0]["text"], expected);
        }
        let err = tool_invalid_params(
            "exec",
            &format!("{}\nerror: unclosed group", "中".repeat(120)),
            budget,
        );
        assert!(mcp_result_wire_len(&err) <= budget);
        assert_eq!(err["content"][0]["text"], "error: unclosed group");
    }

    #[test]
    fn tool_invalid_params_matches_sdk_format_without_structured_content() {
        let err = tool_invalid_params("exec", "command must be a non-empty string.", 1024);
        assert_eq!(err["isError"], Value::Bool(true));
        assert!(err.get("structuredContent").is_none());
        let text = err["content"][0]["text"].as_str().unwrap();
        assert_eq!(
            text,
            "MCP error -32602: Invalid arguments for tool exec: command must be a non-empty string."
        );
    }

    #[test]
    fn tool_invalid_params_cuts_the_middle_of_an_oversized_message() {
        let message = format!(
            "log regex: regex parse error:\n    ({}\nerror: unclosed group",
            "中\"".repeat(900)
        );
        let err = tool_invalid_params("log_read", &message, 1024);
        assert!(mcp_result_wire_len(&err) <= 1024, "{err}");
        let text = err["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("tool log_read: log regex"), "{text}");
        assert!(text.ends_with("error: unclosed group"), "{text}");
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
            kind: HostKind::Antigravity,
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
        let result = wrap_tool_result_for_host(presented, false, false, host, false);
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
        let result = wrap_tool_result_for_host(presented, false, true, host, false);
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
    fn host_wrapper_drops_structured_content_when_text_copy_also_exceeds_budget() {
        let host = HostProfile {
            kind: HostKind::Generic,
            inline_max_bytes: 4_096,
        };
        // Real BatchOutcome payloads carry log handles per result row rather than at top level.
        let presented = present_mcp_payload(
            json!({
                "ok": false,
                "total": 2,
                "succeeded": 1,
                "failed": 1,
                "handed_off": 0,
                "not_started": 0,
                "failure_summary": [{"index": 1, "exit_code": 7, "log_id": "log-batch-fail"}],
                "results": [
                    {
                        "index": 0,
                        "ok": true,
                        "exit_code": 0,
                        "stdout": "\"\\\n中文🚀".repeat(1_500),
                        "log_id": "log-batch-dense"
                    },
                    {
                        "index": 1,
                        "ok": false,
                        "exit_code": 7,
                        "stderr": "boom",
                        "log_id": "log-batch-fail"
                    }
                ]
            }),
            false,
            false,
            None,
        );
        let result = wrap_tool_result_for_host(presented, false, true, host, false);
        assert!(response_wire_len(&result) <= host.inline_max_bytes);
        assert!(result.get("structuredContent").is_none());
        let body: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(body["total"], 2);
        assert_eq!(body["failed"], 1);
        let rows = body["results"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["log_id"], "log-batch-dense");
        assert_eq!(rows[1]["log_id"], "log-batch-fail");
    }

    #[test]
    fn batch_continuation_fallback_preserves_compact_results_and_log_ids_at_1kib() {
        let host = HostProfile {
            kind: HostKind::Generic,
            inline_max_bytes: 1_024,
        };
        let rows: Vec<Value> = (0..8)
            .map(|idx| {
                json!({
                    "index": idx,
                    "ok": idx != 5,
                    "exit_code": if idx == 5 { 7 } else { 0 },
                    "stdout": "short-line",
                    "stderr": if idx == 5 { "failed" } else { "" },
                    "command": "echo short-line",
                    "duration_ms": 12,
                    "log_id": format!("log-item-{idx}"),
                    "read_hint": format!("log_read {{\"log_id\":\"log-item-{idx}\",\"offset_bytes\":0}}")
                })
            })
            .collect();
        let presented = present_mcp_payload(
            json!({
                "ok": false,
                "total": 8,
                "succeeded": 7,
                "failed": 1,
                "handed_off": 0,
                "not_started": 0,
                "failure_summary": [{"index": 5, "exit_code": 7, "log_id": "log-item-5"}],
                "results": rows
            }),
            false,
            false,
            None,
        );
        let result = wrap_tool_result_for_host(presented, false, true, host, false);
        assert!(response_wire_len(&result) <= host.inline_max_bytes);
        let body: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(body["total"], 8);
        assert_eq!(body["failed"], 1);
        assert_eq!(body["truncated"], true);
        let kept = body["results"].as_array().expect("compact results kept");
        assert!(!kept.is_empty());
        assert!(
            kept.iter()
                .any(|row| row["index"] == 5 && row["log_id"] == "log-item-5"),
            "failing item and log_id must survive 1 KiB batch fallback: {body}"
        );
    }

    #[test]
    fn null_cursor_is_not_a_continuation_and_oversized_hints_cannot_hide_an_active_job() {
        let payload = json!({"status":"running","still_running":true,"job_id":"job-live",
            "warnings":["w".repeat(1400)],"cursor":null});
        let fallback = fit_presented_to_wire(payload.clone(), false, false, 1024, false);
        assert_eq!(fallback["job_id"], "job-live");
        assert!(
            !fallback["hint"]
                .as_str()
                .unwrap()
                .contains("supplied continuation")
        );
        let mut with_hint = payload;
        with_hint["read_hint"] = json!("h".repeat(1500));
        let controls = fit_presented_to_wire(with_hint, false, false, 1024, false);
        assert_eq!(controls["job_id"], "job-live");
        assert_eq!(controls["still_running"], true);
        assert_eq!(controls["status"], "running");
        assert_eq!(controls["truncated"], true);
    }

    #[test]
    fn forward_paged_emergency_clip_rewinds_offsets_and_never_claims_complete() {
        let host = HostProfile {
            kind: HostKind::Generic,
            inline_max_bytes: 1_024,
        };
        let presented = present_mcp_payload(
            json!({
                "ok": true,
                "log_id": "log-paged",
                "stdout": "PREFIX_KEEP_ME_".to_owned() + &"\"\\\n".repeat(400),
                "stdout_offset": 0,
                "next_offset": 1215,
                "remaining": 0,
                "complete": true,
                "cursor": {
                    "tool": "log_read",
                    "arguments": {"log_id": "log-paged", "offset_bytes": 1215}
                }
            }),
            false,
            false,
            None,
        );
        let result = wrap_tool_result_for_host(presented, false, true, host, true);
        assert!(response_wire_len(&result) <= host.inline_max_bytes);
        let body: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(
            body["complete"], false,
            "clipped page must never claim complete: {body}"
        );
        assert_eq!(
            body["next_offset"], 0,
            "clipped page must rewind next_offset: {body}"
        );
        if let Some(stdout) = body.get("stdout").and_then(Value::as_str) {
            assert!(
                stdout.starts_with("PREFIX_KEEP_ME_"),
                "forward paged clip must keep prefix, got: {stdout:?}"
            );
        }
    }

    #[test]
    fn tail_snapshot_emergency_clip_keeps_suffix_and_next_offset() {
        let host = HostProfile {
            kind: HostKind::Generic,
            inline_max_bytes: 2_048,
        };
        let presented = present_mcp_payload(
            json!({
                "status": "running",
                "still_running": true,
                "stdout": "X".repeat(3_500) + "ready\n",
                "stdout_offset": 5_500,
                "next_offset": 9_006,
                "complete": false,
                "cursor": {
                    "tool": "log_read",
                    "arguments": {"job_id": "job-1", "offset_bytes": 9_006}
                }
            }),
            true,
            false,
            None,
        );
        let result = wrap_tool_result_for_host(presented, false, false, host, false);
        assert!(response_wire_len(&result) <= host.inline_max_bytes);
        let body: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(body["next_offset"], 9_006);
        assert!(
            body["stdout"]
                .as_str()
                .is_some_and(|s| s.ends_with("ready\n")),
            "tail snapshot must keep trailing marker: {body}"
        );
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
