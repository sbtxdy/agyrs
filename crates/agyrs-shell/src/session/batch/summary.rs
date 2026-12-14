//! Bounded batch failure summaries shared by execution and compact-screen fitting.
use crate::output::strip_ansi;
use crate::session::outcomes::BatchFailureRow;
use crate::shared::preview::{clip_json_utf8_bytes, clip_utf16};
use serde_json::Value;

pub(super) const FAILURE_NAME_JSON_BYTES: usize = 192;
pub(super) const FAILURE_DIAG_UTF16: usize = 120;
pub(super) const FAILURE_DIAG_JSON_BYTES: usize = 128;

fn sanitize_diagnostic_text(raw: &str) -> String {
    let stripped = strip_ansi(raw);
    let mut cleaned = String::with_capacity(stripped.len());
    for ch in stripped.chars() {
        let code = ch as u32;
        let is_ctrl = matches!(code, 0x00..=0x09 | 0x0B | 0x0C | 0x0E..=0x1F | 0x7F..=0x9F)
            || ch == '\u{2028}'
            || ch == '\u{2029}';
        cleaned.push(if is_ctrl { ' ' } else { ch });
    }
    cleaned.trim_end().to_string()
}

/// Build a bounded `failure_summary` row ensuring 16 rows fit comfortably inside a compact screen.
pub(crate) fn summarize_failure_row(result: &Value) -> BatchFailureRow {
    let index = result.get("index").and_then(Value::as_u64);
    let name = result
        .get("name")
        .or_else(|| result.get("id"))
        .and_then(Value::as_str)
        .map(|raw| clip_json_utf8_bytes(raw, FAILURE_NAME_JSON_BYTES).0);
    let (error_code, exit_code) = match result.get("error_code").and_then(Value::as_str) {
        Some(code) => (Some(code.to_string()), None),
        None => (None, result.get("exit_code").cloned()),
    };
    let log_id = result
        .get("log_id")
        .and_then(Value::as_str)
        .map(str::to_string);
    let mut fallback = None;
    let mut env_filter_fallback = None;
    let mut cause = None;
    for field in [
        "hint",
        "verify_summary",
        "digest",
        "stderr_tail",
        "stderr",
        "stdout_tail",
        "stdout",
    ] {
        let Some(raw) = result.get(field).and_then(Value::as_str) else {
            continue;
        };
        let cleaned = sanitize_diagnostic_text(raw);
        if cleaned.is_empty() {
            continue;
        }
        if field == "hint" && cleaned.starts_with("Child environment filtered (scrubbed_env_count=")
        {
            env_filter_fallback = Some(cleaned);
            continue;
        }
        let mut lines = cleaned.split(['\n', '\r']).map(str::trim_start);
        if let Some(line) = lines
            .clone()
            .find(|line| crate::jobs::error_abort_regex().is_match(line))
        {
            cause = Some(line.to_owned());
            break;
        }
        if fallback.is_none() {
            fallback = lines.next_back().map(str::to_owned);
        }
    }
    let diagnostic = cause.or(fallback).or(env_filter_fallback).map(|line| {
        let (clipped, _) = clip_utf16(&line, FAILURE_DIAG_UTF16);
        clip_json_utf8_bytes(&clipped, FAILURE_DIAG_JSON_BYTES).0
    });
    BatchFailureRow {
        index,
        name,
        error_code,
        exit_code,
        log_id,
        diagnostic,
    }
}

#[cfg(test)]
pub(super) fn summarize_failure(result: &Value) -> Value {
    serde_json::to_value(summarize_failure_row(result)).expect("BatchFailureRow serialization")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn scrubbed_env_hint_yields_to_stderr_diagnostic_but_falls_back_when_empty() {
        let with_stderr = summarize_failure(&json!({
            "index": 1,
            "exit_code": 7,
            "hint": "Child environment filtered (scrubbed_env_count=2).",
            "stderr": "boom\n",
        }));
        assert_eq!(with_stderr["diagnostic"], "boom");

        let empty_output = summarize_failure(&json!({
            "index": 1,
            "exit_code": 7,
            "hint": "Child environment filtered (scrubbed_env_count=2).",
        }));
        assert_eq!(
            empty_output["diagnostic"],
            "Child environment filtered (scrubbed_env_count=2)."
        );
    }
}
