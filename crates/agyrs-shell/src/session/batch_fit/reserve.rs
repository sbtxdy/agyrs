//! Best-effort output priority for a compact batch. Work only on the selected
//! preview so a reservation can never re-expand a digest, a filter or a DAG input.

use super::{INLINE_STREAM_KEYS, has_failure_signal, serialize_outcome, shrink_skeleton_to_budget};
use crate::session::batch::BatchCommandItem;
use crate::session::outcomes::BatchOutcome;
use crate::shared::present::{apply_preview_overlap, compact_wire_len};
use crate::shared::preview::json_content_len;
use agyrs_core::budget::{compute_water_fill_budgets, json_char_escaped_len};
use serde_json::{Map, Value, json};

const FAILURE_CONTEXT_BYTES: usize = 256;
const SHORTFALL: &str = "reserve_shortfall_bytes";

struct Field {
    key: &'static str,
    text: String,
    size: usize,
}

struct Preview {
    fields: Vec<Field>,
    total: usize,
    requested: usize,
    failed: bool,
    truncated: bool,
    read_hint: Option<Value>,
    omitted: Option<Value>,
}

impl Preview {
    /// Keep metadata and recovery handles in the response while allocating previews.
    fn take(item: &mut Value, requested: usize, failed: bool) -> Self {
        let prefer_stdout = !failed
            || (has_failure_signal(item, ["stdout_tail", "stdout"])
                && !has_failure_signal(item, ["stderr_tail", "stderr"]));
        let obj = item.as_object_mut().expect("batch item");
        apply_preview_overlap(obj, true);
        let mut fields = Vec::new();
        let mut total = 0;
        for key in INLINE_STREAM_KEYS {
            if let Some(Value::String(text)) = obj.remove(key)
                && !text.is_empty()
            {
                let size = json_content_len(&text);
                total += size;
                fields.push(Field { key, text, size });
            }
        }
        // Prefer the diagnostic and the stream with the failure signal at tiny budgets;
        // for failures, keep `*_tail` ahead of its head counterpart under extreme starvation.
        fields.sort_by_key(|field| {
            let stream_rank = match field.key {
                "verify_summary" | "digest" => 0,
                key if key.starts_with("stdout") == prefer_stdout => 1,
                _ => 2,
            };
            let tail_rank = usize::from(!(failed && field.key.ends_with("_tail")));
            (stream_rank, tail_rank)
        });
        let truncated = obj.get("truncated") == Some(&Value::Bool(true));
        let requested = requested.min(total);
        if total > 0 {
            obj.insert("truncated".to_owned(), json!(true));
        }
        Self {
            fields,
            total,
            requested,
            failed,
            truncated,
            read_hint: obj.remove("read_hint"),
            omitted: obj.remove("omitted"),
        }
    }

    /// Include the JSON key, separators and quotes, plus at most five spare
    /// bytes per field for an indivisible JSON-escaped character.
    fn cost(&self, target: usize) -> usize {
        if target == 0 {
            return 0;
        }
        let overhead: usize = self.fields.iter().map(|field| field.key.len() + 6).sum();
        overhead + self.total.min(target + 5 * self.fields.len())
    }

    fn restore(&mut self, obj: &mut Map<String, Value>, share: usize) {
        let mut available = share;
        let mut sizes = Vec::new();
        let mut minimum = 0;
        for field in &self.fields {
            let overhead = field.key.len() + 6;
            minimum += field.size.min(6);
            if available < overhead + minimum {
                break;
            }
            available -= overhead;
            sizes.push(field.size);
        }
        let mut visible = 0;
        let mut spare = available.saturating_sub(self.requested + 5 * sizes.len());
        for (field, mut cap) in self
            .fields
            .iter()
            .zip(compute_water_fill_budgets(&sizes, available))
        {
            // Preserve both ends of an unclassified failure even when its whole
            // stream fit the individual preview. Never consume a reservation to
            // pay for a second field name.
            if self.failed
                && matches!(field.key, "stdout" | "stderr")
                && field.size > cap
                && cap >= 96
            {
                let key = if field.key == "stdout" {
                    "stdout_tail"
                } else {
                    "stderr_tail"
                };
                let overhead = key.len() + 6;
                if spare >= overhead + 5 && !self.fields.iter().any(|f| f.key == key) {
                    let suffix = clip(&field.text, (cap - overhead) / 2, true);
                    let bytes = json_content_len(suffix);
                    obj.insert(key.to_owned(), Value::String(suffix.to_owned()));
                    cap -= overhead + bytes;
                    visible += bytes;
                    spare -= overhead + 5;
                }
            }
            let tail = field.key.ends_with("_tail");
            let text = clip(&field.text, cap, tail);
            if !text.is_empty() {
                obj.insert(field.key.to_owned(), Value::String(text.to_owned()));
                visible += json_content_len(text);
            }
        }
        if visible < self.total {
            // The original byte offset refers to an earlier, longer preview.
            self.read_hint = None;
        } else if !self.truncated {
            obj.remove("truncated");
        }
        if visible < self.requested {
            obj.insert(SHORTFALL.to_owned(), json!(self.requested - visible));
        } else {
            obj.remove(SHORTFALL);
        }
    }
}

