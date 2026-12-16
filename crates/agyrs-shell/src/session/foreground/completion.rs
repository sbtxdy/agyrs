//! Settle an observed foreground exit, including DAG capture, verification and audit.

use super::{ActiveForeground, ForegroundRunOpts};
use crate::exec::{ExitSnapshot, KillReason, ProcessHandle};
use crate::output::PendingCheck;
use crate::session::admission::{AdmittedLaunch, spawn_session_audit};
use crate::session::batch_dag::DagNodeOutput;
use crate::session::foreground_result::{CompletedResultContext, assemble_completed_result};
use crate::session::outcomes::ExecOutcome;
use crate::session::service::{BatchItemExecResult, ExecutionService, base_exec_audit};
use crate::session::validate::ExecuteRequest;
use crate::shared::limits::{EXIT_DRAIN_HARD_CAP_MS, KILL_GRACE_MS};
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

pub(super) async fn complete_check(
    check: Option<PendingCheck>,
    handle: &ProcessHandle,
    snap: &ExitSnapshot,
) -> Option<Value> {
    let receipt = check?
        .complete(
            handle.stdout(),
            handle.stderr(),
            (snap.killed_by.is_none() && !snap.kill_failed).then_some(snap.exit_code),
            snap.timed_out,
        )
        .await;
    Some(receipt)
}

pub(super) async fn capture_dag_stdout_if_needed(
    handle: &ProcessHandle,
    snapshot: &ExitSnapshot,
    req: &ExecuteRequest,
    fg_opts: &ForegroundRunOpts,
) -> Option<Result<DagNodeOutput, String>> {
    let capture = fg_opts.capture_dag_stdout.clone()?;
    if snapshot.timed_out || snapshot.killed_by.is_some() || snapshot.kill_failed {
        return None;
    }
    let stdout = handle.stdout().clone();
    let options = req.options.clone();
    Some(
        tokio::task::spawn_blocking(move || capture.capture(&stdout, &options))
            .await
            .unwrap_or_else(|err| Err(format!("DAG stdout capture failed: {err}"))),
    )
}

impl ExecutionService {
    pub(super) async fn settle_foreground_completed(
        &self,
        req: &ExecuteRequest,
        admitted: &AdmittedLaunch,
        active: ActiveForeground,
        snapshot: ExitSnapshot,
        fg_opts: &ForegroundRunOpts,
    ) -> BatchItemExecResult {
        let ActiveForeground {
            check,
            lease,
            handle,
            queued_ms,
            ..
        } = active;
        let retain_descendant =
            (!fg_opts.one_shot && handle.command_job().is_some() && handle.has_live_descendants())
                .then(|| Arc::clone(&handle));
        self.tracked_handles
            .finish_in_flight(lease.handle_key, retain_descendant, &self.shutdown)
            .await;
        let _close_gate = lease.into_close_gate();

        let dag_stdout = capture_dag_stdout_if_needed(&handle, &snapshot, req, fg_opts).await;
        let receipt = complete_check(check, &handle, &snapshot).await;
        let assembly = assemble_completed_result(
            &handle,
            &snapshot,
            &CompletedResultContext {
                admitted,
                req,
                fg_opts,
                queued_ms,
                registry: &self.jobs,
                shutdown_cancelled: self.shutdown.is_cancelled(),
                allow_screen_retention: true,
                compactor: self.output_compactor.as_deref(),
                verify_record: receipt,
            },
        );
        self.emit_foreground_finish_audit(admitted, req, &handle, &snapshot, &assembly.payload);
        BatchItemExecResult {
            payload: assembly.payload,
            clean_success: assembly.clean_success,
            deferred_log: assembly.deferred_log,
            dag_stdout,
        }
    }

