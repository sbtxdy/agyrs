//! Foreground completion and handoff result assembly: preview rendering, line selection,
//! failure diagnostics, compact-screen log retention,
//! and silence/prompt reporting.

mod deferred_log;
mod handoff_hint;
mod navigation;
mod result_fields;
mod screen_fit;

pub use deferred_log::DeferredScreenLog;
pub(in crate::session) use deferred_log::{BatchRefitContext, build_fit_read_hint};
pub(in crate::session) use navigation::{GapDiagnostic, TestSummary, attach_batch_navigation};
pub(crate) use result_fields::{active_streams, base_result_map, stream_channel};
pub(in crate::session) use screen_fit::{
    HeadTailRender, render_head_tail_streams, search_head_tail_fit,
};

use crate::exec::{
    ExecOptions, ExitSnapshot, KillReason, ProcessHandle, diagnose_handle_failure_hint,
    is_long_standalone_sleep,
};
use crate::jobs::{JobRecord, JobRegistry, ReadTarget, StreamPair, suggested_log_page_bytes};
use crate::output::BuildOutputCompactor;
use crate::output::{
    LineSelectParams, OutputChannel, ReadHintArgs, ReadHintHandle, build_read_hint, decode_bytes,
    probe_silence_with_elapsed, read_retained_tail_text, read_window, select_log_lines, strip_ansi,
};
use crate::session::admission::{AdmittedLaunch, elapsed_ms_since};
use crate::session::foreground::ForegroundRunOpts;
use crate::session::outcomes::{ExecOutcome, PreviewOverlap};
use crate::session::validate::ExecuteRequest;
use crate::session::verify_compact::{
    SummaryKind, apply_output_digest, apply_verify_compact, shrink_summary_to_budget,
};
use crate::shared::limits::{FAILURE_TAIL_BYTES, FOREGROUND_MS, MAX_TIMEOUT_MS, OUTPUT_CAP_BYTES};
use crate::shared::settings::configured_preview_bytes;
use deferred_log::{DeferredScreenSpec, ScreenFitState, captured_streams, retain_completed_log};
use handoff_hint::{HandoffHintArgs, build_handoff_hint};
use screen_fit::{
    exceeds_compact_screen_outcome, fit_outcome_to_compact_screen, fit_outcome_to_wire_budget,
    refit_final_wire_budget, shrink_non_head_outcome_to_budget,
    shrink_non_head_wire_with_retention, tighten_handoff_to_compact_screen,
};
use serde_json::Value;
use std::sync::Arc;

/// Compact context passed to [`assemble_completed_result`].
pub(crate) struct CompletedResultContext<'a> {
    pub admitted: &'a AdmittedLaunch,
    pub req: &'a ExecuteRequest,
    pub fg_opts: &'a ForegroundRunOpts,
    pub queued_ms: u64,
    pub registry: &'a JobRegistry,
    pub shutdown_cancelled: bool,
    pub allow_screen_retention: bool,
    pub compactor: Option<&'a dyn BuildOutputCompactor>,
    pub verify_record: Option<Value>,
}

impl<'a> CompletedResultContext<'a> {
    pub(super) fn compact_screen_budget(&self) -> Option<usize> {
        self.allow_screen_retention
            .then_some(self.fg_opts.compact_screen_budget)
            .flatten()
    }

    fn omit_passing_output(&self) -> bool {
        self.allow_screen_retention && self.fg_opts.omit_passing_output
    }
}

/// Return value of [`assemble_completed_result`].
#[derive(Debug)]
pub(crate) struct CompletedAssembly {
    pub payload: Value,
    pub clean_success: bool,
    pub deferred_log: Option<DeferredScreenLog>,
}

pub(super) fn effective_preview_budget(options: &ExecOptions) -> usize {
    options
        .tail_bytes
        .or(options.max_output_bytes)
        .unwrap_or_else(configured_preview_bytes)
}

fn stream_filtered_out_any_bytes(
    ch: &OutputChannel,
    selected_text: &str,
    strip_ansi_out: bool,
) -> bool {
    if ch.total_bytes() == 0 {
        return false;
    }
    if ch.is_head_truncated() || ch.total_bytes() > OUTPUT_CAP_BYTES as u64 {
        return true;
    }
    let decoded = decode_bytes(&ch.memory_head(), ch.encoding(), true);
    let visible = if strip_ansi_out {
        strip_ansi(&decoded)
    } else {
        decoded
    };
    let normalize = |s: &str| s.replace("\r\n", "\n").trim_end_matches('\n').to_string();
    normalize(&visible) != normalize(selected_text)
}

pub(super) fn set_stream_text(outcome: &mut ExecOutcome, stream: &str, text: String) {
    if stream == "stdout" {
        outcome.stdout = text;
    } else {
        outcome.stderr = text;
    }
}

pub(super) fn set_stream_tail(outcome: &mut ExecOutcome, stream: &str, tail: Option<String>) {
    if stream == "stdout" {
        outcome.stdout_tail = tail;
    } else {
        outcome.stderr_tail = tail;
    }
}

