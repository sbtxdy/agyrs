//! Compact-screen log retention (1024..=9800 B, plugin default 9216 B), deferred screen
//! retention, and head/tail/non-head screen fitting.

use super::{
    CompletedResultContext, active_streams, effective_preview_budget, set_stream_tail,
    set_stream_text, stream_channel,
};
use crate::exec::{ExitSnapshot, ProcessHandle};
use crate::jobs::{
    JobRegistry, ReadTarget, RetainedLogRecord, RetainedLogRegistration, StreamPair,
    suggested_log_page_bytes,
};
use crate::output::{
    ReadHintArgs, ReadHintHandle, build_read_hint, preview_head_and_tail, read_window,
};
use crate::session::admission::AdmittedLaunch;
use crate::session::outcomes::{ExecOutcome, PreviewOverlap};
use crate::session::validate::ExecuteRequest;
use crate::shared::present::{
    binary_search_budget, compact_wire_len, estimate_fit_probe, exceeds_screen_budget,
};
use crate::shared::preview::{clip_json_utf8_bytes, clip_json_utf8_bytes_tail, json_content_len};
use serde_json::{Value, json};
use std::sync::Arc;

pub(in crate::session) const MIN_FIT_BUDGET: usize = 64;

/// Parameters for [`DeferredScreenLog::from_completed`].
pub(super) struct DeferredScreenSpec {
    pub(super) use_head_offsets: bool,
    pub(super) fitted_within_screen: bool,
    pub(super) was_fitted_for_screen: bool,
    pub(super) preview_budget: usize,
    pub(super) head_next_offsets: (Option<u64>, Option<u64>),
    pub(super) clipped_starts: (Option<u64>, Option<u64>),
    pub(super) unread_streams: Vec<&'static str>,
}

/// Deferred screen-fit retainer allowing `exec_batch` to retain (or reuse) a foreground log
/// handle once the full outer envelope size is known.
#[derive(Debug, Clone)]
pub struct DeferredScreenLog {
    handle: Arc<ProcessHandle>,
    reg: RetainedLogRegistration,
    strip_ansi: bool,
    fit_screen_budget: Option<usize>,
    reachable_log_read: bool,
    can_refit_head_tail: bool,
    was_fitted_for_screen: bool,
    preview_budget: usize,
    head_offsets: (Option<u64>, Option<u64>),
    clipped_starts: (Option<u64>, Option<u64>),
    unread_streams: Vec<&'static str>,
}

impl DeferredScreenLog {
    pub(super) fn from_completed(
        handle: &Arc<ProcessHandle>,
        ctx: &CompletedResultContext<'_>,
        snapshot: &ExitSnapshot,
        spec: DeferredScreenSpec,
    ) -> Self {
        Self {
            handle: Arc::clone(handle),
            reg: build_retained_log_reg(handle, ctx, snapshot),
            strip_ansi: ctx.req.options.effective_strip_ansi(),
            fit_screen_budget: ctx.compact_screen_budget(),
            reachable_log_read: ctx.fg_opts.reachable_exits.log_read,
            can_refit_head_tail: spec.use_head_offsets,
            was_fitted_for_screen: spec.was_fitted_for_screen,
            preview_budget: spec.preview_budget,
            head_offsets: (
                deferred_head_offset(
                    spec.use_head_offsets,
                    spec.fitted_within_screen,
                    spec.head_next_offsets.0,
                    handle.stdout().total_bytes(),
                ),
                deferred_head_offset(
                    spec.use_head_offsets,
                    spec.fitted_within_screen,
                    spec.head_next_offsets.1,
                    handle.stderr().total_bytes(),
                ),
            ),
            clipped_starts: spec.clipped_starts,
            unread_streams: spec.unread_streams,
        }
    }

