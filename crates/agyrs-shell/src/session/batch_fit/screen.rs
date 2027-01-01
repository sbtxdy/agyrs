//! Fit a batch against the compact screen and the host's encoded response limit.

use super::{
    clear_inline_streams, fit_retained_batch, floor, retain_deferred_batch_logs, serialize_outcome,
};
use crate::jobs::JobRegistry;
use crate::session::batch::PreparedBatchItem;
use crate::session::foreground_result::DeferredScreenLog;
use crate::session::outcomes::BatchOutcome;
use crate::shared::error_code::is_tool_level_error_payload;
use crate::shared::present::{
    PresentOptions, ShellWireBudget, binary_search_budget, exceeds_screen_budget,
    present_to_json_string, present_value,
};
use crate::shared::preview::json_content_len;
use agyrs_core::budget::MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES;
use serde_json::Value;

/// The screen limits the compact JSON. The final MCP response serializes that
/// JSON once more inside `content[].text`, so the encoded wire limit is always
/// checked when a host limit is available. The previous half-envelope
/// heuristic skipped this check for the common 4 KiB screen / 10 KiB host
/// profile and allowed dense escaped output to cross the host cap.
#[derive(Clone, Copy)]
pub(in crate::session) struct BatchBudget {
    pub(in crate::session) screen: usize,
    pub(in crate::session) encoded: Option<usize>,
    wire: Option<ShellWireBudget>,
}

impl BatchBudget {
    pub(in crate::session) fn new(screen: usize, inline: usize) -> Self {
        // MCP callers already cap `screen <= inline`; direct API callers may pass
        // an explicit screen budget larger than the default host profile.
        let available = inline
            .max(screen)
            .saturating_sub(MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES);
        let check_wire = available > 0;
        Self {
            screen,
            encoded: check_wire.then_some(available),
            wire: None,
        }
    }

    pub(in crate::session) fn for_wire(wire: ShellWireBudget) -> Self {
        Self {
            wire: Some(wire),
            ..Self::new(wire.max_wire_bytes, wire.max_wire_bytes)
        }
    }

    pub(in crate::session) fn fits(self, payload: &Value) -> bool {
        // Noncompact rows keep default fields. A compact estimate can fit even
        // when the response wrapper would silently shorten individual streams.
        if let Some(wire) = self.wire {
            return wire.fits(payload, is_tool_level_error_payload(payload));
        }
        !exceeds_screen_budget(payload, self.screen, false)
            && self
                .encoded
                .is_none_or(|max| encoded_size(payload).1 <= max)
    }

    /// A single receipt cannot be split across pages. Even after the host drops
    /// the structured copy, defaults and the page cursor can displace output.
    pub(in crate::session) fn fit_single_page(self, mut page: Value) -> Value {
        let Some(wire) = self.wire.map(ShellWireBudget::without_structured) else {
            return page;
        };
        let is_error = is_tool_level_error_payload(&page);
        if !wire.fits(&page, is_error) {
            page = present_value(page, PresentOptions::compact_screen(false));
            if !wire.fits(&page, is_error) && page["results"][0]["log_id"].is_string() {
                clear_inline_streams(&mut page["results"][0]);
            }
        }
        page
    }
}

fn encoded_size(payload: &Value) -> (usize, usize) {
    let (_, text) = present_to_json_string(payload.clone(), PresentOptions::compact_screen(false));
    (text.len(), json_content_len(&text))
}

/// Fit a completed batch while retaining log handles, preserving
/// `failure_summary`/`success_log_summary`, and keeping failing `stderr` tails readable.
pub(in crate::session) fn fit_batch_to_compact_screen(
    outcome: &mut BatchOutcome,
    deferred_entries: &[(usize, DeferredScreenLog)],
    registry: &JobRegistry,
    omit_passing_output: bool,
    limits: BatchBudget,
    items: &[PreparedBatchItem],
) -> Value {
    let initial = serialize_outcome(outcome);
    if limits.fits(&initial) {
        return initial;
    }

    // Retain logs once. A smaller fit must start from the same previews and
    // offsets, including the original requested reservation for each item.
    retain_deferred_batch_logs(outcome, deferred_entries, registry, omit_passing_output);
    let fit = |outcome: &mut BatchOutcome, budget| {
        fit_retained_batch(
            outcome,
            deferred_entries,
            registry,
            omit_passing_output,
            budget,
            items,
        )
    };
    let Some(available) = limits.encoded else {
        return fit(outcome, limits.screen);
    };
    let mut high = limits.screen.min(available);
    let fitted = fit(&mut outcome.clone(), high);
    let (size, encoded) = encoded_size(&fitted);
    if encoded <= available || size > high {
        return fitted; // Receipts that cannot fit are paged by the caller.
    }
    // Escaping costs shrink with the preview, so the measured overhead is
    // only an initial probe for the search.
    floor::remove_duplicate_success_handles(outcome);
    let mut low = available / 2;
    let smallest = fit(&mut outcome.clone(), low);
    let estimate = available.saturating_sub(encoded - size);
    let probe = (estimate > low).then_some(estimate);
    binary_search_budget(&mut low, &mut high, smallest, probe, |budget| {
        let candidate = fit(&mut outcome.clone(), budget);
        (encoded_size(&candidate).1 <= available).then_some(candidate)
    })
}