fn completed_hint(
    handle: &ProcessHandle,
    snapshot: &ExitSnapshot,
    ctx: &CompletedResultContext<'_>,
) -> Option<String> {
    let one_shot = ctx.fg_opts.one_shot;
    let exits = ctx.fg_opts.reachable_exits;
    let mut hint = if snapshot.killed_by == Some(KillReason::Timeout) {
        let timeout_ms = ctx.admitted.requested_timeout_ms;
        let retry = if timeout_ms >= MAX_TIMEOUT_MS {
            "The maximum timeout was reached."
        } else if one_shot {
            "Increase --timeout-ms (timeout_ms in JSON) for a longer run."
        } else if !exits.job_wait && timeout_ms == FOREGROUND_MS {
            "Synchronous execution reached its limit."
        } else {
            "Increase timeout_ms for a longer run."
        };
        let suffix = if one_shot || !exits.job_start {
            ""
        } else {
            " For an unlimited background run, use job_start and omit timeout_ms."
        };
        Some(format!(
            "killed after the {timeout_ms}ms timeout (whole process tree). {retry}{suffix} Prior side effects may exist; inspect state before retrying."
        ))
    } else if matches!(
        snapshot.killed_by,
        Some(KillReason::Kill | KillReason::Shutdown)
    ) {
        Some(
            "Execution was cancelled and the process tree was stopped. Prior side effects may exist; inspect state before retrying."
                .to_string(),
        )
    } else if snapshot.exit_code != 0 {
        diagnose_handle_failure_hint(
            handle,
            snapshot.exit_code,
            &ctx.req.command,
            ctx.req
                .options
                .tail_bytes
                .unwrap_or_else(configured_preview_bytes),
            ctx.admitted.known_python_dir.as_deref(),
        )
    } else {
        None
    };

    if hint.is_none()
        && !one_shot
        && exits.job_wait
        && snapshot.exit_code == 0
        && !snapshot.timed_out
        && !snapshot.kill_failed
        && snapshot.killed_by.is_none()
        && ctx.registry.running_total() > 0
        && is_long_standalone_sleep(&ctx.req.command, ctx.admitted.runtime)
    {
        hint = Some(
            "A background job is currently running; use job_wait on its job_id instead of polling with standalone sleep."
                .to_string(),
        );
    }
    hint
}