    /// Read-only view of fields needed by `batch_fit` to refit a single already-fitted item.
    pub(in crate::session) fn refit_context(&self) -> Option<BatchRefitContext<'_>> {
        self.can_refit_head_tail.then_some(BatchRefitContext {
            handle: &self.handle,
            failed: self.reg.failed,
            strip_ansi: self.strip_ansi,
            fit_screen_budget: self.fit_screen_budget,
            reachable_log_read: self.reachable_log_read,
            was_fitted_for_screen: self.was_fitted_for_screen,
            preview_budget: self.preview_budget,
        })
    }
    /// Retain or reuse the log handle in `registry` and attach `log_id` + `read_hint` to `target`.
    pub fn retain_into(&self, registry: &JobRegistry, target: &mut Value) {
        let Some(obj) = target.as_object_mut() else {
            return;
        };
        let existing_id = obj.get("log_id").and_then(Value::as_str);
        if existing_id.is_some() && obj.get("read_hint").and_then(Value::as_str).is_some() {
            return;
        }
        let fallback_streams;
        let streams: &[&str] = if !self.unread_streams.is_empty() {
            self.unread_streams.as_slice()
        } else {
            fallback_streams = captured_streams(&self.handle);
            fallback_streams.as_slice()
        };
        if streams.is_empty() {
            return;
        }
        let has_existing_id = existing_id.is_some();
        let Some(log_rec) = ensure_log_record(registry, existing_id, || self.reg.clone()) else {
            return;
        };
        let hint = build_hint_for_log(
            &log_rec,
            streams,
            self.head_offsets,
            self.clipped_starts,
            self.fit_screen_budget,
            self.strip_ansi,
        );
        if !has_existing_id {
            obj.insert("log_id".to_string(), json!(log_rec.log_id));
        }
        obj.insert("read_hint".to_string(), json!(hint));
    }
}

/// Read-only context exposed by [`DeferredScreenLog::refit_context`] for batch head+tail refit.
pub(in crate::session) struct BatchRefitContext<'a> {
    pub(in crate::session) handle: &'a Arc<ProcessHandle>,
    pub(in crate::session) failed: bool,
    pub(in crate::session) strip_ansi: bool,
    pub(in crate::session) fit_screen_budget: Option<usize>,
    pub(in crate::session) reachable_log_read: bool,
    pub(in crate::session) was_fitted_for_screen: bool,
    pub(in crate::session) preview_budget: usize,
}
pub(super) fn build_retained_log_reg(
    handle: &ProcessHandle,
    ctx: &CompletedResultContext<'_>,
    snapshot: &ExitSnapshot,
) -> RetainedLogRegistration {
    RetainedLogRegistration {
        audit_id: Some(ctx.admitted.audit_id.clone()),
        runtime: ctx.admitted.runtime,
        cwd: ctx.admitted.cwd_display.clone(),
        merge_stderr: handle.merge_stderr(),
        stdout: handle.stdout().clone(),
        stderr: handle.stderr().clone(),
        exit_code: snapshot.exit_code,
        failed: snapshot.exit_code != 0 || snapshot.kill_failed || snapshot.timed_out,
        timed_out: snapshot.timed_out,
        killed_by: snapshot.killed_by,
    }
}

pub(in crate::session) fn captured_streams(handle: &ProcessHandle) -> Vec<&'static str> {
    let mut out = Vec::with_capacity(2);
    if handle.stdout().total_bytes() > 0 {
        out.push("stdout");
    }
    if !handle.merge_stderr() && handle.stderr().total_bytes() > 0 {
        out.push("stderr");
    }
    out
}

/// Raw byte offset marking the end of the continuous head prefix actually shown in compact mode.
/// When `preview_overlap` is present, compact formatting trims the overlapping tail range from
/// `head`, so the continuous head stops at `tail_offset.min(head_next_offset)`.
pub(super) fn effective_head_end_offset(
    head_next_offset: u64,
    tail_offset: Option<u64>,
    has_overlap: bool,
) -> u64 {
    if has_overlap {
        tail_offset.map_or(head_next_offset, |tail_off| tail_off.min(head_next_offset))
    } else {
        head_next_offset
    }
}

pub(super) fn deferred_head_offset(
    use_head_offsets: bool,
    fitted_within_screen: bool,
    offset: Option<u64>,
    total_bytes: u64,
) -> Option<u64> {
    if use_head_offsets
        && fitted_within_screen
        && let Some(off) = offset
        && off > 0
        && off < total_bytes
    {
        Some(off)
    } else {
        Some(0)
    }
}

pub(in crate::session) struct HeadTailRender {
    pub(in crate::session) overlap: PreviewOverlap,
    pub(in crate::session) head_next_offsets: (Option<u64>, Option<u64>),
    pub(in crate::session) truncated: bool,
    pub(in crate::session) exceeded_streams: Vec<&'static str>,
    pub(in crate::session) gap_unread_streams: Vec<&'static str>,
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
        }
    }

    render
}