// Keep the selected prefix or suffix byte-for-byte. A truncation flag and the
// log handle carry the omission notice outside the text.
fn clip(text: &str, mut cap: usize, tail: bool) -> &str {
    let fits = |ch: &char| {
        let Some(left) = cap.checked_sub(json_char_escaped_len(*ch)) else {
            return false;
        };
        cap = left;
        true
    };
    if tail {
        let len: usize = text
            .chars()
            .rev()
            .take_while(fits)
            .map(char::len_utf8)
            .sum();
        &text[text.len() - len..]
    } else {
        let len: usize = text.chars().take_while(fits).map(char::len_utf8).sum();
        &text[..len]
    }
}

pub(super) fn fit(outcome: &mut BatchOutcome, commands: &[BatchCommandItem], budget: usize) {
    let mut previews = Vec::with_capacity(outcome.results.len());
    for (idx, item) in outcome.results.iter_mut().enumerate() {
        let requested = commands[idx].reserve_output_bytes.unwrap_or(0);
        let failed = outcome
            .failure_summary
            .iter()
            .any(|row| row.index == Some(idx as u64));
        previews.push(Preview::take(item, requested, failed));
    }
    // Charge shortfall notices before clipping if the priority tiers cannot
    // fit. Compact a crowded envelope first and reuse the freed space for text.
    let priority: usize = previews
        .iter()
        .map(|preview| {
            let floor = if preview.failed {
                FAILURE_CONTEXT_BYTES
            } else {
                0
            };
            preview.cost(preview.requested.max(floor))
        })
        .sum();
    super::floor::reclaim_labels(outcome, budget.saturating_sub(priority));
    if compact_wire_len(&serialize_outcome(outcome), false) + priority > budget {
        for (item, preview) in outcome.results.iter_mut().zip(&previews) {
            if preview.requested > 0 {
                item[SHORTFALL] = json!(preview.requested);
            }
        }
        shrink_skeleton_to_budget(outcome, budget);
    }
    let mut remaining = budget.saturating_sub(compact_wire_len(&serialize_outcome(outcome), false));
    let mut shares = vec![0; previews.len()];
    // Use water filling within each tier. Overcommitted requests compete only
    // with one another, and small outputs never consume an unused reservation.
    let mut allocate = |target: fn(&Preview) -> usize| {
        let demands: Vec<_> = previews
            .iter()
            .zip(&shares)
            .map(|(row, &share)| row.cost(target(row)).saturating_sub(share))
            .collect();
        for (share, extra) in shares
            .iter_mut()
            .zip(compute_water_fill_budgets(&demands, remaining))
        {
            *share += extra;
            remaining -= extra;
        }
    };
    allocate(|p| if p.failed { FAILURE_CONTEXT_BYTES } else { 0 });
    allocate(|p| p.requested);
    allocate(|p| if p.failed { p.total } else { 0 });
    allocate(|p| p.total);
    for ((item, preview), share) in outcome.results.iter_mut().zip(&mut previews).zip(shares) {
        preview.restore(item.as_object_mut().expect("batch item"), share);
    }
    shrink_skeleton_to_budget(outcome, budget);
    let mut slack = budget.saturating_sub(compact_wire_len(&serialize_outcome(outcome), false));
    for key in ["read_hint", "omitted"] {
        if key == "omitted"
            && outcome
                .results
                .iter()
                .any(|item| item.get(SHORTFALL).is_some())
        {
            break;
        }
        for (item, preview) in outcome.results.iter_mut().zip(&mut previews) {
            let field = if key == "read_hint" {
                &mut preview.read_hint
            } else {
                &mut preview.omitted
            };
            if let Some(Value::String(text)) = field.take() {
                let cost = key.len() + 6 + json_content_len(&text);
                if cost <= slack {
                    item[key] = Value::String(text);
                    slack -= cost;
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "reserve_tests.rs"]
mod tests;
