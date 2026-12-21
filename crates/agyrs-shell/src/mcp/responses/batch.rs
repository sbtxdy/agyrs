//! Last-resort batch receipt projection after the usual wire fit.

use super::{response_wire_len, wrap_tool_result};
use serde_json::{Map, Value};

fn compact_batch_result_row(row: &Value) -> Value {
    let Some(map) = row.as_object() else {
        return row.clone();
    };
    let mut out = Map::new();
    for key in [
        "index",
        "ok",
        "exit_code",
        "error_code",
        "status",
        "reason",
        "log_id",
        "job_id",
        "truncated",
    ] {
        if let Some(value) = map.get(key) {
            out.insert(key.to_owned(), value.clone());
        }
    }
    Value::Object(out)
}

pub(super) fn retain_batch_continuation_fields(
    map: &Map<String, Value>,
    is_error: bool,
    include_structured: bool,
    max_wire_bytes: usize,
) -> Value {
    let mut out = Map::new();
    for key in [
        "ok",
        "all_rejected",
        "total",
        "succeeded",
        "failed",
        "handed_off",
        "not_started",
        "result_cursor",
        "cursor",
        "remaining",
        "complete",
    ] {
        if let Some(value) = map.get(key) {
            out.insert(key.to_owned(), value.clone());
        }
    }
    out.insert("truncated".to_owned(), Value::Bool(true));

    let fits = |candidate: &Map<String, Value>| -> bool {
        response_wire_len(&wrap_tool_result(
            Value::Object(candidate.clone()),
            is_error,
            include_structured,
        )) <= max_wire_bytes
    };

    // Prioritize failing items and items carrying a `log_id`/`job_id` so the caller can always
    // diagnose failures and recover full output via `log_read` / `job_wait`.
    let mut kept_handle = out.get("result_cursor").is_some_and(Value::is_string)
        || out.get("cursor").is_some_and(Value::is_object);
    if let Some(rows) = map.get("results").and_then(Value::as_array) {
        let mut order: Vec<usize> = (0..rows.len()).collect();
        order.sort_by_key(|&idx| {
            let row = &rows[idx];
            let failed = row.get("ok").and_then(Value::as_bool) == Some(false)
                || row
                    .get("exit_code")
                    .and_then(Value::as_i64)
                    .is_some_and(|c| c != 0)
                || row.get("error_code").is_some();
            let has_handle = row.get("log_id").is_some() || row.get("job_id").is_some();
            (!failed, !has_handle, idx)
        });
        let mut kept: Vec<Value> = Vec::new();
        for idx in order {
            let compact = compact_batch_result_row(&rows[idx]);
            let mut trial = out.clone();
            let mut trial_rows = kept.clone();
            trial_rows.push(compact.clone());
            trial.insert("results".to_owned(), Value::Array(trial_rows));
            if fits(&trial) {
                kept_handle |= compact.get("log_id").is_some() || compact.get("job_id").is_some();
                kept.push(compact);
            }
        }
        if !kept.is_empty() {
            // Restore original batch index order for readability.
            kept.sort_by_key(|row| row.get("index").and_then(Value::as_u64).unwrap_or(u64::MAX));
            out.insert("results".to_owned(), Value::Array(kept));
        }
    }

    for key in [
        "failure_summary",
        "handoff_summary",
        "not_started_summary",
        "success_log_summary",
    ] {
        if let Some(value) = map.get(key) {
            let mut trial = out.clone();
            trial.insert(key.to_owned(), value.clone());
            if fits(&trial) {
                out = trial;
            }
        }
    }

    let hint = if kept_handle {
        "Batch output truncated for the MCP wire budget. Use log_read with item log_id or exec_batch with result_cursor."
    } else {
        "Batch output truncated for the MCP wire budget. Reduce batch size or raise AGYRS_MAX_INLINE_BYTES."
    };
    let mut with_hint = out.clone();
    with_hint.insert("hint".to_owned(), Value::String(hint.to_owned()));
    if fits(&with_hint) {
        out = with_hint;
    }
    Value::Object(out)
}
