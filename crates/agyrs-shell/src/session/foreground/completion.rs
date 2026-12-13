//! Settle an observed foreground exit, including DAG capture, verification and audit.

use super::{ActiveForeground, ForegroundRunOpts};
use crate::exec::{ExitSnapshot, KillReason, ProcessHandle};
use crate::output::PendingCheck;
use crate::session::admission::{AdmittedLaunch, spawn_session_audit};
use crate::session::batch_dag::DagNodeOutput;
use crate::session::foreground_result::{CompletedResultContext, assemble_completed_result};
use crate::session::service::{BatchItemExecResult, ExecutionService, base_exec_audit};
use crate::session::validate::ExecuteRequest;
use serde_json::Value;
use std::sync::Arc;

pub(super) async fn complete_check(
    check: PendingCheck,
    handle: &ProcessHandle,
    snap: &ExitSnapshot,
) -> Value {
    check
        .complete(
            handle.stdout(),
            handle.stderr(),
            (snap.killed_by.is_none() && !snap.kill_failed).then_some(snap.exit_code),
            snap.timed_out,
        )
        .await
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
            permit,
            handle,
            handle_key,
            queued_ms,
            ..
        } = active;
        let retain_descendant =
            (!fg_opts.one_shot && handle.command_job().is_some() && handle.has_live_descendants())
                .then(|| Arc::clone(&handle));
        self.tracked_handles
            .finish_in_flight(handle_key, retain_descendant, &self.shutdown);
        drop(permit);

        let dag_stdout = capture_dag_stdout_if_needed(&handle, &snapshot, req, fg_opts).await;
        let receipt = match check {
            Some(check) => Some(complete_check(check, &handle, &snapshot).await),
            None => None,
        };
        let mut assembly = assemble_completed_result(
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
            },
        );
        if let Some(receipt) = receipt {
            assembly.payload["verify_record"] = receipt;
        }
        self.emit_foreground_finish_audit(admitted, req, &handle, &snapshot, &assembly.payload);
        BatchItemExecResult {
            payload: assembly.payload,
            clean_success: assembly.clean_success,
            deferred_log: assembly.deferred_log,
            dag_stdout,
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