/// Assemble the structured result for a foreground process that completed (naturally, via
/// timeout kill, or via shutdown/cancel stop).
pub(crate) fn assemble_completed_result(
    handle: &Arc<ProcessHandle>,
    snapshot: &ExitSnapshot,
    ctx: &CompletedResultContext<'_>,
) -> CompletedAssembly {
    let options = &ctx.req.options;
    let filter = ctx.fg_opts.filter.as_ref();
    let one_shot = ctx.fg_opts.one_shot;
    let strip_ansi_out = options.effective_strip_ansi();
    let merge_stderr = handle.merge_stderr();
    let streams = active_streams(merge_stderr);
    let preview_budget = effective_preview_budget(options);
    let line_selection = filter.is_some() || options.tail_lines.is_some();
    let failed = snapshot.exit_code != 0 || snapshot.kill_failed || snapshot.timed_out;

    let mut outcome = ExecOutcome::base_failure()
        .with_audit_id(&ctx.admitted.audit_id)
        .with_timing(
            snapshot.duration_ms,
            ctx.queued_ms,
            ctx.admitted.requested_timeout_ms,
        );
    outcome.exit_code = Some(snapshot.exit_code);
    outcome.scrubbed_env_count = ctx
        .admitted
        .failure_hints
        .scrubbed_count(snapshot.exit_code);
    outcome.timed_out = snapshot.timed_out;
    outcome.killed_by = snapshot.killed_by;
    outcome.kill_failed = snapshot.kill_failed;
    outcome.verify_record = ctx.verify_record.clone();
    outcome.populate_spill_stats(handle);

    let mut spill_errors = StreamPair::<String>::default();
    let mut long_lines_skipped = StreamPair::<usize>::default();
    let mut any_truncated = false;
    let mut unread_streams: Vec<&'static str> = Vec::new();
    let mut head_next_offsets: (Option<u64>, Option<u64>) = (None, None);
    let mut clipped_starts: (Option<u64>, Option<u64>) = (None, None);
    let mut overlap = PreviewOverlap::default();
    let mut gaps = StreamPair::default();
    let mut compacted_summary: Option<SummaryKind> = None;

    if !one_shot && ctx.omit_passing_output() && !failed {
        let head_budget = preview_budget.clamp(1, OUTPUT_CAP_BYTES) as u64;
        for &stream in streams {
            let ch = stream_channel(handle, stream);
            let spill_err = ch.spill_error();
            any_truncated |= ch.is_head_truncated()
                || ch.total_bytes() > head_budget
                || ch.log_truncated()
                || spill_err.is_some();
            if let Some(err) = spill_err {
                spill_errors.set(stream, err);
            }
        }
    } else if apply_verify_compact(handle, snapshot, ctx, &mut outcome) {
        compacted_summary = Some(SummaryKind::VerifySummary);
        unread_streams = captured_streams(handle);
        any_truncated |= !unread_streams.is_empty();
    } else if options.digest == Some(true) && apply_output_digest(handle, ctx, &mut outcome) {
        compacted_summary = Some(SummaryKind::Digest);
        unread_streams = captured_streams(handle);
        any_truncated |= !unread_streams.is_empty();
    } else if line_selection {
        for &stream in streams {
            let ch = stream_channel(handle, stream);
            let sel = select_log_lines(
                ch,
                &LineSelectParams {
                    filter_regex: filter.cloned(),
                    tail_lines: options.tail_lines,
                    tail_bytes: Some(preview_budget),
                    context_lines: options.context_lines.unwrap_or(0),
                    max_matches: 0,
                    offset: (options.tail_lines.is_none() && options.tail_bytes.is_none())
                        .then_some(0),
                    strip_ansi: strip_ansi_out,
                    encoding: None,
                },
            );
            let stream_trunc = sel.selection_truncated
                || sel.long_lines_skipped > 0
                || sel.spill_error.is_some()
                || ch.log_truncated();
            any_truncated |= stream_trunc;

            if failed && ch.readable_bytes() < ch.total_bytes() {
                let tail_cap = preview_budget.min(FAILURE_TAIL_BYTES);
                if let Some(tail) = read_retained_tail_text(ch, tail_cap, strip_ansi_out) {
                    set_stream_tail(&mut outcome, stream, Some(tail));
                }
            }
            if let Some(err) = sel.spill_error.or_else(|| ch.spill_error()) {
                spill_errors.set(stream, err);
            }
            if sel.long_lines_skipped > 0 {
                long_lines_skipped.set(stream, sel.long_lines_skipped);
            }
            if stream == "stdout" {
                clipped_starts.0 = sel.clipped_line_start;
            } else {
                clipped_starts.1 = sel.clipped_line_start;
            }
            let incomplete = ch.total_bytes() > 0
                && (stream_trunc
                    || sel.offset > 0
                    || sel.next_offset < ch.total_bytes()
                    || (filter.is_some()
                        && stream_filtered_out_any_bytes(ch, &sel.text, strip_ansi_out)));
            if incomplete {
                unread_streams.push(stream);
            }
            set_stream_text(&mut outcome, stream, sel.text);
        }
    } else if let Some(tb) = options.tail_bytes {
        for &stream in streams {
            let ch = stream_channel(handle, stream);
            if ch.readable_bytes() < ch.total_bytes() {
                let text = read_retained_tail_text(ch, tb, strip_ansi_out).unwrap_or_default();
                set_stream_text(&mut outcome, stream, text);
                any_truncated = true;
                unread_streams.push(stream);
                if let Some(err) = ch.spill_error() {
                    spill_errors.set(stream, err);
                }
            } else {
                let win = read_window(ch, None, tb, true, strip_ansi_out);
                set_stream_text(&mut outcome, stream, win.text);
                any_truncated |= win.truncated;
                if let Some(err) = win.spill_error {
                    spill_errors.set(stream, err);
                }
                if win.truncated
                    || ch.total_bytes() > tb as u64
                    || win.offset > 0
                    || win.log_truncated
                {
                    unread_streams.push(stream);
                }
            }
        }
    } else {
        let rendered = render_head_tail_streams(
            handle,
            streams,
            preview_budget,
            failed,
            strip_ansi_out,
            &mut outcome,
            Some(&mut spill_errors),
        );
        any_truncated |= rendered.truncated;
        unread_streams.extend(rendered.exceeded_streams);
        head_next_offsets = rendered.head_next_offsets;
        overlap = rendered.overlap;
        gaps = rendered.gaps;
    }

    outcome.truncated = any_truncated;
    outcome.spill_error = spill_errors.into_option();
    outcome.long_lines_skipped = long_lines_skipped.into_option();
    if !ctx.admitted.warnings.is_empty() {
        outcome.warnings = ctx.admitted.warnings.clone();
    }
    let incomplete_streams: Vec<&str> = streams
        .iter()
        .copied()
        .filter(|&stream| !stream_channel(handle, stream).reached_eof())
        .collect();
    if !incomplete_streams.is_empty() {
        let label = incomplete_streams.join("/");
        let hint = if handle.has_live_descendants() {
            " A background process may still hold the pipe open."
        } else {
            ""
        };
        outcome.warnings.push(format!(
            "{label} capture ended before EOF. The final output may be incomplete.{hint}"
        ));
    }
    outcome.hint = completed_hint(handle, snapshot, ctx);

    let mut deferred_log = None;
    if !one_shot && !ctx.shutdown_cancelled {
        let omit_passing = ctx.omit_passing_output() && outcome.is_clean_success();
        if omit_passing
            || (ctx.req.verify_record == Some(true)
                && ctx.fg_opts.reachable_exits.log_read
                && !outcome.is_clean_success())
        {
            unread_streams = captured_streams(handle);
            clipped_starts = (None, None);
        }

        let use_head_offsets = !line_selection
            && !omit_passing
            && compacted_summary.is_none()
            && options.tail_bytes.is_none();

        if !unread_streams.is_empty() {
            let offsets = if use_head_offsets {
                head_next_offsets
            } else {
                (Some(0), Some(0))
            };
            retain_completed_log(
                handle,
                ctx,
                snapshot,
                &mut outcome,
                &unread_streams,
                offsets,
                clipped_starts,
            );
        }

        let captured = captured_streams(handle);
        let mut screen_fit = ScreenFitState::Unchanged;
        let allow_in_place_screen_fit = ctx.req.compact != Some(false);
        if allow_in_place_screen_fit
            && !captured.is_empty()
            && let Some(budget) = ctx.compact_screen_budget()
            && exceeds_compact_screen_outcome(&outcome, &overlap, budget)
        {
            // Non-head-offset modes have no continuous raw head prefix and fall straight through to offset 0.
            if use_head_offsets
                && let Some(rendered) =
                    fit_outcome_to_compact_screen(handle, ctx, snapshot, &mut outcome)
            {
                screen_fit = ScreenFitState::FittedHeadTail;
                if !rendered.gap_unread_streams.is_empty() {
                    unread_streams = rendered.gap_unread_streams;
                }
                overlap = rendered.overlap;
                head_next_offsets = rendered.head_next_offsets;
                gaps = rendered.gaps;
            } else {
                screen_fit = ScreenFitState::FallbackRetained;
                retain_completed_log(
                    handle,
                    ctx,
                    snapshot,
                    &mut outcome,
                    &captured,
                    (Some(0), Some(0)),
                    clipped_starts,
                );
                if let Some(kind) = compacted_summary {
                    shrink_summary_to_budget(&mut outcome, kind, budget);
                } else {
                    shrink_non_head_outcome_to_budget(&mut outcome, ctx, budget);
                }
            }
        }

        if let Some(wire) = ctx.fg_opts.wire_budget
            && !wire.fits(
                &serde_json::to_value(&outcome).expect("ExecOutcome serializes"),
                false,
            )
        {
            if use_head_offsets
                && let Some(rendered) =
                    fit_outcome_to_wire_budget(handle, ctx, snapshot, &mut outcome)
            {
                gaps = rendered.gaps;
                unread_streams = rendered.gap_unread_streams;
                overlap = rendered.overlap;
                head_next_offsets = rendered.head_next_offsets;
            } else {
                screen_fit = ScreenFitState::FallbackRetained;
                shrink_non_head_wire_with_retention(
                    handle,
                    ctx,
                    snapshot,
                    &mut outcome,
                    wire,
                    true,
                    clipped_starts,
                );
            }
        }
        let diagnostics = if !gaps.is_empty() && screen_fit != ScreenFitState::FallbackRetained {
            navigation::attach(
                handle,
                ctx,
                &mut outcome,
                &overlap,
                &gaps,
                &mut head_next_offsets,
                &unread_streams,
            )
        } else {
            StreamPair::default()
        };
        if !captured.is_empty() {
            deferred_log = DeferredScreenLog::from_completed(
                handle,
                ctx,
                snapshot,
                DeferredScreenSpec {
                    diagnostics,
                    use_head_offsets,
                    screen_fit,
                    preview_budget,
                    head_next_offsets,
                    clipped_starts,
                    unread_streams,
                },
            );
        }
    }

    if ctx.req.compact != Some(false) || ctx.fg_opts.defer_screen_log {
        outcome.preview_overlap = overlap.into_option();
    }
    refit_final_wire_budget(
        handle,
        ctx,
        snapshot,
        &mut outcome,
        one_shot,
        clipped_starts,
    );
    let clean_success = outcome.is_clean_success();
    CompletedAssembly {
        payload: outcome.into_value(),
        clean_success,
        deferred_log,
    }
}

