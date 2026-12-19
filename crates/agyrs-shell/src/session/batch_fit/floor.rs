//! Last resort for a batch whose metadata alone exceeds the compact screen.
//! Prefer a useful error line and the original log/job handles to duplicate labels.

use super::{serialize_outcome, shrink_failure_summary_field, strip_log_read_hints};
use crate::session::batch_dag::INPUT_WARNING_PREFIX;
use crate::session::outcomes::BatchOutcome;
use crate::shared::present::compact_wire_len;
use crate::shared::preview::{clip_json_utf8_bytes, json_content_len};
use agyrs_core::budget::compute_water_fill_budgets;
use serde_json::{Value, json};

/// Try to fit without dropping any diagnostic or reducing it below 16 encoded bytes.
fn fit_diagnostics(batch: &mut BatchOutcome, budget: usize) -> bool {
    let size = compact_wire_len(&serialize_outcome(batch), false);
    if size <= budget {
        return true;
    }
    let lengths: Vec<_> = batch
        .failure_summary
        .iter()
        .map(|row| row.diagnostic.as_deref().map_or(0, json_content_len))
        .collect();
    let excess = size - budget;
    if lengths.iter().map(|n| n.saturating_sub(16)).sum::<usize>() < excess {
        return false;
    }
    let shares = compute_water_fill_budgets(&lengths, lengths.iter().sum::<usize>() - excess);
    for (row, share) in batch.failure_summary.iter_mut().zip(shares) {
        if let Some(text) = &mut row.diagnostic {
            *text = clip_json_utf8_bytes(text, share).0;
        }
    }
    true
}

/// Names and duplicate handles can cost more than a requested preview. Every
/// result keeps its index, status and primary handle even under heavy pressure.
pub(super) fn reclaim_labels(batch: &mut BatchOutcome, target: usize) {
    if compact_wire_len(&serialize_outcome(batch), false) <= target {
        return;
    }
    for obj in batch.results.iter_mut().filter_map(Value::as_object_mut) {
        obj.remove("name");
    }
    if compact_wire_len(&serialize_outcome(batch), false) > target {
        remove_duplicate_handles(batch);
    }
    if compact_wire_len(&serialize_outcome(batch), false) > target {
        for row in &mut batch.failure_summary {
            row.name = None;
        }
    }
}

pub(super) fn remove_duplicate_success_handles(batch: &mut BatchOutcome) {
    batch.success_log_summary.retain(|row| {
        batch
            .results
            .get(row.index)
            .and_then(|item| item["log_id"].as_str())
            != Some(row.log_id.as_str())
    });
}

pub(super) fn remove_duplicate_handles(batch: &mut BatchOutcome) {
    remove_duplicate_success_handles(batch);
    for row in &mut batch.failure_summary {
        if let Some(index) = row.index.and_then(|v| usize::try_from(v).ok())
            && let Some(item) = batch.results.get(index)
            && item["log_id"].as_str() == row.log_id.as_deref()
        {
            row.log_id = None;
        }
    }
}

/// A full set of long Windows I/O errors or paths can exceed the entire screen
/// without a single byte of output. Retain their presence and the indexed handle.
fn compact_spill_details(batch: &mut BatchOutcome) {
    for obj in batch.results.iter_mut().filter_map(Value::as_object_mut) {
        let mut alerts = Vec::new();
        if obj.remove("spill_error").is_some_and(|v| !v.is_null()) {
            alerts.push("spill error");
        }
        if obj
            .remove("long_lines_skipped")
            .is_some_and(|v| !v.is_null())
        {
            alerts.push("lines skipped");
        }
        let stdout = obj.remove("stdout_spill_path");
        let stderr = obj.remove("stderr_spill_path");
        if [stdout, stderr]
            .into_iter()
            .flatten()
            .any(|v| v.is_string())
        {
            alerts.push("spill path omitted");
        }
        obj.remove("spill_bytes");
        if !alerts.is_empty()
            && let Some(warnings) = obj
                .entry("warnings")
                .or_insert_with(|| json!([]))
                .as_array_mut()
        {
            warnings.push(json!(alerts.join(", ")));
        }
    }
}

