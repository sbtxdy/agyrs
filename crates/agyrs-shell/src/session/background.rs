//! Background job launch (`job_start`) and optional startup readiness observation
//! (`ready.text` / `ready.port`) implemented on [`ExecutionService`].

use crate::exec::{KillReason, launch_background};
use crate::jobs::{
    JobMode, JobRecord, PreparedRead, ReadJobRequest, ReadOptions, ReadTarget, read_prepared_job,
    write_failure,
};
use crate::session::admission::{AdmittedLaunch, spawn_session_audit};
use crate::session::outcomes::{BackgroundStartedOutcome, ExecOutcome};
use crate::session::service::{
    CallCtx, ExecutionService, base_exec_audit, build_job_registration, ensure_server_job_attached,
};
use crate::session::validate::ExecuteRequest;
use crate::shared::error_code::ErrorCode;
use crate::shared::limits::DEFAULT_JOB_WAIT_MS;
use regex::Regex;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

impl ExecutionService {
    pub(super) async fn run_background(
        self: &Arc<Self>,
        req: &ExecuteRequest,
        admitted: Box<AdmittedLaunch>,
        ready_pattern: Option<Regex>,
        call: CallCtx<'_>,
    ) -> Value {
        // Dropping the caller cannot cancel the blocking spawn. Keep ownership through
        // registration or cleanup, but let the caller cancel its own readiness wait.
        let service = Arc::clone(self);
        let request = req.clone();
        let audit_id = admitted.audit_id.clone();
        // Spawning itself is not interruptible. A dropped RPC must still signal
        // the owning task so unpublished interactive children are reaped.
        let cancel = call.cancel.child_token();
        let _cancel_on_drop = cancel.clone().drop_guard();
        let start =
            tokio::spawn(
                async move { service.start_background(&request, &admitted, &cancel).await },
            );
        let job = match start.await {
            Ok(Ok(job)) => job,
            Ok(Err(failure)) => return failure,
            Err(err) => {
                return ExecOutcome::failure(
                    ErrorCode::ExecFailed,
                    format!("Background launch task failed: {err}"),
                )
                .with_audit_id(audit_id)
                .into_value();
            }
        };
        if req.ready.is_some() {
            return self
                .observe_job_startup(req, &job.job_id, ready_pattern, &job.warnings, call)
                .await;
        }

        let mut result = BackgroundStartedOutcome {
            job_id: job.job_id.clone(),
            status: "running",
            still_running: true,
            pid: job.pid(),
            started_at: format!("{:.3}", job.started_at()),
            timeout_ms: job.timeout_ms(),
            queued_ms: 0,
            command: job.command.clone(),
            shell: job.runtime.as_str(),
            cwd: job.cwd.clone(),
            audit_id,
            warnings: job.warnings.clone(),
        }
        .into_value();
        if let Some(closed) = job.handle.stdin_closed() {
            result["interactive"] = json!(true);
            result["stdin_closed"] = json!(closed);
        }
        result
    }