#[derive(Default)]
pub(super) struct HandoffStatus {
    pub cancelled: bool,
    pub kill_failed: bool,
    pub verify_record: Option<Value>,
}

/// Assemble the structured handoff response after a foreground command transfers its SAME
/// [`ProcessHandle`] to [`JobRegistry`] (due to foreground budget expiry, cancellation, or
/// failed timeout kill).
pub(super) fn assemble_handoff_result(
    handle: &Arc<ProcessHandle>,
    job: &Arc<JobRecord>,
    admitted: &AdmittedLaunch,
    req: &ExecuteRequest,
    fg_opts: &ForegroundRunOpts,
    status: HandoffStatus,
) -> Value {
    let compact_screen_budget = fg_opts.compact_screen_budget;
    let reachable_exits = fg_opts.reachable_exits;
    let options = &req.options;
    let strip_ansi_out = options.effective_strip_ansi();
    let merge_stderr = handle.merge_stderr();
    let streams = active_streams(merge_stderr);
    let preview_budget = effective_preview_budget(options);
    let line_selection = options.filter_regex.is_some() || options.tail_lines.is_some();
    let foreground_wait_ms = admitted
        .foreground_budget_ms
        .min(req.foreground_wait_ms.unwrap_or(FOREGROUND_MS));

    let still_running = !handle.is_settled();
    let timeout_ms = job.timeout_ms();
    // Reaching `foreground_wait_ms` hands off a live command rather than killing it on timeout;
    // reserve `timed_out: true` strictly for commands actually terminated on timeout.
    let mut outcome = ExecOutcome {
        exit_code: None,
        timed_out: false,
        kill_failed: status.kill_failed,
        verify_record: status.verify_record,
        still_running,
        job_id: Some(job.job_id.clone()),
        pid: Some(job.pid()),
        warnings: job.warnings.clone(),
        ..ExecOutcome::base_failure()
            .with_audit_id(&admitted.audit_id)
            .with_timing(
                elapsed_ms_since(admitted.call_start),
                job.queued_ms,
                timeout_ms,
            )
    };
    outcome.populate_spill_stats(handle);

    let mut any_truncated = false;
    let mut spill_errors = StreamPair::<String>::default();
    let populated_streams: Vec<&'static str> = streams
        .iter()
        .copied()
        .filter(|&s| stream_channel(handle, s).readable_bytes() > 0)
        .collect();
    let budget_streams: &[&'static str] = if populated_streams.is_empty() {
        streams
    } else {
        &populated_streams
    };
    let mut applied_handoff_budget = preview_budget;
    if line_selection {
        for &stream in streams {
            let ch = stream_channel(handle, stream);
            any_truncated |= ch.is_head_truncated() || ch.log_truncated();
            if let Some(e) = ch.spill_error() {
                spill_errors.set(stream, e);
            }
        }
    } else {
        let handoff_budget = if options.tail_bytes.is_none()
            && let Some(screen_budget) = compact_screen_budget
        {
            suggested_log_page_bytes(
                &ReadTarget::Job(Arc::clone(job)),
                budget_streams,
                screen_budget,
            )
            .min(preview_budget)
        } else {
            options.tail_bytes.unwrap_or(preview_budget)
        };
        applied_handoff_budget = handoff_budget;
        for &stream in streams {
            let ch = stream_channel(handle, stream);
            let win = match options.tail_bytes {
                Some(tb) => read_window(ch, None, tb, true, strip_ansi_out),
                None => read_window(ch, Some(0), handoff_budget, false, strip_ansi_out),
            };
            set_stream_text(&mut outcome, stream, win.text);
            any_truncated |= win.truncated;
            if let Some(e) = win.spill_error {
                spill_errors.set(stream, e);
            }
        }
    }
    outcome.truncated = any_truncated;
    outcome.spill_error = spill_errors.into_option();

    let mut silence_diag = None;
    if still_running {
        let (age_ms, diag) = probe_silence_with_elapsed(
            handle.stdout(),
            Some(handle.stderr()),
            merge_stderr,
            Some(handle.elapsed_ms()),
        );
        outcome.last_output_age_ms = age_ms;
        if let Some(diag) = diag {
            if diag.is_interactive_prompt() {
                outcome.interactive_prompt = Some(diag.kind.to_string());
            }
            silence_diag = Some(diag);
        }
        if reachable_exits.log_read {
            let page_bytes = compact_screen_budget.map(|screen_budget| {
                suggested_log_page_bytes(&ReadTarget::Job(Arc::clone(job)), streams, screen_budget)
            });
            outcome.read_hint = Some(build_read_hint(&ReadHintArgs {
                handle: ReadHintHandle::JobId(job.job_id.clone()),
                include_stdout: false,
                include_stderr: false,
                stdout_offset: None,
                stderr_offset: None,
                stdout_clipped_line_start: None,
                stderr_clipped_line_start: None,
                page_bytes,
                strip_ansi: strip_ansi_out,
                filter_regex: None,
                case_sensitive: None,
                context_lines: None,
                max_matches: None,
                encoding: None,
            }));
        }
    }

    outcome.hint = Some(build_handoff_hint(HandoffHintArgs {
        handle,
        job_id: &job.job_id,
        requested_timeout_ms: admitted.requested_timeout_ms,
        timeout_ms,
        foreground_wait_ms,
        still_running,
        cancelled: status.cancelled,
        kill_failed: status.kill_failed,
        reachable_exits,
        silence_diag,
        verify_compact: req.options.verify_compact == Some(crate::exec::VerifyCompact::Always),
    }));
    if !line_selection
        && req.compact != Some(false)
        && let Some(screen_budget) = compact_screen_budget
    {
        tighten_handoff_to_compact_screen(
            handle,
            req,
            &mut outcome,
            budget_streams,
            applied_handoff_budget,
            screen_budget,
        );
    }

    outcome.into_value()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::detect_bash;
    use crate::exec::{LaunchRequest, Runtime, launch};
    use crate::jobs::{AuditTarget, JobMode, JobRegistration, RegistryLimits};
    use deferred_log::{deferred_head_offset, effective_head_end_offset};
    use jiff::Timestamp;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};
    use tokio_util::sync::CancellationToken;

    fn dummy_admitted(cwd: &Path) -> AdmittedLaunch {
        AdmittedLaunch {
            runtime: Runtime::Bash,
            native_target: None,
            executable: PathBuf::from("bash.exe"),
            cwd: cwd.to_path_buf(),
            cwd_display: cwd.to_string_lossy().into_owned(),
            cwd_verified: false,
            env: Vec::new(),
            failure_hints: Default::default(),
            known_python_dir: None,
            warnings: Vec::new(),
            audit_id: "aud-test".to_string(),
            requested_timeout_ms: 5_000,
            explicit_timeout: true,
            foreground_budget_ms: 5_000,
            call_start: Instant::now(),
            batch_deadline: None,
        }
    }

    #[tokio::test]
    async fn background_pipe_preserves_late_output_and_warns_once_on_idle_cutoff() {
        use crate::session::{ExecutionService, ExecutionServiceConfig};

        if detect_bash(false, Duration::from_secs(3), CancellationToken::new())
            .await
            .is_err()
        {
            let _ = crate::shared::require_env_test("background pipe: Git Bash unavailable");
            return;
        }
        let service = ExecutionService::with_config(ExecutionServiceConfig {
            jobs: Arc::new(JobRegistry::with_limits(RegistryLimits {
                audit_target: AuditTarget::Disabled,
                ..Default::default()
            })),
            audit_target: AuditTarget::Disabled,
            ..Default::default()
        });
        let run = |command: &str| {
            service.execute(
                ExecuteRequest {
                    command: command.to_owned(),
                    ..Default::default()
                },
                CancellationToken::new(),
                None,
                None,
            )
        };

        // A live descendant can still write within the normal 250 ms drain window.
        // Stay in Bash builtins to avoid MSYS2 fork overhead. In this subshell $$
        // names the parent, so confirm a failed kill probe against MSYS2 /proc.
        let late = run(r#"printf early
{
    deadline=$((SECONDS + 2))
    while kill -0 "$$" 2>/dev/null; do
        if (( SECONDS >= deadline )); then
            printf 'parent bash %s still alive' "$$" >&2
            exit 1
        fi
    done
    if [[ ! -d /proc/$BASHPID || -d /proc/$$ ]]; then
        printf 'could not confirm parent bash %s exited' "$$" >&2
        exit 1
    fi
    printf late
    printf detail >&2
} &"#)
        .await
        .unwrap();
        assert_eq!(late["exit_code"], 0, "{late}");
        assert_eq!(late["stdout"], "earlylate", "{late}");
        assert_eq!(late["stderr"], "detail", "{late}");
        assert_ne!(late["truncated"], true, "{late}");

        let held = run("printf ready; sleep 5 &").await.unwrap();
        service.close().await;
        assert_eq!(held["exit_code"], 0, "{held}");
        assert_eq!(held["stdout"], "ready", "{held}");
        assert_eq!(held["truncated"], true, "{held}");
        let mut warnings = held["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .filter(|s| s.contains("before EOF"));
        let warning = warnings.next().expect("incomplete capture warning");
        assert!(warning.contains("stdout/stderr"), "{held}");
        assert!(warning.contains("may be incomplete"), "{held}");
        assert!(warnings.next().is_none(), "{held}");
    }

    #[tokio::test]
    async fn completed_hints_cover_crash_side_effects_and_standalone_sleep_with_bg_job() {
        let Ok(bash) = detect_bash(false, Duration::from_secs(3), CancellationToken::new()).await
        else {
            let _ = crate::shared::require_env_test(
                "completed_hints_cover_crash_side_effects_and_standalone_sleep_with_bg_job: Git Bash unavailable",
            );
            return;
        };
        let cwd = std::env::temp_dir();
        let make_handle = |cmd: &str| {
            let exe = bash.path.clone();
            let dir = cwd.clone();
            let command = cmd.to_string();
            async move {
                launch(LaunchRequest {
                    runtime: Runtime::Bash,
                    executable: exe,
                    command,
                    cwd: dir,
                    extra_env: Vec::new(),
                    env: Vec::new(),
                    stdin: None,
                    login: false,
                    options: ExecOptions::default(),
                    spill_dir: None,
                    stdout_tap: None,
                    stderr_tap: None,
                    reachable_exits: crate::shared::tools::ReachableExits::all_mcp(),
                })
                .await
                .unwrap()
            }
        };

        let quick = make_handle("exit 0").await;
        let _ = quick.wait_settled().await;
        let admitted = dummy_admitted(&cwd);
        let fg_opts = ForegroundRunOpts::default();
        let registry = JobRegistry::with_limits(RegistryLimits {
            audit_target: AuditTarget::Disabled,
            ..RegistryLimits::default()
        });

        let sleep_req = ExecuteRequest {
            command: "sleep 30".to_string(),
            ..ExecuteRequest::default()
        };
        let clean_snap = ExitSnapshot {
            exit_code: 0,
            timed_out: false,
            killed_by: None,
            kill_failed: false,
            duration_ms: 10,
            ended_at: Timestamp::now(),
        };

        // 1. Without a running background job, standalone sleep emits no hint.
        let no_bg = assemble_completed_result(
            &quick,
            &clean_snap,
            &CompletedResultContext {
                admitted: &admitted,
                req: &sleep_req,
                fg_opts: &fg_opts,
                queued_ms: 0,
                registry: &registry,
                shutdown_cancelled: false,
                allow_screen_retention: true,
                compactor: None,
                verify_record: None,
            },
        );
        assert!(no_bg.payload.get("hint").is_none_or(Value::is_null));

        // 2. With a running background job, standalone sleep >= 20s emits a gentle job_wait hint.
        let bg_handle = make_handle("sleep 30").await;
        let _bg_job = registry
            .register_job(JobRegistration {
                mode: JobMode::Background,
                audit_id: None,
                runtime: Runtime::Bash,
                command: "sleep 30".to_string(),
                cwd: cwd.to_string_lossy().into_owned(),
                handle: Arc::clone(&bg_handle),
                requested_timeout_ms: 0,
                queued_ms: 0,
                warnings: Vec::new(),
                spawn_error: None,
            })
            .unwrap();
        let with_bg = assemble_completed_result(
            &quick,
            &clean_snap,
            &CompletedResultContext {
                admitted: &admitted,
                req: &sleep_req,
                fg_opts: &fg_opts,
                queued_ms: 0,
                registry: &registry,
                shutdown_cancelled: false,
                allow_screen_retention: true,
                compactor: None,
                verify_record: None,
            },
        );
        assert!(
            with_bg.payload["hint"]
                .as_str()
                .unwrap()
                .contains("use job_wait on its job_id instead of polling with standalone sleep")
        );
        registry.kill_all_jobs().await;

        // 3. Negative Windows NTSTATUS crash code (0xC0000005) surfaces abnormal termination + side-effect warning even outside verify mode.
        let crash_snap = ExitSnapshot {
            exit_code: -1_073_741_819,
            timed_out: false,
            killed_by: None,
            kill_failed: false,
            duration_ms: 10,
            ended_at: Timestamp::now(),
        };
        let crash_res = assemble_completed_result(
            &quick,
            &crash_snap,
            &CompletedResultContext {
                admitted: &admitted,
                req: &ExecuteRequest {
                    command: "bad.exe".to_string(),
                    ..ExecuteRequest::default()
                },
                fg_opts: &fg_opts,
                queued_ms: 0,
                registry: &registry,
                shutdown_cancelled: false,
                allow_screen_retention: true,
                compactor: None,
                verify_record: None,
            },
        );
        let crash_hint = crash_res.payload["hint"].as_str().unwrap();
        assert!(crash_hint.contains("0xC0000005"));
        assert!(crash_hint.contains("Prior side effects may exist"));

        // 4. Post-spawn timeout & cancellation include the side-effect warning.
        let timeout_snap = ExitSnapshot {
            exit_code: -1,
            timed_out: true,
            killed_by: Some(KillReason::Timeout),
            kill_failed: false,
            duration_ms: 5_000,
            ended_at: Timestamp::now(),
        };
        let timeout_res = assemble_completed_result(
            &quick,
            &timeout_snap,
            &CompletedResultContext {
                admitted: &admitted,
                req: &sleep_req,
                fg_opts: &fg_opts,
                queued_ms: 0,
                registry: &registry,
                shutdown_cancelled: false,
                allow_screen_retention: true,
                compactor: None,
                verify_record: None,
            },
        );
        assert!(
            timeout_res.payload["hint"]
                .as_str()
                .unwrap()
                .contains("Prior side effects may exist")
        );

        // 5. Handoff omits hidden job_wait / log_read / job_kill references and read_hint.
        let bg_handle2 = make_handle("sleep 30").await;
        let bg_job2 = registry
            .register_job(JobRegistration {
                mode: JobMode::Background,
                audit_id: None,
                runtime: Runtime::Bash,
                command: "sleep 30".to_string(),
                cwd: cwd.to_string_lossy().into_owned(),
                handle: Arc::clone(&bg_handle2),
                requested_timeout_ms: 5_000,
                queued_ms: 0,
                warnings: Vec::new(),
                spawn_error: None,
            })
            .unwrap();
        let cli_only_fg_opts = ForegroundRunOpts {
            compact_screen_budget: Some(4096),
            reachable_exits: crate::shared::tools::ReachableExits::cli_only(),
            ..ForegroundRunOpts::default()
        };
        let exec_only_handoff = assemble_handoff_result(
            &bg_handle2,
            &bg_job2,
            &admitted,
            &sleep_req,
            &cli_only_fg_opts,
            HandoffStatus::default(),
        );
        assert!(
            exec_only_handoff
                .get("read_hint")
                .is_none_or(Value::is_null)
        );
        let handoff_hint = exec_only_handoff["hint"].as_str().unwrap();
        assert!(!handoff_hint.contains("job_wait"), "got: {handoff_hint}");
        assert!(!handoff_hint.contains("log_read"), "got: {handoff_hint}");
        assert!(!handoff_hint.contains("job_kill"), "got: {handoff_hint}");
        assert!(
            handoff_hint.contains(&bg_job2.job_id),
            "got: {handoff_hint}"
        );
        registry.kill_all_jobs().await;
    }

    #[test]
    fn screen_fit_offset_helpers_guard_overlap_and_eof() {
        assert_eq!(effective_head_end_offset(1800, Some(3600), false), 1800);
        assert_eq!(effective_head_end_offset(4096, Some(2952), true), 2952);
        assert_eq!(effective_head_end_offset(1000, None, true), 1000);

        // Truncated fitted stream keeps its continuous head offset.
        assert_eq!(
            deferred_head_offset(true, true, Some(1800), 5467),
            Some(1800)
        );
        // Untruncated stream (`offset == total_bytes`) must never emit EOF as offset.
        assert_eq!(deferred_head_offset(true, true, Some(120), 120), Some(0));
        // Unfitted single-screen overflow or non-head modes must fall back to offset 0.
        assert_eq!(deferred_head_offset(true, false, Some(1800), 5467), Some(0));
        assert_eq!(deferred_head_offset(false, true, Some(1800), 5467), Some(0));
        assert_eq!(deferred_head_offset(true, true, Some(0), 5467), Some(0));
    }

    #[tokio::test]
    async fn non_head_wire_trim_retains_log_id_for_dense_json_output() {
        let Ok(bash) = detect_bash(false, Duration::from_secs(3), CancellationToken::new()).await
        else {
            let _ = crate::shared::require_env_test(
                "non_head_wire_trim_retains_log_id_for_dense_json_output: Git Bash unavailable",
            );
            return;
        };
        let cwd = std::env::temp_dir();
        let registry = JobRegistry::with_limits(RegistryLimits {
            audit_target: AuditTarget::Disabled,
            ..RegistryLimits::default()
        });
        let handle = launch(LaunchRequest {
            runtime: Runtime::Bash,
            executable: bash.path,
            command: "sleep 30".to_string(),
            cwd: cwd.clone(),
            extra_env: Vec::new(),
            env: Vec::new(),
            stdin: None,
            login: false,
            options: ExecOptions::default(),
            spill_dir: None,
            stdout_tap: None,
            stderr_tap: None,
            reachable_exits: crate::shared::tools::ReachableExits::all_mcp(),
        })
        .await
        .unwrap();
        // The raw output fits the explicit tail preview, while JSON escaping plus the duplicated
        // structuredContent copy exceeds the host wire budget. This forces the final non-head
        // shrink path that must retain a lossless log handle first.
        handle.stdout().push(&"\\\"".repeat(1_200).into_bytes());
        let _job = registry
            .register_job(JobRegistration {
                mode: JobMode::Background,
                audit_id: None,
                runtime: Runtime::Bash,
                command: "sleep 30".to_string(),
                cwd: cwd.to_string_lossy().into_owned(),
                handle: Arc::clone(&handle),
                requested_timeout_ms: 60_000,
                queued_ms: 0,
                warnings: Vec::new(),
                spawn_error: None,
            })
            .unwrap();
        registry.kill_all_jobs().await;
        let snapshot = handle.snapshot().expect("settled process snapshot");
        let admitted = dummy_admitted(&cwd);
        let req = ExecuteRequest {
            command: "sleep 30".to_string(),
            compact: Some(true),
            options: ExecOptions {
                tail_bytes: Some(3_000),
                ..ExecOptions::default()
            },
            ..ExecuteRequest::default()
        };
        let fg_opts = ForegroundRunOpts {
            wire_budget: Some(crate::shared::present::ShellWireBudget::new(
                4_096, true, true,
            )),
            reachable_exits: crate::shared::tools::ReachableExits::all_mcp(),
            ..ForegroundRunOpts::default()
        };
        let result = assemble_completed_result(
            &handle,
            &snapshot,
            &CompletedResultContext {
                admitted: &admitted,
                req: &req,
                fg_opts: &fg_opts,
                queued_ms: 0,
                registry: &registry,
                shutdown_cancelled: false,
                allow_screen_retention: true,
                compactor: None,
                verify_record: None,
            },
        );
        let log_id = result.payload["log_id"]
            .as_str()
            .expect("wire trim must preserve log_id for recovery");
        assert!(registry.get_log(log_id).is_some());
        assert_eq!(result.payload["truncated"], true);
    }

    #[tokio::test]
    async fn single_stream_handoff_preserves_full_budget_and_tightens_extreme_escapes() {
        use crate::shared::limits::COMPACT_SCREEN_BYTES;
        use crate::shared::present::compact_wire_len;

        let Ok(bash) = detect_bash(false, Duration::from_secs(3), CancellationToken::new()).await
        else {
            let _ = crate::shared::require_env_test(
                "single_stream_handoff_preserves_full_budget_and_tightens_extreme_escapes: Git Bash unavailable",
            );
            return;
        };
        let cwd = std::env::temp_dir();
        let make_handle = || {
            let exe = bash.path.clone();
            let dir = cwd.clone();
            async move {
                launch(LaunchRequest {
                    runtime: Runtime::Bash,
                    executable: exe,
                    command: "sleep 30".to_string(),
                    cwd: dir,
                    extra_env: Vec::new(),
                    env: Vec::new(),
                    stdin: None,
                    login: false,
                    options: ExecOptions::default(),
                    spill_dir: None,
                    stdout_tap: None,
                    stderr_tap: None,
                    reachable_exits: crate::shared::tools::ReachableExits::all_mcp(),
                })
                .await
                .unwrap()
            }
        };
        let registry = JobRegistry::with_limits(RegistryLimits {
            audit_target: AuditTarget::Disabled,
            ..RegistryLimits::default()
        });
        let admitted = dummy_admitted(&cwd);
        let fg_opts = ForegroundRunOpts {
            compact_screen_budget: Some(COMPACT_SCREEN_BYTES),
            reachable_exits: crate::shared::tools::ReachableExits::all_mcp(),
            ..ForegroundRunOpts::default()
        };
        let req = ExecuteRequest {
            command: "sleep 30".to_string(),
            compact: Some(true),
            ..ExecuteRequest::default()
        };

        // 1. Single-stream (stdout populated, stderr 0 bytes, merge_stderr=false):
        //    handoff_budget must NOT be halved by the empty stderr stream.
        let handle1 = make_handle().await;
        handle1.stdout().push(&vec![b'A'; 4_000]);
        let job1 = registry
            .register_job(JobRegistration {
                mode: JobMode::Background,
                audit_id: Some("aud-handoff-n1-a".to_string()),
                runtime: Runtime::Bash,
                command: "sleep 30".to_string(),
                cwd: cwd.to_string_lossy().into_owned(),
                handle: Arc::clone(&handle1),
                requested_timeout_ms: 60_000,
                queued_ms: 0,
                warnings: Vec::new(),
                spawn_error: None,
            })
            .unwrap();

        let res1 = assemble_handoff_result(
            &handle1,
            &job1,
            &admitted,
            &req,
            &fg_opts,
            HandoffStatus::default(),
        );
        let wire1 = compact_wire_len(&res1, false);
        let shown1 = res1["stdout"].as_str().unwrap_or("");
        assert!(
            shown1.len() >= 1_200,
            "single-stream handoff must not halve stdout preview (got {} B): {res1}",
            shown1.len()
        );
        assert!(
            wire1 <= COMPACT_SCREEN_BYTES,
            "single-stream handoff must fit <= 4096 B, got {wire1}"
        );

        // 2. Binary NUL stream is guarded cleanly and stays <= 4096 B.
        let handle2 = make_handle().await;
        handle2.stdout().push(&vec![0u8; 2_000]);
        let job2 = registry
            .register_job(JobRegistration {
                mode: JobMode::Background,
                audit_id: Some("aud-handoff-n1-b".to_string()),
                runtime: Runtime::Bash,
                command: "sleep 30".to_string(),
                cwd: cwd.to_string_lossy().into_owned(),
                handle: Arc::clone(&handle2),
                requested_timeout_ms: 60_000,
                queued_ms: 0,
                warnings: Vec::new(),
                spawn_error: None,
            })
            .unwrap();

        let res2 = assemble_handoff_result(
            &handle2,
            &job2,
            &admitted,
            &req,
            &fg_opts,
            HandoffStatus::default(),
        );
        let wire2 = compact_wire_len(&res2, false);
        assert!(
            wire2 <= COMPACT_SCREEN_BYTES,
            "binary handoff must fit <= 4096 B, got {wire2}"
        );
        assert_eq!(res2["truncated"], true);
        assert!(
            res2["stdout"]
                .as_str()
                .unwrap_or("")
                .starts_with("[binary output omitted:")
        );
        assert_eq!(res2["job_id"], job2.job_id);
        assert!(res2["read_hint"].as_str().is_some());
        assert!(res2["hint"].as_str().is_some());

        // 3. Extreme JSON escaping on non-binary text (quotes/backslashes -> 2x expansion):
        //    safety tightening still enforces <= 4096 B wire size.
        let handle3 = make_handle().await;
        handle3.stdout().push(&"\\\"".repeat(1_500).into_bytes());
        let job3 = registry
            .register_job(JobRegistration {
                mode: JobMode::Background,
                audit_id: Some("aud-handoff-n1-c".to_string()),
                runtime: Runtime::Bash,
                command: "sleep 30".to_string(),
                cwd: cwd.to_string_lossy().into_owned(),
                handle: Arc::clone(&handle3),
                requested_timeout_ms: 60_000,
                queued_ms: 0,
                warnings: Vec::new(),
                spawn_error: None,
            })
            .unwrap();

        let receipt = serde_json::json!({"current_id":"run-0123456789abcdef", "status":"pending"});
        let res3 = assemble_handoff_result(
            &handle3,
            &job3,
            &admitted,
            &req,
            &fg_opts,
            HandoffStatus {
                verify_record: Some(receipt.clone()),
                ..Default::default()
            },
        );
        assert_eq!(res3["verify_record"], receipt);
        let wire3 = compact_wire_len(&res3, false);
        assert!(
            wire3 <= COMPACT_SCREEN_BYTES,
            "extreme-escape handoff must tighten to <= 4096 B, got {wire3}"
        );
        assert_eq!(res3["truncated"], true);
        assert!(
            res3["hint"]
                .as_str()
                .unwrap_or("")
                .contains("Active processes ("),
            "running handoff hint should include live process tree summary: {res3}"
        );

        registry.kill_all_jobs().await;
        let completed_receipt =
            serde_json::json!({"current_id":"run-0123456789abcdef", "status":"failed"});
        let completed = assemble_completed_result(
            &handle3,
            &handle3.snapshot().expect("settled after kill"),
            &CompletedResultContext {
                admitted: &admitted,
                req: &req,
                fg_opts: &fg_opts,
                queued_ms: 0,
                registry: &registry,
                shutdown_cancelled: false,
                allow_screen_retention: true,
                compactor: None,
                verify_record: Some(completed_receipt.clone()),
            },
        );
        assert_eq!(completed.payload["verify_record"], completed_receipt);
        assert!(compact_wire_len(&completed.payload, false) <= COMPACT_SCREEN_BYTES);
    }
}
