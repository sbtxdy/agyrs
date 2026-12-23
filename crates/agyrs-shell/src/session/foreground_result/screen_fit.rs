//! Compact-screen head/tail, handoff, and non-head preview fitting.

use super::deferred_log::{
    build_fit_read_hint, build_retained_log_reg, captured_streams, effective_head_end_offset,
    ensure_log_record, retain_for_wire_shrink,
};
use super::{
    CompletedResultContext, active_streams, effective_preview_budget, set_stream_tail,
    set_stream_text, stream_channel,
};
use crate::exec::{ExitSnapshot, ProcessHandle};
use crate::jobs::{RetainedLogRecord, StreamPair};
use crate::output::{preview_head_and_tail, read_window};
use crate::session::outcomes::{ExecOutcome, PreviewOverlap};
use crate::session::validate::ExecuteRequest;
use crate::shared::present::{
    binary_search_budget, compact_wire_len, estimate_fit_probe, exceeds_screen_budget,
};
use crate::shared::preview::{clip_json_utf8_bytes, clip_json_utf8_bytes_tail, json_content_len};
use serde_json::{Value, json};
use std::sync::Arc;

const MIN_FIT_BUDGET: usize = 64;

pub(in crate::session) struct HeadTailRender {
    pub(in crate::session) overlap: PreviewOverlap,
    pub(in crate::session) head_next_offsets: (Option<u64>, Option<u64>),
    pub(in crate::session) truncated: bool,
    pub(in crate::session) exceeded_streams: Vec<&'static str>,
    pub(in crate::session) gap_unread_streams: Vec<&'static str>,
    pub(super) gaps: StreamPair<std::ops::Range<u64>>,
}