fn outcome_measure_value(
    outcome: &ExecOutcome,
    overlap: Option<&PreviewOverlap>,
    admitted: &AdmittedLaunch,
) -> Value {
    let mut val = serde_json::to_value(outcome).expect("ExecOutcome serialization is infallible");
    if let Some(obj) = val.as_object_mut() {
        if let Some(ref wsl) = admitted.wsl_context {
            obj.insert("shell".to_string(), json!("wsl"));
            obj.insert("distro".to_string(), json!(wsl.distro));
            obj.insert("cwd".to_string(), json!(admitted.cwd_display));
        }
        if let Some(ov) = overlap.and_then(|o| o.clone().into_option()) {
            obj.insert("previewOverlap".to_string(), json!(ov));
        }
    }
    val
}

fn compact_screen_outcome_len(
    outcome: &ExecOutcome,
    overlap: &PreviewOverlap,
    ctx: &CompletedResultContext<'_>,
) -> usize {
    compact_wire_len(
        &outcome_measure_value(outcome, Some(overlap), ctx.admitted),
        false,
    )
}

pub(super) fn exceeds_compact_screen_outcome(
    outcome: &ExecOutcome,
    overlap: &PreviewOverlap,
    ctx: &CompletedResultContext<'_>,
    budget: usize,
) -> bool {
    exceeds_screen_budget(
        &outcome_measure_value(outcome, Some(overlap), ctx.admitted),
        budget,
        false,
    )
}

pub(in crate::session) fn build_hint_for_log(
    log_rec: &Arc<RetainedLogRecord>,
    selected_streams: &[&str],
    head_offsets: (Option<u64>, Option<u64>),
    clipped_starts: (Option<u64>, Option<u64>),
    fit_screen_budget: Option<usize>,
    strip_ansi_out: bool,
) -> String {
    let page_bytes = fit_screen_budget.map(|screen_budget| {
        suggested_log_page_bytes(
            &ReadTarget::Log(Arc::clone(log_rec)),
            selected_streams,
            screen_budget,
        )
    });
    build_read_hint(&ReadHintArgs::for_streams(
        ReadHintHandle::LogId(log_rec.log_id.clone()),
        (
            selected_streams.contains(&"stdout"),
            selected_streams.contains(&"stderr"),
        ),
        (
            Some(head_offsets.0.unwrap_or(0)),
            Some(head_offsets.1.unwrap_or(0)),
        ),
        clipped_starts,
        page_bytes,
        strip_ansi_out,
    ))
}

fn ensure_log_record(
    registry: &JobRegistry,
    existing_log_id: Option<&str>,
    make_reg: impl FnOnce() -> RetainedLogRegistration,
) -> Option<Arc<RetainedLogRecord>> {
    match existing_log_id {
        Some(existing) => registry.get_log(existing),
        None => Some(registry.register_log(make_reg())),
    }
}

pub(super) fn retain_completed_log(
    handle: &ProcessHandle,
    ctx: &CompletedResultContext<'_>,
    snapshot: &ExitSnapshot,
    outcome: &mut ExecOutcome,
    selected_streams: &[&str],
    head_offsets: (Option<u64>, Option<u64>),
    clipped_starts: (Option<u64>, Option<u64>),
) {
    if selected_streams.is_empty() {
        return;
    }
    let existing = outcome.log_id.as_deref();
    let Some(log_rec) = ensure_log_record(ctx.registry, existing, || {
        build_retained_log_reg(handle, ctx, snapshot)
    }) else {
        return;
    };
    if existing.is_none() {
        outcome.log_id = Some(log_rec.log_id.clone());
    }
    if ctx.fg_opts.reachable_exits.log_read {
        let hint = build_hint_for_log(
            &log_rec,
            selected_streams,
            head_offsets,
            clipped_starts,
            ctx.compact_screen_budget(),
            ctx.req.options.effective_strip_ansi(),
        );
        outcome.read_hint = Some(hint);
    } else {
        outcome.read_hint = None;
    }
}

struct FitCandidate {
    outcome: ExecOutcome,
    overlap: PreviewOverlap,
    head_next_offsets: (Option<u64>, Option<u64>),
    gap_unread_streams: Vec<&'static str>,
    wire_len: usize,
}

