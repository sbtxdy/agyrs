//! Event loop and scanner planner for [`super::wait_for_text`] and [`super::wait_for_abort`].

use super::error_abort::AbortHit;
use super::scanner::PageCfg;
use super::{
    ScanHit, ScanQuery, SearchResume, StreamScanner, TextMatch, TextWaitOutcome, WaitOptions,
};
use crate::jobs::registry::{JobRecord, OutputSnapshot, wait_for_job_event_since};
use crate::jobs::service::StreamSelection;
use crate::output::OutputChannel;
use std::future::Future;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy)]
pub(super) struct WaitStreams<'a> {
    pub(super) stdout: &'a OutputChannel,
    pub(super) stderr: &'a OutputChannel,
    pub(super) merge_stderr: bool,
}

impl<'a> WaitStreams<'a> {
    pub(super) fn from_job(job: &'a JobRecord) -> Self {
        Self {
            stdout: job.handle.stdout(),
            stderr: job.handle.stderr(),
            merge_stderr: job.handle.merge_stderr(),
        }
    }
}

pub(super) struct WaitPlan<'a> {
    pub(super) ready_stream: Option<StreamSelection>,
    pub(super) abort_stream: Option<StreamSelection>,
    pub(super) query: ScanQuery<'a>,
}

pub(super) fn build_scanners<'a>(
    streams: WaitStreams<'a>,
    plan: &WaitPlan<'_>,
    opts: &WaitOptions,
) -> Vec<StreamScanner<'a>> {
    let mut scanners = Vec::with_capacity(2);
    for (name, ch, start) in [
        ("stdout", streams.stdout, opts.offset_bytes.unwrap_or(0)),
        (
            "stderr",
            streams.stderr,
            opts.stderr_offset_bytes.unwrap_or(0),
        ),
    ] {
        if name == "stderr" && streams.merge_stderr {
            continue;
        }
        let watch_ready = plan.ready_stream.is_some_and(|s| s.includes_name(name));
        let watch_abort = plan.abort_stream.is_some_and(|s| s.includes_name(name));
        if watch_ready || watch_abort {
            scanners.push(StreamScanner::new(
                name,
                ch,
                start,
                watch_ready,
                watch_abort,
                &plan.query,
            ));
        }
    }
    scanners
}

pub(super) async fn run_wait_loop(
    job: &JobRecord,
    plan: &WaitPlan<'_>,
    opts: &WaitOptions,
    cancel: CancellationToken,
) -> TextWaitOutcome {
    run_wait_loop_with(
        WaitStreams::from_job(job),
        plan,
        opts,
        cancel,
        || job.is_running(),
        |wait_ms, cancel, observed| async move {
            wait_for_job_event_since(job, wait_ms, &cancel, Some(observed)).await;
        },
    )
    .await
}

