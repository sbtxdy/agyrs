//! Best-effort output priority for a compact batch.

use super::{INLINE_STREAM_KEYS, has_failure_signal, serialize_outcome, shrink_skeleton_to_budget};
use crate::jobs::JobRegistry;
use crate::session::batch::PreparedBatchItem;
use crate::session::foreground_result::DeferredScreenLog;
use crate::session::outcomes::BatchOutcome;
use crate::shared::present::{apply_preview_overlap, compact_wire_len};
use crate::shared::preview::json_content_len;
use agyrs_core::budget::{compute_water_fill_budgets, json_char_escaped_len};
use serde_json::{Map, Value, json};

const FAILURE_CONTEXT_BYTES: usize = 256;
const SUCCESS_PREVIEW_BYTES: usize = 128;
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
    selected_tail: bool,
    failed: bool,
    passed: bool,
    truncated: bool,
    read_hint: Option<Value>,
    omitted: Option<Value>,
}

impl Preview {
    /// Keep metadata and recovery handles in the response while allocating previews.
    fn take(item: &mut Value, command: Option<&PreparedBatchItem>, failed: bool) -> Self {
        let passed = !failed && item["exit_code"] == 0;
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
        let requested = 0;
        if total > 0 {
            obj.insert("truncated".to_owned(), json!(true));
        }
        Self {
            fields,
            total,
            requested,
            selected_tail: command.is_some_and(|cmd| cmd.request.options.selects_tail()),
            failed,
            passed,
            truncated,
            read_hint: obj.remove("read_hint"),
            omitted: obj.remove("omitted"),
        }
    }

    fn field_overhead(&self) -> usize {
        self.fields.iter().map(|field| field.key.len() + 6).sum()
    }

    fn field_cost(&self, bytes: usize) -> usize {
        self.field_overhead() + self.total.min(bytes)
    }

    /// Allow five extra bytes per field for an indivisible JSON-escaped character.
    fn cost(&self, target: usize) -> usize {
        if target == 0 {
            return 0;
        }
        self.field_cost(target + 5 * self.fields.len())
    }

    fn success_floor(&self) -> usize {
        if self.passed {
            self.field_cost(SUCCESS_PREVIEW_BYTES)
        } else {
            0
        }
    }

    fn short_success_floor(&self) -> usize {
        if self.total <= SUCCESS_PREVIEW_BYTES && !self.truncated {
            self.success_floor()
        } else {
            0
        }
    }