    async fn start_background(
        &self,
        req: &ExecuteRequest,
        admitted: &AdmittedLaunch,
        cancel: &CancellationToken,
    ) -> Result<Arc<JobRecord>, Value> {
        let launch_guard = self.launches.read().await;
        if self.shutdown.is_cancelled() {
            let out = ExecOutcome::server_closed(
                &admitted.audit_id,
                "The server session ended before launch.",
            );
            return Err(self.record_post_admit_failure(admitted, req, out, "session-closed"));
        }
        if req.interactive && cancel.is_cancelled() {
            let out = ExecOutcome::cancelled_before_start(&admitted.audit_id);
            return Err(self.record_post_admit_failure(admitted, req, out, "preflight-cancelled"));
        }
        if let Some(full) = self.capacity_failure(&admitted.audit_id, true) {
            return Err(self.record_post_admit_failure(admitted, req, full, "not-accepted"));
        }

        ensure_server_job_attached();
        let launch_req = self.build_launch_request(req, admitted, false, Vec::new());
        let process = launch_background(launch_req, admitted.failure_hints, req.interactive);
        let handle = match process.await {
            Ok(h) => h,
            Err(err) => {
                let out = ExecOutcome::launch_error(&admitted.audit_id, err);
                return Err(self.record_post_admit_failure(admitted, req, out, "error"));
            }
        };

        #[cfg(test)]
        if let Some((started, resume)) = self.before_background_registration.get() {
            started.send(handle.pid()).await.unwrap();
            resume.notified().await;
        }

        if self.shutdown.is_cancelled() {
            let stopped = Self::stop_for_shutdown(&handle).await;
            let mut out = ExecOutcome::server_closed(
                &admitted.audit_id,
                "The server session ended during background launch.",
            );
            if stopped.kill_failed {
                out.kill_failed = true;
                out.hint = stopped.hint.or(out.hint);
            }
            return Err(self.record_post_admit_failure(admitted, req, out, "session-closed"));
        }

        // An unpublished interactive job cannot be addressed by the caller.
        // Stop it before any initial input. Keep ownership via the registry
        // if Windows cannot confirm termination.
        let cancelled = req.interactive && cancel.is_cancelled();
        if cancelled && !handle.stop(KillReason::Kill, 0).await.kill_failed {
            let mut out = ExecOutcome::failure(
                ErrorCode::ExecCancelled,
                "The interactive launch was cancelled after spawn. No input was sent.",
            )
            .with_audit_id(&admitted.audit_id);
            out.pid = Some(handle.pid());
            out.duration_ms = handle.elapsed_ms();
            return Err(self.record_post_admit_failure(admitted, req, out, "launch-cancelled"));
        }

        // Explicit background jobs default to unlimited lifetime unless caller passed `timeout_ms`.
        let bg_timeout_ms = if admitted.explicit_timeout {
            admitted.requested_timeout_ms
        } else {
            0
        };
        if bg_timeout_ms > 0 {
            handle.arm_timeout(Duration::from_millis(bg_timeout_ms));
        }

        let initial = req
            .stdin
            .as_deref()
            .filter(|s| !s.is_empty())
            .and_then(|text| {
                let mut writer = handle.stdin_writer()?;
                writer.reserve_initial();
                Some((writer, text))
            });
        let reg = build_job_registration(
            admitted,
            &req.command,
            &handle,
            JobMode::Background,
            bg_timeout_ms,
            0,
        );
        let job = match self
            .jobs
            .register_job_with_foreground_active(reg, self.in_flight_count())
        {
            Ok(j) => j,
            Err(_) => {
                let stop_res = handle.stop(KillReason::Kill, 0).await;
                let mut full = self
                    .capacity_failure(&admitted.audit_id, true)
                    .unwrap_or_else(|| {
                        let mut out = ExecOutcome::base_failure().with_audit_id(&admitted.audit_id);
                        out.error_code = Some(ErrorCode::TooManyJobs);
                        out
                    });
                if stop_res.kill_failed {
                    full.kill_failed = true;
                    if let Some(stop_hint) = stop_res.hint {
                        full.hint = Some(stop_hint);
                    }
                }
                return Err(self.record_post_admit_failure(admitted, req, full, "not-accepted"));
            }
        };

        let mut start_rec = base_exec_audit(admitted, req, "start");
        start_rec.job_id = Some(job.job_id.clone());
        start_rec.pid = Some(job.pid());
        spawn_session_audit(&self.audit_target, start_rec);
        drop(launch_guard);
        if cancelled {
            let mut result = write_failure(&job, ErrorCode::ExecCancelled, 0);
            result["interactive"] = json!(true);
            result["audit_id"] = json!(admitted.audit_id);
            result["kill_failed"] = json!(true);
            result["still_running"] = json!(job.is_running());
            result["hint"] = json!(
                "Cancelled launch could not confirm termination. Check this job_id before retrying."
            );
            return Err(result);
        }

        // The job is now visible to wait/kill and owned by session shutdown.
        if let Some((writer, text)) = initial
            && let Err((code, n)) = writer
                .send(text, false, DEFAULT_JOB_WAIT_MS, cancel, &self.shutdown)
                .await
        {
            let mut result = write_failure(&job, code, n);
            result["interactive"] = json!(true);
            result["audit_id"] = json!(admitted.audit_id);
            result["still_running"] = json!(job.is_running());
            return Err(result);
        }

        Ok(job)
    }

    pub(super) async fn observe_job_startup(
        &self,
        req: &ExecuteRequest,
        job_id: &str,
        ready_pattern: Option<Regex>,
        warnings: &[String],
        call: CallCtx<'_>,
    ) -> Value {
        let ready = req
            .ready
            .as_ref()
            .expect("observe_job_startup requires job_start with ready");
        let read_req = ReadJobRequest {
            job_id: Some(job_id.to_string()),
            wait_ms: Some(ready.wait_ms.unwrap_or(DEFAULT_JOB_WAIT_MS)),
            ready: Some(ready.spec.clone()),
            include_command: Some(false),
            compact: req.compact,
            options: ReadOptions {
                strip_ansi: req.options.strip_ansi,
                ..ReadOptions::default()
            },
            ..ReadJobRequest::default()
        };
        let target = match self.jobs.get_job(job_id) {
            Some(job) => ReadTarget::Job(job),
            None => ReadTarget::Missing,
        };
        let prepared = PreparedRead::new(target, ready_pattern, None);
        let mut observed = read_prepared_job(
            &read_req,
            &self.jobs,
            prepared,
            call.cancel,
            call.heartbeat,
            call.compact_screen_budget,
            self.output_compactor.as_deref(),
        )
        .await;
        if let Some(obj) = observed.as_object_mut() {
            obj.insert("queued_ms".to_string(), json!(0));
            if !warnings.is_empty() && !obj.contains_key("warnings") {
                obj.insert("warnings".to_string(), json!(warnings));
            }
        }
        observed
    }
}