pub(super) async fn run_wait_loop_with<Fut>(
    streams: WaitStreams<'_>,
    plan: &WaitPlan<'_>,
    opts: &WaitOptions,
    cancel: CancellationToken,
    mut is_running: impl FnMut() -> bool,
    mut wait_event: impl FnMut(u64, CancellationToken, OutputSnapshot) -> Fut,
) -> TextWaitOutcome
where
    Fut: Future<Output = ()>,
{
    let mut scanners = build_scanners(streams, plan, opts);

    let page_cfg = PageCfg {
        strip_ansi: plan.query.strip_ansi,
        fallback: plan.query.fallback,
        limit: None,
    };
    let deadline = Instant::now() + Duration::from_millis(opts.wait_ms);
    let mut found: Option<TextMatch> = None;
    let reason: &'static str;

    loop {
        if cancel.is_cancelled() {
            reason = "cancelled";
            break;
        }
        let was_running = is_running();
        let watch_stdout = scanners.iter().any(|s| s.stream == "stdout" && !s.capped);
        let watch_stderr = scanners.iter().any(|s| s.stream == "stderr" && !s.capped);
        let mut before_scan = OutputSnapshot::capture_watched(
            streams.stdout,
            streams.stderr,
            watch_stdout,
            watch_stderr,
        );
        let before_stdout_truncated = before_scan.stdout_truncated;
        let before_stderr_truncated = before_scan.stderr_truncated;
        let mut backlog = false;
        let mut ready_hit: Option<(usize, TextMatch)> = None;
        let mut abort_hit: Option<AbortHit> = None;

        for (idx, scanner) in scanners.iter_mut().enumerate() {
            if scanner.capped {
                continue;
            }
            let (hit, has_more) = scanner.scan_page(&plan.query, page_cfg);
            match hit {
                Some(ScanHit::Abort(m)) => {
                    abort_hit = Some(m);
                    break;
                }
                Some(ScanHit::Ready(m)) => {
                    ready_hit = Some((idx, m));
                    break;
                }
                None => {
                    backlog |= has_more;
                    let was_truncated = if scanner.stream == "stdout" {
                        before_stdout_truncated
                    } else {
                        before_stderr_truncated
                    };
                    if was_truncated
                        && !has_more
                        && scanner.channel.log_truncated()
                        && !scanner.has_pending()
                    {
                        scanner.capped = true;
                    }
                }
            }
        }
        if !scanners.iter().any(|s| s.stream == "stdout" && !s.capped) {
            before_scan.watch_stdout = false;
        }
        if !scanners.iter().any(|s| s.stream == "stderr" && !s.capped) {
            before_scan.watch_stderr = false;
        }

        let mut wake_at = deadline;
        let exited = !backlog && !was_running;
        if abort_hit.is_none()
            && ready_hit.is_none()
            && (exited || plan.query.ready_line_end.is_none())
        {
            let now = Instant::now();
            for (idx, scanner) in scanners.iter_mut().enumerate() {
                if scanner.capped {
                    continue;
                }
                match scanner.poll_pending(now, &mut wake_at, exited, &plan.query, page_cfg) {
                    Some(ScanHit::Abort(m)) => {
                        abort_hit = Some(m);
                        break;
                    }
                    Some(ScanHit::Ready(m)) => {
                        ready_hit = Some((idx, m));
                        break;
                    }
                    None => {}
                }
            }
        }

        // Cross-stream abort always beats ready: drain any already-buffered bytes on other
        // abort-watching streams from their current cursor before finalizing a ready hit.
        if abort_hit.is_none()
            && let Some((winner_idx, _)) = ready_hit.as_ref()
        {
            for (idx, scanner) in scanners.iter_mut().enumerate() {
                if idx != *winner_idx
                    && !scanner.capped
                    && let Some(m) = scanner.drain_buffered_abort(&plan.query, page_cfg)
                {
                    abort_hit = Some(m);
                    break;
                }
            }
        }

        if let Some(hit) = abort_hit {
            found = Some(hit.matched);
            reason = hit.reason;
            break;
        }
        if let Some((_, m)) = ready_hit {
            found = Some(m);
            reason = "matched";
            break;
        }
        if exited {
            reason = "exited";
            break;
        }
        // The job can publish its final bytes and exit after scan_page took its snapshot.
        if !backlog && !is_running() {
            continue;
        }
        let stop_due_to_truncation = !backlog
            && if plan.ready_stream.is_some() {
                scanners.iter().any(StreamScanner::is_ready)
                    && scanners.iter().filter(|s| s.is_ready()).all(|s| s.capped)
            } else {
                !scanners.is_empty() && scanners.iter().all(|s| s.capped)
            };
        if stop_due_to_truncation {
            reason = "log_truncated";
            break;
        }
        let now = Instant::now();
        if now >= deadline {
            reason = "timeout";
            break;
        }
        if backlog {
            tokio::task::yield_now().await;
        } else {
            let wait_ms = wake_at
                .saturating_duration_since(now)
                .as_millis()
                .min(u128::from(u64::MAX)) as u64;
            wait_event(wait_ms.max(1), cancel.clone(), before_scan).await;
        }
    }

    let skipped: usize = scanners.iter().map(StreamScanner::skipped).sum();
    let search_resume = if matches!(reason, "timeout" | "cancelled" | "log_truncated") {
        let mut sr = SearchResume::default();
        for s in &scanners {
            if s.stream == "stdout" {
                sr.offset_bytes = Some(s.resume_offset());
            } else {
                sr.stderr_offset_bytes = Some(s.resume_offset());
            }
        }
        (!sr.is_empty()).then_some(sr)
    } else {
        None
    };

    TextWaitOutcome {
        wait_reason: reason,
        matched: found,
        long_lines_skipped: skipped,
        search_resume,
    }
}