    fn failure_context(&self) -> usize {
        if self.failed {
            self.cost(FAILURE_CONTEXT_BYTES)
        } else {
            0
        }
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
            // Explicit tails occupy the ordinary stream fields. Keep them contiguous
            // instead of splitting them into a head and a second failure tail.
            let stream = matches!(field.key, "stdout" | "stderr");
            let keep_tail = field.key.ends_with("_tail") || (stream && self.selected_tail);
            if self.failed && stream && !keep_tail && field.size > cap && cap >= 96 {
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
            let text = clip(&field.text, cap, keep_tail);
            if !text.is_empty() {
                obj.insert(field.key.to_owned(), Value::String(text.to_owned()));
                visible += json_content_len(text);
            }
        }
        if visible < self.total {
            // The original byte offset refers to an earlier, longer preview.
            self.read_hint = None;
            self.omitted = None;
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

fn ordered_shares(demands: &[usize], budget: usize) -> Vec<usize> {
    let mut shares = compute_water_fill_budgets(demands, budget);
    let Some(ceiling) = shares.iter().copied().max().filter(|&n| n > 0) else {
        return shares;
    };
    // The shared allocator distributes indivisible bytes in size order.
    // Keep smaller demands whole, but break ties at the water level by input order.
    let mut full = shares.iter().filter(|&&n| n == ceiling).count();
    for (share, &demand) in shares.iter_mut().zip(demands) {
        if demand < ceiling {
            continue;
        }
        if full > 0 {
            *share = ceiling;
            full -= 1;
        } else {
            *share = ceiling - 1;
        }
    }
    shares
}

fn allocate_previews(previews: &[Preview], body_budget: usize) -> Vec<usize> {
    let mut remaining = body_budget;
    let mut shares = vec![0; previews.len()];
    // Water-fill each tier, counting only the additional bytes it needs.
    let mut allocate = |cost: fn(&Preview) -> usize, cap: usize| {
        let before = remaining;
        let demands: Vec<_> = previews
            .iter()
            .zip(&shares)
            .map(|(row, &share)| cost(row).saturating_sub(share))
            .collect();
        for (share, extra) in shares
            .iter_mut()
            .zip(ordered_shares(&demands, remaining.min(cap)))
        {
            *share += extra;
            remaining -= extra;
        }
        before - remaining
    };
    // Leave room for explicitly selected tails even when a single failure
    // could fill the screen. Charge their field names separately so they do
    // not consume the whole sample. Failures keep at least half the budget.
    let tail_fields: usize = previews
        .iter()
        .filter(|p| p.selected_tail && p.passed)
        .map(Preview::field_overhead)
        .sum();
    let success_cap = (body_budget / 4 + tail_fields).min(body_budget / 2);
    let failure_cap = if tail_fields > 0 {
        body_budget - success_cap
    } else {
        body_budget
    };
    allocate(Preview::failure_context, failure_cap);
    allocate(|p| p.cost(p.requested), body_budget);
    if previews.iter().any(|p| p.failed) {
        // Keep small results whole before sampling long successes.
        let used = allocate(Preview::short_success_floor, success_cap);
        allocate(Preview::success_floor, success_cap - used);
    }
    allocate(|p| if p.failed { p.cost(p.total) } else { 0 }, body_budget);
    allocate(|p| p.cost(p.total), body_budget);
    shares
}

#[test]
fn mixed_batch_assigns_spare_preview_bytes_in_command_order() {
    // A change in the number of digits in duration_ms changes the budget by one.
    // Earlier screen fits can also leave the two long previews slightly unequal.
    let success = |len| {
        Preview::take(
            &mut json!({"exit_code": 0, "stdout": "0".repeat(len)}),
            None,
            false,
        )
    };
    for (first, second) in [(4096, 4096), (4095, 4096), (4096, 4095)] {
        let failed = Preview::take(
            &mut json!({"exit_code": 3, "stderr": "ERROR_ROOT\n"}),
            None,
            true,
        );
        let rows = [success(first), success(second), failed, success(8)];
        let fixed = rows[2].failure_context() + rows[3].short_success_floor();
        for budget in 3000..=3100 {
            let grants = allocate_previews(&rows, budget);
            assert_eq!(grants[2], rows[2].failure_context());
            assert_eq!(grants[3], rows[3].short_success_floor());
            assert_eq!(
                grants[0],
                (budget - fixed).div_ceil(2),
                "{budget}: {grants:?}"
            );
            assert_eq!(grants[1], (budget - fixed) / 2);
        }
    }
}

pub(super) fn fit(
    outcome: &mut BatchOutcome,
    prepared: &[PreparedBatchItem],
    budget: usize,
    deferred_entries: &[(usize, DeferredScreenLog)],
    registry: &JobRegistry,
) {
    let mut previews = Vec::with_capacity(outcome.results.len());
    for (idx, item) in outcome.results.iter_mut().enumerate() {
        let failed = outcome
            .failure_summary
            .iter()
            .any(|row| row.index == Some(idx as u64));
        previews.push(Preview::take(item, prepared.get(idx), failed));
    }
    // Charge shortfall notices before clipping if the priority tiers cannot
    // fit. Compact a crowded envelope first and reuse the freed space for text.
    let priority: usize = previews
        .iter()
        .map(|preview| {
            preview
                .cost(preview.requested)
                .max(preview.failure_context())
        })
        .sum();
    // Leave room for selected previews even when every command succeeds or
    // the failure is short. Bound the shared allowance to one failure context.
    let tail_space = previews
        .iter()
        .filter(|p| p.selected_tail)
        .map(|p| p.cost(p.total))
        .sum::<usize>()
        .min(FAILURE_CONTEXT_BYTES);
    let target = budget.saturating_sub(priority.max(tail_space));
    super::floor::reclaim_labels(outcome, target);
    if compact_wire_len(&serialize_outcome(outcome), false) > target {
        for (item, preview) in outcome.results.iter_mut().zip(&previews) {
            if preview.requested > 0 {
                item[SHORTFALL] = json!(preview.requested);
            }
        }
        shrink_skeleton_to_budget(outcome, budget.saturating_sub(tail_space));
    }
    let body_budget = budget.saturating_sub(compact_wire_len(&serialize_outcome(outcome), false));
    let shares = allocate_previews(&previews, body_budget);
    let unreserved_successes = outcome.ok && previews.iter().all(|p| p.requested == 0);
    for (idx, ((item, preview), share)) in outcome
        .results
        .iter_mut()
        .zip(&mut previews)
        .zip(shares)
        .enumerate()
    {
        // Like the passing-item fitter, try to retain both ends and a read hint
        // even in small shares when no failure or reservation needs priority.
        if preview.requested == 0
            && (unreserved_successes || share >= super::MIN_SINGLE_REFIT_ITEM_BUDGET)
            && share < preview.cost(preview.total)
            && let Some(ctx) = deferred_entries
                .iter()
                .find(|(i, _)| *i == idx)
                .and_then(|(_, log)| log.refit_context())
            && super::refit_item_to_budget(
                &ctx,
                registry,
                item,
                compact_wire_len(item, false) + share,
            )
        {
            preview.read_hint = None;
            preview.omitted = None;
            continue;
        }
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
