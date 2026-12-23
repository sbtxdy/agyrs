//! Completed and deferred log-handle retention, offset helpers, and continuation `read_hint`
//! construction for foreground and `exec_batch` compact-screen fitting.

use super::{CompletedResultContext, GapDiagnostic};
use crate::exec::{ExitSnapshot, ProcessHandle};
use crate::jobs::{
    JobRegistry, ReadTarget, RetainedLogRecord, RetainedLogRegistration, StreamPair,
    suggested_log_page_bytes,
};
use crate::output::{ReadHintArgs, ReadHintHandle, build_read_hint};
use crate::session::outcomes::ExecOutcome;
use serde_json::{Value, json};
use std::sync::Arc;

/// Outcome of the optional in-place compact-screen fit pass for a completed foreground command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ScreenFitState {
    Unchanged,
    FittedHeadTail,
    FallbackRetained,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeadTailRefitState {
    Disabled,
    Eligible,
    FittedForScreen,
}

/// Parameters for [`DeferredScreenLog::from_completed`].
pub(super) struct DeferredScreenSpec {
    pub(super) diagnostics: StreamPair<GapDiagnostic>,
    pub(super) use_head_offsets: bool,
    pub(super) screen_fit: ScreenFitState,
    pub(super) preview_budget: usize,
    pub(super) head_next_offsets: (Option<u64>, Option<u64>),
    pub(super) clipped_starts: (Option<u64>, Option<u64>),
    pub(super) unread_streams: Vec<&'static str>,
}

/// Deferred screen-fit retainer allowing `exec_batch` to retain (or reuse) a foreground log
/// handle once the full outer envelope size is known.
#[derive(Debug, Clone)]
pub struct DeferredScreenLog {
    pub(in crate::session) diagnostics: StreamPair<GapDiagnostic>,
    handle: Arc<ProcessHandle>,
    reg: RetainedLogRegistration,
    strip_ansi: bool,
    fit_screen_budget: Option<usize>,
    reachable_log_read: bool,
    refit_state: HeadTailRefitState,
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
    ) -> Option<Self> {
        let defer_for_fit = ctx.allow_screen_retention && ctx.fg_opts.defer_screen_log;
        // A wire-only batch can still need the hidden error for its summary.
        if !defer_for_fit && spec.diagnostics.is_empty() {
            return None;
        }
        let fitted_within_screen = spec.screen_fit != ScreenFitState::FallbackRetained;
        let refit_state = match (spec.use_head_offsets, spec.screen_fit) {
            (false, _) => HeadTailRefitState::Disabled,
            (true, ScreenFitState::FittedHeadTail) => HeadTailRefitState::FittedForScreen,
            (true, ScreenFitState::Unchanged | ScreenFitState::FallbackRetained) => {
                HeadTailRefitState::Eligible
            }
        };
        Some(Self {
            diagnostics: spec.diagnostics,
            handle: Arc::clone(handle),
            reg: build_retained_log_reg(handle, ctx, snapshot),
            strip_ansi: ctx.req.options.effective_strip_ansi(),
            fit_screen_budget: ctx.compact_screen_budget(),
            reachable_log_read: ctx.fg_opts.reachable_exits.log_read,
            refit_state,
            preview_budget: spec.preview_budget,
            head_offsets: (
                deferred_head_offset(
                    spec.use_head_offsets,
                    fitted_within_screen,
                    spec.head_next_offsets.0,
                    handle.stdout().total_bytes(),
                ),
                deferred_head_offset(
                    spec.use_head_offsets,
                    fitted_within_screen,
                    spec.head_next_offsets.1,
                    handle.stderr().total_bytes(),
                ),
            ),
            clipped_starts: spec.clipped_starts,
            unread_streams: spec.unread_streams,
        })
    }

    /// Read-only view of fields needed by `batch_fit` to refit a single already-fitted item.
    pub(in crate::session) fn refit_context(&self) -> Option<BatchRefitContext<'_>> {
        (self.refit_state != HeadTailRefitState::Disabled).then_some(BatchRefitContext {
            diagnostics: &self.diagnostics,
            handle: &self.handle,
            failed: self.reg.failed,
            strip_ansi: self.strip_ansi,
            fit_screen_budget: self.fit_screen_budget,
            reachable_log_read: self.reachable_log_read,
            was_fitted_for_screen: self.refit_state == HeadTailRefitState::FittedForScreen,
            preview_budget: self.preview_budget,
        })
    }

    /// Retain the log for batch summaries and only suggest a reader the session can call.
    pub fn retain_into(&self, registry: &JobRegistry, target: &mut Value) {
        let Some(obj) = target.as_object_mut() else {
            return;
        };
        let existing_id = obj.get("log_id").and_then(Value::as_str);
        if existing_id.is_some() && (!self.reachable_log_read || obj.contains_key("read_hint")) {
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
        if !has_existing_id {
            obj.insert("log_id".to_string(), json!(log_rec.log_id));
        }
        if self.reachable_log_read {
            let hint = build_hint_for_log(
                &log_rec,
                streams,
                self.head_offsets,
                self.clipped_starts,
                self.fit_screen_budget,
                self.strip_ansi,
            );
            obj.insert("read_hint".to_string(), json!(hint));
        }
    }
}

/// Read-only context exposed by [`DeferredScreenLog::refit_context`] for batch head+tail refit.
pub(in crate::session) struct BatchRefitContext<'a> {
    pub(super) diagnostics: &'a StreamPair<GapDiagnostic>,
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

pub(super) fn captured_streams(handle: &ProcessHandle) -> Vec<&'static str> {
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

fn build_hint_for_log(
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

/// Build a continuation `read_hint` for a fitted head+tail preview, falling back to all captured
/// streams when no unread middle gap remains.
pub(in crate::session) fn build_fit_read_hint(
    handle: &ProcessHandle,
    log_rec: &Arc<RetainedLogRecord>,
    gap_unread: &[&str],
    head_offsets: (Option<u64>, Option<u64>),
    fit_screen_budget: Option<usize>,
    strip_ansi_out: bool,
) -> Option<String> {
    let fallback;
    let hint_streams: &[&str] = if !gap_unread.is_empty() {
        gap_unread
    } else {
        fallback = captured_streams(handle);
        fallback.as_slice()
    };
    (!hint_streams.is_empty()).then(|| {
        build_hint_for_log(
            log_rec,
            hint_streams,
            head_offsets,
            (None, None),
            fit_screen_budget,
            strip_ansi_out,
        )
    })
}

pub(super) fn ensure_log_record(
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

pub(super) fn retain_for_wire_shrink(
    enabled: bool,
    handle: &ProcessHandle,
    ctx: &CompletedResultContext<'_>,
    snapshot: &ExitSnapshot,
    outcome: &mut ExecOutcome,
    captured: &[&'static str],
    clipped_starts: (Option<u64>, Option<u64>),
) {
    if enabled && !captured.is_empty() {
        retain_completed_log(
            handle,
            ctx,
            snapshot,
            outcome,
            captured,
            (Some(0), Some(0)),
            clipped_starts,
        );
    }
}