    pub(super) async fn settle_aborted_handoff(
        &self,
        req: &ExecuteRequest,
        admitted: &AdmittedLaunch,
        active: ActiveForeground,
        fg_opts: &ForegroundRunOpts,
        timed_out: bool,
    ) -> BatchItemExecResult {
        let ActiveForeground {
            check,
            lease,
            handle,
            queued_ms,
            ..
        } = active;

        if !handle.kill_failed() && !handle.is_kill_pending() && !handle.is_exited() {
            let reason = if self.shutdown.is_cancelled() {
                KillReason::Shutdown
            } else if timed_out {
                KillReason::Timeout
            } else {
                KillReason::Kill
            };
            let _ = handle.stop(reason, 0).await;
        }
        let _ = tokio::time::timeout(
            Duration::from_millis(EXIT_DRAIN_HARD_CAP_MS + KILL_GRACE_MS),
            handle.wait_settled(),
        )
        .await;
        let _ = self.tracked_handles.remove_in_flight(lease.handle_key);
        let _close_gate = lease.into_close_gate();

        if let Some(snap) = handle.snapshot() {
            let dag_stdout = capture_dag_stdout_if_needed(&handle, &snap, req, fg_opts).await;
            let receipt = complete_check(check, &handle, &snap).await;
            let assembly = assemble_completed_result(
                &handle,
                &snap,
                &CompletedResultContext {
                    admitted,
                    req,
                    fg_opts,
                    queued_ms,
                    registry: &self.jobs,
                    shutdown_cancelled: self.shutdown.is_cancelled(),
                    allow_screen_retention: !fg_opts.one_shot && !self.shutdown.is_cancelled(),
                    compactor: self.output_compactor.as_deref(),
                    verify_record: receipt,
                },
            );
            self.emit_foreground_finish_audit(admitted, req, &handle, &snap, &assembly.payload);
            return BatchItemExecResult {
                payload: assembly.payload,
                clean_success: assembly.clean_success,
                deferred_log: if fg_opts.one_shot || self.shutdown.is_cancelled() {
                    None
                } else {
                    assembly.deferred_log
                },
                dag_stdout,
            };
        }

        let mut out = if self.shutdown.is_cancelled() {
            ExecOutcome::server_closed(
                &admitted.audit_id,
                "The session closed before the tree stop could be confirmed. Check the process by pid.",
            )
        } else {
            let mut o = ExecOutcome::base_failure().with_audit_id(&admitted.audit_id);
            o.hint = Some(
                "Could not confirm that the process tree stopped. Check the process by pid."
                    .to_string(),
            );
            o
        }
        .with_timing(handle.elapsed_ms(), queued_ms, admitted.requested_timeout_ms);
        out.pid = Some(handle.pid());
        out.exit_code = None;
        out.still_running = true;
        out.kill_failed = true;

        let mut sf_rec = base_exec_audit(admitted, req, "stop-failed");
        sf_rec.pid = Some(handle.pid());
        sf_rec.duration_ms = Some(out.duration_ms);
        sf_rec.error_code = out.error_code.map(|c| c.as_str().to_string());
        sf_rec.reason = Some(
            if self.shutdown.is_cancelled() {
                "Session closed before process tree stop could be confirmed."
            } else {
                "Process tree stop could not be confirmed."
            }
            .to_string(),
        );
        spawn_session_audit(&self.audit_target, sf_rec);

        out.verify_record = check.map(|check| check.receipt("unknown"));
        BatchItemExecResult {
            payload: out.into_value(),
            clean_success: false,
            deferred_log: None,
            dag_stdout: None,
        }
    }

    pub(super) fn emit_foreground_finish_audit(
        &self,
        admitted: &AdmittedLaunch,
        req: &ExecuteRequest,
        handle: &ProcessHandle,
        snapshot: &ExitSnapshot,
        payload: &Value,
    ) {
        let error_code = payload
            .get("error_code")
            .and_then(Value::as_str)
            .map(str::to_string);
        let still_running = payload
            .get("still_running")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let phase = match (error_code.as_deref(), snapshot.killed_by) {
            (Some("EXEC_CANCELLED"), _) => "preflight-cancelled",
            (Some("SERVER_CLOSED"), _) | (_, Some(KillReason::Shutdown)) => "session-closed",
            _ if still_running => "stop-failed",
            (Some(_), _) => "error",
            _ => "finish",
        };
        let mut rec = base_exec_audit(admitted, req, phase);
        rec.exit_code = Some(snapshot.exit_code);
        rec.reason = snapshot.killed_by.map(|reason| reason.to_string());
        rec.error_code = error_code;
        rec.duration_ms = Some(snapshot.duration_ms);
        rec.pid = Some(handle.pid());
        rec.stdout_log_path = handle
            .stdout()
            .spill_path()
            .map(|p| p.to_string_lossy().into_owned());
        rec.stderr_log_path = handle
            .stderr()
            .spill_path()
            .map(|p| p.to_string_lossy().into_owned());
        spawn_session_audit(&self.audit_target, rec);
    }
}