/// Render head+tail previews for `streams` into `outcome`, tracking overlap ranges, continuous
/// head end offsets, truncation flags, and unread streams for both initial assembly and screen fit.
pub(in crate::session) fn render_head_tail_streams(
    handle: &ProcessHandle,
    streams: &[&'static str],
    budget: usize,
    failed: bool,
    strip_ansi_out: bool,
    outcome: &mut ExecOutcome,
    mut spill_errors: Option<&mut StreamPair<String>>,
) -> HeadTailRender {
    let mut render = HeadTailRender {
        overlap: PreviewOverlap::default(),
        head_next_offsets: (None, None),
        truncated: false,
        exceeded_streams: Vec::with_capacity(streams.len()),
        gap_unread_streams: Vec::with_capacity(streams.len()),
        gaps: StreamPair::default(),
    };

    for &stream in streams {
        let ch = stream_channel(handle, stream);
        let total = ch.total_bytes();
        let (slot_off, slot_ov) = if stream == "stdout" {
            (&mut render.head_next_offsets.0, &mut render.overlap.stdout)
        } else {
            (&mut render.head_next_offsets.1, &mut render.overlap.stderr)
        };
        if total == 0 {
            set_stream_text(outcome, stream, String::new());
            set_stream_tail(outcome, stream, None);
            *slot_off = Some(0);
            if let Some(ref mut errs) = spill_errors
                && let Some(err) = ch.spill_error()
            {
                errs.set(stream, err);
            }
            continue;
        }

        let prev = preview_head_and_tail(ch, budget, failed, strip_ansi_out);
        set_stream_text(outcome, stream, prev.head);
        set_stream_tail(outcome, stream, prev.tail);
        let head_end = effective_head_end_offset(
            prev.head_next_offset,
            prev.tail_offset,
            prev.preview_overlap.is_some(),
        );
        *slot_off = Some(if head_end > 0 && head_end < total {
            head_end
        } else {
            0
        });
        *slot_ov = prev.preview_overlap.map(|(f, t)| [f, t]);
        render.truncated |= prev.truncated || total > budget as u64;
        if let Some(ref mut errs) = spill_errors
            && let Some(err) = prev.spill_error
        {
            errs.set(stream, err);
        }
        if prev.truncated || total > budget as u64 || prev.log_truncated {
            render.exceeded_streams.push(stream);
        }
        let has_gap = prev.log_truncated
            || match prev.tail_offset {
                Some(tail_off) => prev.head_next_offset < tail_off,
                None => prev.truncated || head_end < total,
            };
        if has_gap {
            render.gap_unread_streams.push(stream);
            if let Some(end) = prev.tail_offset
                && prev.head_next_offset < end
            {
                render.gaps.set(stream, prev.head_next_offset..end);
            }
        }
    }

    render
}

pub(super) fn outcome_measure_value(
    outcome: &ExecOutcome,
    overlap: Option<&PreviewOverlap>,
) -> Value {
    let mut val = serde_json::to_value(outcome).expect("ExecOutcome serialization is infallible");
    if let Some(obj) = val.as_object_mut()
        && let Some(ov) = overlap.and_then(|o| o.clone().into_option())
    {
        obj.insert("previewOverlap".to_string(), json!(ov));
    }
    val
}

pub(super) fn compact_screen_outcome_len(outcome: &ExecOutcome, overlap: &PreviewOverlap) -> usize {
    compact_wire_len(&outcome_measure_value(outcome, Some(overlap)), false)
}

pub(super) fn exceeds_compact_screen_outcome(
    outcome: &ExecOutcome,
    overlap: &PreviewOverlap,
    budget: usize,
) -> bool {
    exceeds_screen_budget(
        &outcome_measure_value(outcome, Some(overlap)),
        budget,
        false,
    )
}

/// Binary-search the largest head+tail preview budget in `min_bytes..=hi` whose rendered
/// candidate fits within `target_budget`, shared by `screen_fit` and `batch_fit`.
pub(in crate::session) fn search_head_tail_fit<T>(
    handle: &ProcessHandle,
    min_bytes: usize,
    preview_budget: usize,
    target_budget: usize,
    mut try_fit: impl FnMut(usize) -> Option<(T, usize)>,
) -> Option<T> {
    let streams = active_streams(handle.merge_stderr());
    let max_stream_bytes = streams
        .iter()
        .map(|&s| usize::try_from(stream_channel(handle, s).total_bytes()).unwrap_or(usize::MAX))
        .max()
        .unwrap_or(0);
    let mut hi = max_stream_bytes.min(preview_budget).saturating_sub(1);
    if hi < min_bytes {
        return None;
    }
    let mut lo = min_bytes;
    let best_lo = try_fit(lo)?;
    let est = estimate_fit_probe(
        lo,
        hi,
        target_budget,
        best_lo.1,
        captured_streams(handle).len(),
    );
    let best = binary_search_budget(&mut lo, &mut hi, best_lo, est, try_fit);
    Some(best.0)
}

struct FitCandidate {
    outcome: ExecOutcome,
    rendered: HeadTailRender,
}

fn try_fit_candidate(
    handle: &ProcessHandle,
    ctx: &CompletedResultContext<'_>,
    base_outcome: &ExecOutcome,
    log_rec: &Arc<RetainedLogRecord>,
    failed: bool,
    fit_budget: usize,
) -> Option<(FitCandidate, usize)> {
    let streams = active_streams(handle.merge_stderr());
    let strip_ansi_out = ctx.req.options.effective_strip_ansi();
    let budget = ctx
        .compact_screen_budget()
        .or_else(|| ctx.fg_opts.wire_budget.map(|wire| wire.max_wire_bytes))?;

    let mut candidate = base_outcome.clone();
    let rendered = render_head_tail_streams(
        handle,
        streams,
        fit_budget,
        failed,
        strip_ansi_out,
        &mut candidate,
        None,
    );
    candidate.truncated = rendered.truncated;
    candidate.log_id = Some(log_rec.log_id.clone());
    candidate.read_hint = if ctx.fg_opts.reachable_exits.log_read {
        build_fit_read_hint(
            handle,
            log_rec,
            &rendered.gap_unread_streams,
            rendered.head_next_offsets,
            Some(budget),
            strip_ansi_out,
        )
    } else {
        None
    };

    let wire_len = compact_screen_outcome_len(&candidate, &rendered.overlap);
    if ctx.compact_screen_budget().is_some() && wire_len > budget {
        return None;
    }
    if let Some(wire) = ctx.fg_opts.wire_budget {
        let overlap = (ctx.req.compact != Some(false) || ctx.fg_opts.defer_screen_log)
            .then_some(&rendered.overlap);
        if !wire.fits(&outcome_measure_value(&candidate, overlap), false) {
            return None;
        }
    }

    Some((
        FitCandidate {
            outcome: candidate,
            rendered,
        },
        wire_len,
    ))
}

/// Shrink head+tail previews in memory so the compact JSON response (including `log_id` and
/// `read_hint`) fits within the screen budget without host clipping, advancing `read_hint`
/// offsets to the exact raw byte end of the shown head prefix.
pub(super) fn fit_outcome_to_compact_screen(
    handle: &ProcessHandle,
    ctx: &CompletedResultContext<'_>,
    snapshot: &ExitSnapshot,
    outcome: &mut ExecOutcome,
) -> Option<HeadTailRender> {
    let budget = ctx.compact_screen_budget()?;
    let preview_budget = effective_preview_budget(&ctx.req.options);

    // Retain or reuse a single log handle so every probe measures the exact final `log_id` and
    // `read_hint` wire size without creating duplicate registry entries.
    let log_rec = ensure_log_record(ctx.registry, outcome.log_id.as_deref(), || {
        build_retained_log_reg(handle, ctx, snapshot)
    })?;
    if outcome.log_id.is_none() {
        outcome.log_id = Some(log_rec.log_id.clone());
    }

    let failed = snapshot.exit_code != 0 || snapshot.kill_failed || snapshot.timed_out;
    let base_outcome = outcome.clone();
    let best = search_head_tail_fit(
        handle,
        MIN_FIT_BUDGET,
        preview_budget,
        budget,
        |fit_budget| try_fit_candidate(handle, ctx, &base_outcome, &log_rec, failed, fit_budget),
    )?;

    *outcome = best.outcome;
    Some(best.rendered)
}

/// Shrink a head+tail preview against the final JSON-RPC wire budget when no compact screen
/// budget is active (for example structuredContent-enabled hosts or compact=false requests).
pub(super) fn fit_outcome_to_wire_budget(
    handle: &ProcessHandle,
    ctx: &CompletedResultContext<'_>,
    snapshot: &ExitSnapshot,
    outcome: &mut ExecOutcome,
) -> Option<HeadTailRender> {
    let wire = ctx.fg_opts.wire_budget?;
    let preview_budget = effective_preview_budget(&ctx.req.options);
    let log_rec = ensure_log_record(ctx.registry, outcome.log_id.as_deref(), || {
        build_retained_log_reg(handle, ctx, snapshot)
    })?;
    if outcome.log_id.is_none() {
        outcome.log_id = Some(log_rec.log_id.clone());
    }
    let failed = snapshot.exit_code != 0 || snapshot.kill_failed || snapshot.timed_out;
    let base_outcome = outcome.clone();
    let best = search_head_tail_fit(
        handle,
        MIN_FIT_BUDGET,
        preview_budget,
        wire.max_wire_bytes,
        |fit_budget| try_fit_candidate(handle, ctx, &base_outcome, &log_rec, failed, fit_budget),
    )?;
    *outcome = best.outcome;
    Some(best.rendered)
}

fn compact_handoff_len(outcome: &ExecOutcome) -> usize {
    compact_wire_len(&outcome_measure_value(outcome, None), false)
}

/// Safety-tighten a handoff preview if extreme JSON escaping or an explicit `tail_bytes` pushed
/// the serialized compact payload above `screen_budget`.
pub(super) fn tighten_handoff_to_compact_screen(
    handle: &Arc<ProcessHandle>,
    req: &ExecuteRequest,
    outcome: &mut ExecOutcome,
    budget_streams: &[&'static str],
    initial_budget: usize,
    screen_budget: usize,
) {
    let wire_len = compact_handoff_len(outcome);
    if wire_len <= screen_budget || budget_streams.is_empty() {
        return;
    }
    let from_tail = req.options.tail_bytes.is_some();
    let strip_ansi_out = req.options.effective_strip_ansi();
    let max_readable = budget_streams
        .iter()
        .map(|&s| stream_channel(handle, s).readable_bytes())
        .max()
        .unwrap_or(0) as usize;
    let mut hi = initial_budget.min(max_readable).saturating_sub(1);

    let try_budget = |raw_budget: usize| -> Option<ExecOutcome> {
        let mut cand = outcome.clone();
        let mut truncated = cand.truncated;
        for &stream in budget_streams {
            if raw_budget == 0 {
                set_stream_text(&mut cand, stream, String::new());
                truncated = true;
            } else {
                let ch = stream_channel(handle, stream);
                let win = if from_tail {
                    read_window(ch, None, raw_budget, true, strip_ansi_out)
                } else {
                    read_window(ch, Some(0), raw_budget, false, strip_ansi_out)
                };
                set_stream_text(&mut cand, stream, win.text);
                truncated |= win.truncated || ch.readable_bytes() > raw_budget as u64;
            }
        }
        cand.truncated = truncated;
        (compact_handoff_len(&cand) <= screen_budget).then_some(cand)
    };

    let Some(best_zero) = try_budget(0) else {
        for &stream in budget_streams {
            set_stream_text(outcome, stream, String::new());
        }
        outcome.truncated = true;
        return;
    };
    if hi == 0 {
        *outcome = best_zero;
        return;
    }

    let mut lo = 0usize;
    let est = ((initial_budget as u128 * screen_budget as u128)
        / (wire_len.max(screen_budget + 1) as u128)) as usize;
    let probe = est.clamp(1, hi);
    *outcome = binary_search_budget(&mut lo, &mut hi, best_zero, Some(probe), try_budget);
}

fn clip_str_field(s: &mut String, cap: usize, keep_tail: bool, truncated: &mut bool) {
    if s.is_empty() {
        return;
    }
    if cap <= 8 {
        s.clear();
        *truncated = true;
    } else {
        let (next, did) = if keep_tail {
            clip_json_utf8_bytes_tail(s, cap)
        } else {
            clip_json_utf8_bytes(s, cap)
        };
        if did {
            *s = next;
            *truncated = true;
        }
    }
}

fn clip_opt_field(s: &mut Option<String>, cap: usize, keep_tail: bool, truncated: &mut bool) {
    if let Some(val) = s.as_mut() {
        clip_str_field(val, cap, keep_tail, truncated);
        if val.is_empty() {
            *s = None;
        }
    }
}

/// Fallback screen-budget trim for non-head `exec` modes (`tail_lines`, `tail_bytes`,
/// `filter_regex`), preserving the tail end for tail modes and the head for `filter_regex`.
pub(super) fn shrink_non_head_outcome_to_budget(
    outcome: &mut ExecOutcome,
    ctx: &CompletedResultContext<'_>,
    budget: usize,
) {
    let empty_ov = PreviewOverlap::default();
    if compact_screen_outcome_len(outcome, &empty_ov) <= budget {
        return;
    }
    let keep_tail = ctx.req.options.selects_tail();
    let max_len = [&outcome.stderr, &outcome.stdout]
        .into_iter()
        .chain(outcome.stderr_tail.iter())
        .chain(outcome.stdout_tail.iter())
        .map(|s| json_content_len(s))
        .max()
        .unwrap_or(0);
    if max_len == 0 {
        return;
    }

    let try_cap = |cap: usize| -> Option<ExecOutcome> {
        let mut cand = outcome.clone();
        let mut trunc = cand.truncated;
        clip_opt_field(&mut cand.stderr_tail, cap, true, &mut trunc);
        clip_str_field(&mut cand.stderr, cap, keep_tail, &mut trunc);
        clip_opt_field(&mut cand.stdout_tail, cap, true, &mut trunc);
        clip_str_field(&mut cand.stdout, cap, keep_tail, &mut trunc);
        cand.truncated = trunc;
        (compact_screen_outcome_len(&cand, &empty_ov) <= budget).then_some(cand)
    };

    let Some(best_zero) = try_cap(0) else {
        outcome.stdout.clear();
        outcome.stderr.clear();
        outcome.stdout_tail = None;
        outcome.stderr_tail = None;
        outcome.truncated = true;
        return;
    };
    let mut lo = 0usize;
    let mut hi = max_len.saturating_sub(1);
    if hi == 0 {
        *outcome = best_zero;
        return;
    }
    let est = (budget / 2).clamp(1, hi);
    *outcome = binary_search_budget(&mut lo, &mut hi, best_zero, Some(est), try_cap);
}

/// Wire-aware variant of [`shrink_non_head_outcome_to_budget`]. It keeps tail selections anchored
/// at the raw stream end while accounting for the outer JSON-RPC frame and optional
/// `structuredContent` copy.
pub(super) fn shrink_non_head_outcome_to_wire_budget(
    outcome: &mut ExecOutcome,
    ctx: &CompletedResultContext<'_>,
    wire: crate::shared::present::ShellWireBudget,
) {
    let value = serde_json::to_value(&*outcome).expect("ExecOutcome serializes");
    if wire.fits(&value, false) {
        return;
    }
    let keep_tail = ctx.req.options.selects_tail();
    let max_len = [&outcome.stderr, &outcome.stdout]
        .into_iter()
        .chain(outcome.stderr_tail.iter())
        .chain(outcome.stdout_tail.iter())
        .map(|s| json_content_len(s))
        .max()
        .unwrap_or(0);
    if max_len == 0 {
        return;
    }
    let try_cap = |cap: usize| -> Option<ExecOutcome> {
        let mut cand = outcome.clone();
        let mut trunc = cand.truncated;
        clip_opt_field(&mut cand.stderr_tail, cap, true, &mut trunc);
        clip_str_field(&mut cand.stderr, cap, keep_tail, &mut trunc);
        clip_opt_field(&mut cand.stdout_tail, cap, true, &mut trunc);
        clip_str_field(&mut cand.stdout, cap, keep_tail, &mut trunc);
        // Any stream clip invalidates precomputed head/tail overlap offsets.
        cand.preview_overlap = None;
        cand.truncated = trunc;
        let value = serde_json::to_value(&cand).expect("ExecOutcome serializes");
        wire.fits(&value, false).then_some(cand)
    };
    let Some(best_zero) = try_cap(0) else {
        outcome.stdout.clear();
        outcome.stderr.clear();
        outcome.stdout_tail = None;
        outcome.stderr_tail = None;
        outcome.preview_overlap = None;
        outcome.truncated = true;
        return;
    };
    let mut lo = 0usize;
    let mut hi = max_len.saturating_sub(1);
    if hi == 0 {
        *outcome = best_zero;
        return;
    }
    let est = (wire.max_wire_bytes / 2).clamp(1, hi);
    *outcome = binary_search_budget(&mut lo, &mut hi, best_zero, Some(est), try_cap);
}

pub(super) fn shrink_non_head_wire_with_retention(
    handle: &ProcessHandle,
    ctx: &CompletedResultContext<'_>,
    snapshot: &ExitSnapshot,
    outcome: &mut ExecOutcome,
    wire: crate::shared::present::ShellWireBudget,
    enabled: bool,
    clipped_starts: (Option<u64>, Option<u64>),
) {
    let captured = captured_streams(handle);
    retain_for_wire_shrink(
        enabled,
        handle,
        ctx,
        snapshot,
        outcome,
        &captured,
        clipped_starts,
    );
    shrink_non_head_outcome_to_wire_budget(outcome, ctx, wire);
}

pub(super) fn refit_final_wire_budget(
    handle: &ProcessHandle,
    ctx: &CompletedResultContext<'_>,
    snapshot: &ExitSnapshot,
    outcome: &mut ExecOutcome,
    one_shot: bool,
    clipped_starts: (Option<u64>, Option<u64>),
) {
    let Some(wire) = ctx.fg_opts.wire_budget else {
        return;
    };
    if wire.fits(
        &serde_json::to_value(&*outcome).expect("ExecOutcome serializes"),
        false,
    ) {
        return;
    }
    // Dropping optional `previewOverlap` metadata alone may restore wire fit without touching
    // already-fitted stream text or overwriting an exact head `read_hint` back to offset 0.
    if outcome.preview_overlap.is_some() {
        let saved = outcome.preview_overlap.take();
        if wire.fits(
            &serde_json::to_value(&*outcome).expect("ExecOutcome serializes"),
            false,
        ) {
            return;
        }
        outcome.preview_overlap = saved;
    }
    shrink_non_head_wire_with_retention(
        handle,
        ctx,
        snapshot,
        outcome,
        wire,
        !one_shot && !ctx.shutdown_cancelled,
        clipped_starts,
    );
}