fn try_fit_candidate(
    handle: &ProcessHandle,
    ctx: &CompletedResultContext<'_>,
    base_outcome: &ExecOutcome,
    log_rec: &Arc<RetainedLogRecord>,
    failed: bool,
    fit_budget: usize,
) -> Option<FitCandidate> {
    let streams = active_streams(handle.merge_stderr());
    let captured = captured_streams(handle);
    let strip_ansi_out = ctx.req.options.effective_strip_ansi();
    let budget = ctx.compact_screen_budget()?;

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
    let hint_streams: &[&str] = if rendered.gap_unread_streams.is_empty() {
        &captured
    } else {
        &rendered.gap_unread_streams
    };
    candidate.log_id = Some(log_rec.log_id.clone());
    candidate.read_hint = ctx.fg_opts.reachable_exits.log_read.then(|| {
        build_hint_for_log(
            log_rec,
            hint_streams,
            rendered.head_next_offsets,
            (None, None),
            Some(budget),
            strip_ansi_out,
        )
    });

    let wire_len = compact_screen_outcome_len(&candidate, &rendered.overlap, ctx);
    if wire_len > budget {
        return None;
    }

    Some(FitCandidate {
        outcome: candidate,
        overlap: rendered.overlap,
        head_next_offsets: rendered.head_next_offsets,
        gap_unread_streams: rendered.gap_unread_streams,
        wire_len,
    })
}

/// Shrink head+tail previews in memory so the compact JSON response (including `log_id` and
/// `read_hint`) fits within the screen budget without host clipping, advancing `read_hint`
/// offsets to the exact raw byte end of the shown head prefix.
pub(super) fn fit_outcome_to_compact_screen(
    handle: &ProcessHandle,
    ctx: &CompletedResultContext<'_>,
    snapshot: &ExitSnapshot,
    outcome: &mut ExecOutcome,
    overlap: &mut PreviewOverlap,
    head_next_offsets: &mut (Option<u64>, Option<u64>),
) -> Option<Vec<&'static str>> {
    let streams = active_streams(handle.merge_stderr());
    let preview_budget = effective_preview_budget(&ctx.req.options);
    let max_stream_bytes = streams
        .iter()
        .map(|&s| usize::try_from(stream_channel(handle, s).total_bytes()).unwrap_or(usize::MAX))
        .max()
        .unwrap_or(0);
    let mut hi = max_stream_bytes.min(preview_budget).saturating_sub(1);
    if hi < MIN_FIT_BUDGET {
        return None;
    }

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
    let mut lo = MIN_FIT_BUDGET;
    let best_lo = try_fit_candidate(handle, ctx, &base_outcome, &log_rec, failed, lo)?;
    let est = ctx.compact_screen_budget().and_then(|budget| {
        estimate_fit_probe(
            lo,
            hi,
            budget,
            best_lo.wire_len,
            captured_streams(handle).len(),
        )
    });
    let best = binary_search_budget(&mut lo, &mut hi, best_lo, est, |fit_budget| {
        try_fit_candidate(handle, ctx, &base_outcome, &log_rec, failed, fit_budget)
    });

    *outcome = best.outcome;
    *overlap = best.overlap;
    *head_next_offsets = best.head_next_offsets;
    Some(best.gap_unread_streams)
}

fn compact_handoff_len(outcome: &ExecOutcome, admitted: &AdmittedLaunch) -> usize {
    compact_wire_len(&outcome_measure_value(outcome, None, admitted), false)
}

/// Safety-tighten a handoff preview if extreme JSON escaping or an explicit `tail_bytes` pushed
/// the serialized compact payload above `screen_budget`.
pub(super) fn tighten_handoff_to_compact_screen(
    handle: &Arc<ProcessHandle>,
    admitted: &AdmittedLaunch,
    req: &ExecuteRequest,
    outcome: &mut ExecOutcome,
    budget_streams: &[&'static str],
    initial_budget: usize,
    screen_budget: usize,
) {
    let wire_len = compact_handoff_len(outcome, admitted);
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
        (compact_handoff_len(&cand, admitted) <= screen_budget).then_some(cand)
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
    if compact_screen_outcome_len(outcome, &empty_ov, ctx) <= budget {
        return;
    }
    let keep_tail = ctx.req.options.tail_lines.is_some() || ctx.req.options.tail_bytes.is_some();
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
        (compact_screen_outcome_len(&cand, &empty_ov, ctx) <= budget).then_some(cand)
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