pub(super) fn shrink_skeleton_to_budget(batch: &mut BatchOutcome, budget: usize) {
    if compact_wire_len(&serialize_outcome(batch), false) <= budget {
        return;
    }
    strip_log_read_hints(batch);
    if compact_wire_len(&serialize_outcome(batch), false) <= budget {
        return;
    }
    for obj in batch.results.iter_mut().filter_map(Value::as_object_mut) {
        obj.remove("hint");
    }
    if compact_wire_len(&serialize_outcome(batch), false) <= budget {
        return;
    }
    for obj in batch.results.iter_mut().filter_map(Value::as_object_mut) {
        obj.remove("name");
    }
    shrink_failure_summary_field(batch, budget, 12, |r| &mut r.name);
    if fit_diagnostics(batch, budget) {
        return;
    }

    // Many per-item spill paths, tags and warning bodies can exhaust the
    // envelope even when the actual preview text has already been removed.
    for obj in batch.results.iter_mut().filter_map(Value::as_object_mut) {
        for key in [
            "id",
            "duration_ms",
            "queued_ms",
            "last_output_age_ms",
            "timeout_ms",
            "command",
            "cwd",
            "shell",
            "pid",
        ] {
            obj.remove(key);
        }
        if obj.contains_key("log_id") || obj.contains_key("job_id") {
            for key in [
                "stdout_spill_path",
                "stderr_spill_path",
                "spill_bytes",
                "stdout_bytes",
                "stderr_bytes",
            ] {
                obj.remove(key);
            }
        }
    }
    if fit_diagnostics(batch, budget) {
        return;
    }
    for obj in batch.results.iter_mut().filter_map(Value::as_object_mut) {
        if let Some(Value::Array(warnings)) = obj.get_mut("warnings") {
            let already_compact = warnings.iter().all(|value| {
                value.as_str().is_some_and(|s| {
                    matches!(s, "Check inputs" | "Warnings omitted")
                        || s.contains("spill error")
                        || s.contains("lines skipped")
                        || s.contains("spill path omitted")
                })
            });
            if !already_compact {
                let input = warnings.iter().any(|value| {
                    value
                        .as_str()
                        .is_some_and(|s| s.starts_with(INPUT_WARNING_PREFIX) || s == "Check inputs")
                });
                *warnings = vec![json!(if input {
                    "Check inputs"
                } else {
                    "Warnings omitted"
                })];
            }
        }
        obj.remove("audit_id");
        if obj.get("still_running") == Some(&Value::Bool(false))
            && obj.get("exit_code").is_some_and(Value::is_number)
        {
            obj.remove("still_running");
        }
        if obj.get("timed_out") == Some(&Value::Bool(true))
            && obj.get("killed_by").and_then(Value::as_str) == Some("timeout")
        {
            obj.remove("killed_by");
        }
        obj.remove("scrubbed_env_count");
    }
    if fit_diagnostics(batch, budget) {
        return;
    }
    // Each row is still indexed and carries its own recovery handle. Reclaim
    // duplicate handles before discarding a root cause in a fully loaded batch.
    remove_duplicate_handles(batch);
    if fit_diagnostics(batch, budget) {
        return;
    }
    compact_spill_details(batch);
    if fit_diagnostics(batch, budget) {
        return;
    }
    // Never lose the only copy of a status or a readable error line to a
    // repeated status in the summary. The index still links it to the item.
    for row in &mut batch.failure_summary {
        if row.diagnostic.is_some()
            && let Some(index) = row.index.and_then(|v| usize::try_from(v).ok())
            && let Some(item) = batch.results.get(index)
        {
            if row.exit_code.as_ref() == item.get("exit_code") {
                row.exit_code = None;
            }
            if row.error_code.as_deref() == item["error_code"].as_str() {
                row.error_code = None;
            }
        }
    }
    // If even 16 bytes per failure cannot fit, retain the diagnostics
    // for the session pager. Never return an index-only failure summary.
    fit_diagnostics(batch, budget);
}
