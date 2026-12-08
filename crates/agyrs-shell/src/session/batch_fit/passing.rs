//! Allocate the compact batch budget left by failures and handoffs to successful items.

use super::{INLINE_STREAM_KEYS, refit_item_to_budget, serialize_outcome};
use crate::jobs::JobRegistry;
use crate::session::foreground_result::DeferredScreenLog;
use crate::session::outcomes::BatchOutcome;
use crate::shared::present::compact_wire_len;
use agyrs_core::budget::compute_water_fill_budgets;
use serde_json::{Value, json};

fn is_passing_item_with_log(item: &Value) -> bool {
    item.get("exit_code").and_then(Value::as_i64) == Some(0)
        && item.get("timed_out").and_then(Value::as_bool) != Some(true)
        && item.get("kill_failed").and_then(Value::as_bool) != Some(true)
        && item.get("still_running").and_then(Value::as_bool) != Some(true)
        && item.get("log_id").and_then(Value::as_str).is_some()
}

pub(super) fn fit_passing_items(
    outcome: &mut BatchOutcome,
    deferred_entries: &[(usize, DeferredScreenLog)],
    registry: &JobRegistry,
    omit_passing_output: bool,
    budget: usize,
) {
    let mut originals = Vec::new();
    let mut demands = Vec::new();
    for (idx, item) in outcome.results.iter_mut().enumerate() {
        if !is_passing_item_with_log(item) {
            continue;
        }
        let Some(obj) = item.as_object_mut() else {
            continue;
        };
        let had_inline = INLINE_STREAM_KEYS.iter().any(|k| {
            obj.get(*k)
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
        }) || obj.contains_key("read_hint");
        if !had_inline {
            continue;
        }
        let original = (!omit_passing_output).then(|| Value::Object(obj.clone()));
        for key in INLINE_STREAM_KEYS {
            obj.remove(key);
        }
        obj.remove("previewOverlap");
        obj.remove("read_hint");
        obj.remove("truncated");
        obj.insert("output_omitted".to_string(), json!(true));
        if let Some(original) = original {
            let omitted_len = compact_wire_len(item, false);
            demands.push(compact_wire_len(&original, false).saturating_sub(omitted_len));
            originals.push((idx, original, omitted_len));
        }
    }
    if originals.is_empty() {
        return;
    }
    let remaining = budget.saturating_sub(compact_wire_len(&serialize_outcome(outcome), false));
    let shares = compute_water_fill_budgets(&demands, remaining);
    for (((idx, mut original, omitted_len), demand), share) in
        originals.into_iter().zip(demands).zip(shares)
    {
        if demand > share {
            let Some(ctx) = deferred_entries
                .iter()
                .find(|(item_idx, _)| *item_idx == idx)
                .and_then(|(_, retainer)| retainer.refit_context())
            else {
                continue;
            };
            if !refit_item_to_budget(&ctx, registry, &mut original, omitted_len + share) {
                continue;
            }
        }
        outcome.results[idx] = original;
    }
}
