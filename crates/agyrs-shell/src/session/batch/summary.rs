//! Batch result tagging, compact successes and bounded failure summaries.
use super::BatchItemIdentity;
use crate::jobs::StreamPair;
use crate::output::strip_ansi;
use crate::session::foreground_result::{GapDiagnostic, TestSummary};
use crate::session::outcomes::BatchFailureRow;
use crate::shared::preview::{clip_json_utf8_bytes, clip_utf16};
use serde_json::{Map, Value, json};

pub(super) const FAILURE_NAME_JSON_BYTES: usize = 192;
pub(super) const FAILURE_DIAG_UTF16: usize = 120;
pub(super) const FAILURE_DIAG_JSON_BYTES: usize = 128;

fn init_tagged_map(ident: BatchItemIdentity<'_>) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("index".to_string(), json!(ident.index));
    if let Some(id) = ident.id {
        out.insert("id".to_string(), json!(id));
    }
    if let Some(n) = ident.name {
        out.insert("name".to_string(), json!(n));
    }
    out
}

pub(super) fn tag_result(ident: BatchItemIdentity<'_>, result: Value) -> Value {
    let mut out = init_tagged_map(ident);
    if let Value::Object(map) = result {
        for (k, v) in map {
            if k != "index" && k != "id" && k != "name" {
                out.insert(k, v);
            }
        }
    }
    Value::Object(out)
}

pub(super) fn strip_passing_body(ident: BatchItemIdentity<'_>, result: &Value) -> Value {
    let mut out = init_tagged_map(ident);
    out.insert("exit_code".to_string(), json!(0));
    let was_truncated = result.get("truncated").and_then(Value::as_bool) == Some(true)
        || result.get("spill_truncated").and_then(Value::as_bool) == Some(true);
    if was_truncated && let Some(rh) = result.get("read_hint").filter(|v| !v.is_null()) {
        out.insert("read_hint".to_string(), rh.clone());
    }
    for key in ["audit_id", "log_id", "warnings", "spill_error"] {
        if let Some(val) = result.get(key).filter(|v| !v.is_null()) {
            out.insert(key.to_string(), val.clone());
        }
    }
    if result.get("spill_truncated").and_then(Value::as_bool) == Some(true) {
        out.insert("spill_truncated".to_string(), json!(true));
    }
    Value::Object(out)
}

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

#[cfg(test)]
pub(crate) fn summarize_failure_row(result: &Value) -> BatchFailureRow {
    summarize_failure_row_with_diagnostic(result, None)
}

/// Build a bounded `failure_summary` row ensuring 16 rows fit comfortably inside a compact screen.
pub(super) fn summarize_failure_row_with_diagnostic(
    result: &Value,
    diagnostics: Option<&StreamPair<GapDiagnostic>>,
) -> BatchFailureRow {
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
    let mut fallback_field = "";
    let mut env_filter_fallback = None;
    let mut test_summary = None;
    let mut cause = None;
    'fields: for field in [
        "hint",
        "verify_summary",
        "digest",
        "stderr",
        "stderr_tail",
        "stdout",
        "stdout_tail",
    ] {
        // Preserve stream order even when the tail contains a later error.
        let middle = match field {
            "stderr_tail" => diagnostics.and_then(|d| d.stderr.as_ref()),
            "stdout_tail" => diagnostics.and_then(|d| d.stdout.as_ref()),
            _ => None,
        };
        if let Some(line) = middle {
            if line.is_test_summary {
                test_summary.get_or_insert_with(|| sanitize_diagnostic_text(&line.text));
            } else {
                cause = Some(sanitize_diagnostic_text(&line.text));
                break;
            }
        }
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
        for line in lines.clone() {
            // A failed suite can also match the error regex. Keep looking for its cause.
            match TestSummary::classify(line) {
                Some(TestSummary::Failed) => {
                    test_summary.get_or_insert_with(|| line.to_owned());
                }
                None if crate::jobs::error_abort_regex().is_match(line) => {
                    cause = Some(line.to_owned());
                    break 'fields;
                }
                _ => {}
            }
        }
        // Prefer the earliest error, but keep the last line for unclassified output.
        if fallback.is_none() || field.strip_suffix("_tail") == Some(fallback_field) {
            fallback_field = field;
            fallback = lines.next_back().map(str::to_owned);
        }
    }
    let diagnostic = cause
        .or(test_summary)
        .or(fallback)
        .or(env_filter_fallback)
        .map(|line| {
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
    fn first_error_in_head_wins_over_a_later_error_in_tail() {
        let mut row = json!({"stderr":"error: first", "stderr_tail":"error: later"});
        assert_eq!(summarize_failure(&row)["diagnostic"], "error: first");
        row["stderr"] = json!("progress");
        assert_eq!(summarize_failure(&row)["diagnostic"], "error: later");
        row["stderr_tail"] = json!("last detail");
        assert_eq!(summarize_failure(&row)["diagnostic"], "last detail");
    }

    #[test]
    fn visible_failed_suites_outrank_cleanup_but_yield_to_later_errors() {
        for summary in [
            "test result: FAILED. 0 passed; 1 failed;",
            "=== 1 failed, 2 passed in 0.42s ===",
            "Tests: 1 failed, 2 passed, 3 total",
        ] {
            let mut row = json!({
                "stderr": format!("{summary}\r\ncleanup"),
                "stderr_tail": "test result: ok. 1 passed; 0 failed;",
            });
            assert_eq!(summarize_failure(&row)["diagnostic"], summary);
            row["stdout_tail"] = json!("ERROR: failed assertion");
            assert_eq!(
                summarize_failure(&row)["diagnostic"],
                "ERROR: failed assertion"
            );
        }
    }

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
