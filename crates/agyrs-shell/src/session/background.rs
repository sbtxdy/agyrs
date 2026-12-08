//! Background job launch (`job_start`) and optional startup readiness observation
//! (`ready.text` / `ready.port`) implemented on [`ExecutionService`].

use crate::exec::{KillReason, launch};
use crate::jobs::{
    JobMode, PreparedRead, ReadJobRequest, ReadOptions, ReadTarget, read_prepared_job,
};
use crate::session::admission::{AdmittedLaunch, spawn_session_audit};
use crate::session::outcomes::{BackgroundStartedOutcome, ExecOutcome};
use crate::session::service::{
    CallCtx, ExecutionService, base_exec_audit, build_job_registration, ensure_server_job_attached,
};
use crate::session::validate::ExecuteRequest;
use crate::shared::error_code::ErrorCode;
use crate::shared::limits::DEFAULT_JOB_WAIT_MS;
use chrono::SecondsFormat;
use regex::Regex;
use serde_json::{Value, json};
use std::time::Duration;

impl ExecutionService {
    pub(super) async fn run_background(
        &self,
        req: &ExecuteRequest,
        admitted: &AdmittedLaunch,
        ready_pattern: Option<Regex>,
        call: CallCtx<'_>,
    ) -> Value {
        if let Some(full) = self.capacity_failure(&admitted.audit_id, true) {
            return self.record_post_admit_failure(admitted, req, full, "not-accepted");
        }

        ensure_server_job_attached();
        let launch_req = self.build_launch_request(req, admitted, false, Vec::new());
        let handle = match launch(launch_req).await {
            Ok(h) => h,
            Err(err) => {
                let out = ExecOutcome::launch_error(&admitted.audit_id, err);
                return self.record_post_admit_failure(admitted, req, out, "error");
            }
        };

        // Explicit background jobs default to unlimited lifetime unless caller passed `timeout_ms`.
        let bg_timeout_ms = if admitted.explicit_timeout {
            admitted.requested_timeout_ms
        } else {
            0
        };
        if bg_timeout_ms > 0 {
            handle.arm_timeout(Duration::from_millis(bg_timeout_ms));
        }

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
                return self.record_post_admit_failure(admitted, req, full, "not-accepted");
            }
        };

        let mut start_rec = base_exec_audit(admitted, req, "start");
        start_rec.job_id = Some(job.job_id.clone());
        start_rec.pid = Some(job.pid());
        spawn_session_audit(&self.audit_target, start_rec);

        if req.ready.is_some() {
            return self
                .observe_job_startup(req, &job.job_id, ready_pattern, &admitted.warnings, call)
                .await;
        }

        BackgroundStartedOutcome {
            job_id: job.job_id.clone(),
            status: "running",
            still_running: true,
            pid: job.pid(),
            started_at: job
                .started_at()
                .to_rfc3339_opts(SecondsFormat::Millis, true),
            timeout_ms: job.timeout_ms(),
            queued_ms: 0,
            command: req.command.clone(),
            shell: admitted.runtime.as_str(),
            cwd: admitted.cwd_display.clone(),
            audit_id: admitted.audit_id.clone(),
            warnings: admitted.warnings.clone(),
        }
        .into_value()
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
        let prepared = PreparedRead {
            target,
            ready_pattern,
            filter_pattern: None,
        };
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
