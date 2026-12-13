//! Foreground execution pipeline (`exec`, `exec_batch` items, and one-shot CLI commands)
//! implemented on [`ExecutionService`]: process launch, foreground budget waiting, and
//! completion or handoff settlement.

#[cfg(test)]
use crate::exec::launch;
use crate::exec::{
    ExitSnapshot, ForegroundOutcome, KillReason, ProcessHandle, launch_with_interpreter,
    run_with_foreground_budget_abortable,
};
use crate::jobs::JobMode;
use crate::session::admission::{AdmittedLaunch, spawn_session_audit};
use crate::session::batch_dag::{DagCapture, DagNodeOutput};
use crate::session::foreground_queue::AcquiredForegroundSlot;
use crate::session::foreground_result::{
    CompletedResultContext, assemble_completed_result, assemble_handoff_result,
};
use crate::session::outcomes::ExecOutcome;
use crate::session::semaphore::FifoPermit;
use crate::session::service::{
    BatchItemExecResult, CallCtx, ExecutionService, base_exec_audit, build_job_registration,
    ensure_server_job_attached, fail_fast_not_started_result,
};
use crate::session::validate::ExecuteRequest;
use crate::shared::limits::{EXIT_DRAIN_HARD_CAP_MS, FOREGROUND_MS, KILL_GRACE_MS};
use crate::shared::tools::ReachableExits;
use parking_lot::{Mutex, MutexGuard};
use regex::Regex;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

struct DrainedHandles {
    in_flight: Vec<(u64, Arc<ProcessHandle>)>,
    foreground_descendants: Vec<(u64, Arc<ProcessHandle>)>,
}

#[derive(Default)]
struct TrackedHandlesInner {
    closed: bool,
    in_flight: HashMap<u64, Arc<ProcessHandle>>,
    foreground_descendants: HashMap<u64, Arc<ProcessHandle>>,
}

/// Atomic tracker for in-flight foreground handles and residual foreground Job Object descendants,
/// synchronizing completion/handoff transitions against [`ExecutionService::close`].
pub(super) struct TrackedHandles {
    next_key: AtomicU64,
    inner: Arc<Mutex<TrackedHandlesInner>>,
}

fn spawn_shutdown_stop(handle: Arc<ProcessHandle>) {
    if let Ok(rt) = tokio::runtime::Handle::try_current() {
        rt.spawn(async move {
            let _ = handle.stop(KillReason::Shutdown, 0).await;
        });
    }
}

impl TrackedHandles {
    pub(super) fn new() -> Self {
        Self {
            next_key: AtomicU64::new(1),
            inner: Arc::new(Mutex::new(TrackedHandlesInner::default())),
        }
    }

    fn lock(&self) -> MutexGuard<'_, TrackedHandlesInner> {
        self.inner.lock()
    }

    pub(super) fn in_flight_count(&self) -> usize {
        self.lock().in_flight.len()
    }

    pub(super) fn collect_running_pids(&self, seen: &mut HashSet<u32>) {
        for h in self.lock().in_flight.values() {
            if !h.is_exited() && h.pid() != 0 {
                seen.insert(h.pid());
            }
        }
    }

    pub(super) fn register_in_flight(&self, handle: Arc<ProcessHandle>) -> u64 {
        let key = self.next_key.fetch_add(1, Ordering::Relaxed);
        let already_closed = {
            let mut st = self.lock();
            if st.closed {
                true
            } else {
                st.in_flight.insert(key, Arc::clone(&handle));
                false
            }
        };
        if already_closed {
            spawn_shutdown_stop(handle);
        }
        key
    }

    pub(super) fn remove_in_flight(&self, key: u64) -> bool {
        let mut st = self.lock();
        st.in_flight.remove(&key);
        st.closed
    }

    pub(super) fn finish_in_flight(
        &self,
        key: u64,
        live_descendant: Option<Arc<ProcessHandle>>,
        shutdown: &CancellationToken,
    ) {
        let stop_now = {
            let mut st = self.lock();
            st.in_flight.remove(&key);
            if let Some(handle) = live_descendant {
                st.foreground_descendants
                    .retain(|_, h| h.has_live_descendants());
                if st.closed {
                    Some(handle)
                } else {
                    st.foreground_descendants.insert(key, Arc::clone(&handle));
                    if let Ok(rt) = tokio::runtime::Handle::try_current() {
                        let inner = Arc::clone(&self.inner);
                        let shutdown = shutdown.clone();
                        rt.spawn(async move {
                            loop {
                                tokio::select! {
                                    biased;
                                    () = shutdown.cancelled() => break,
                                    () = tokio::time::sleep(Duration::from_millis(500)) => {}
                                }
                                if !handle.has_live_descendants() {
                                    inner.lock().foreground_descendants.remove(&key);
                                    break;
                                }
                            }
                        });
                    }
                    None
                }
            } else {
                None
            }
        };
        if let Some(handle) = stop_now {
            spawn_shutdown_stop(handle);
        }
    }

    fn drain_for_close(&self) -> DrainedHandles {
        let mut st = self.lock();
        st.closed = true;
        DrainedHandles {
            in_flight: st.in_flight.drain().collect(),
            foreground_descendants: st.foreground_descendants.drain().collect(),
        }
    }

    pub(super) async fn close(&self) {
        let drained = self.drain_for_close();
        let mut stops = JoinSet::new();
        for (_, handle) in drained.in_flight {
            stops.spawn(async move {
                ExecutionService::stop_for_shutdown(&handle).await;
            });
        }
        for (_, handle) in drained.foreground_descendants {
            if handle.has_live_descendants() {
                stops.spawn(async move {
                    let _ = handle.stop(KillReason::Shutdown, 0).await;
                });
            }
        }
        while stops.join_next().await.is_some() {}
    }
}

#[derive(Default)]
pub(super) struct ForegroundRunOpts {
    pub(super) filter: Option<Regex>,
    pub(super) batch_deadline: Option<Instant>,
    pub(super) omit_passing_output: bool,
    pub(super) compact_screen_budget: Option<usize>,
    pub(super) defer_screen_log: bool,
    pub(super) one_shot: bool,
    pub(super) reachable_exits: ReachableExits,
    pub(super) extra_env: Vec<(String, String)>,
    pub(super) capture_dag_stdout: Option<DagCapture>,
    pub(super) abort: Option<CancellationToken>,
}

struct ActiveForeground {
    permit: FifoPermit,
    handle: Arc<ProcessHandle>,
    handle_key: u64,
    queued_ms: u64,
    waited_in_queue: bool,
    rem_after_dir: Duration,
}

async fn capture_dag_stdout_if_needed(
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
    pub(super) async fn run_foreground(
        &self,
        req: &ExecuteRequest,
        admitted: &AdmittedLaunch,
        call: CallCtx<'_>,
        mut fg_opts: ForegroundRunOpts,
    ) -> BatchItemExecResult {
        let abort = fg_opts.abort.clone();
        if !call.cancel.is_cancelled()
            && abort.as_ref().is_some_and(CancellationToken::is_cancelled)
        {
            return fail_fast_not_started_result();
        }
        let slot_outcome = tokio::select! {
            biased;
            () = async {
                match abort.as_ref() {
                    Some(tok) => tok.cancelled().await,
                    None => std::future::pending::<()>().await,
                }
            }, if abort.is_some() && !call.cancel.is_cancelled() => return fail_fast_not_started_result(),
            res = self.acquire_foreground_slot(
                req,
                admitted,
                &call.cancel,
                call.heartbeat,
                fg_opts.one_shot,
                fg_opts.reachable_exits,
            ) => res,
        };
        let slot = match slot_outcome {
            Ok(slot) => slot,
            Err(rejection) => {
                return BatchItemExecResult {
                    payload: rejection,
                    clean_success: false,
                    deferred_log: None,
                    dag_stdout: None,
                };
            }
        };

        if !call.cancel.is_cancelled()
            && abort.as_ref().is_some_and(CancellationToken::is_cancelled)
        {
            drop(slot.permit);
            return fail_fast_not_started_result();
        }

        let extra_env = std::mem::take(&mut fg_opts.extra_env);
        let active = match self
            .launch_foreground_process(req, admitted, slot, &fg_opts, extra_env)
            .await
        {
            Ok(active) => active,
            Err(rejection) => {
                return BatchItemExecResult {
                    payload: rejection,
                    clean_success: false,
                    deferred_log: None,
                    dag_stdout: None,
                };
            }
        };

        let outcome = self
            .wait_foreground_outcome(req, admitted, &active, call, &fg_opts)
            .await;

        match outcome {
            ForegroundOutcome::Completed(snapshot) => {
                self.settle_foreground_completed(req, admitted, active, snapshot, &fg_opts)
                    .await
            }
            ForegroundOutcome::HandedOff { timed_out, .. }
                if fg_opts.one_shot
                    || !fg_opts.reachable_exits.job_wait
                    || self.shutdown.is_cancelled() =>
            {
                self.settle_aborted_handoff(req, admitted, active, &fg_opts, timed_out)
                    .await
            }
            ForegroundOutcome::HandedOff {
                timed_out,
                kill_failed,
            } => {
                self.settle_foreground_handoff(
                    req,
                    admitted,
                    active,
                    &fg_opts,
                    timed_out,
                    kill_failed,
                )
                .await
            }
        }
    }

    async fn launch_foreground_process(
        &self,
        req: &ExecuteRequest,
        admitted: &AdmittedLaunch,
        slot: AcquiredForegroundSlot,
        fg_opts: &ForegroundRunOpts,
        extra_env: Vec<(String, String)>,
    ) -> Result<ActiveForeground, Value> {
        ensure_server_job_attached();
        let launch_req = self.build_launch_request(req, admitted, fg_opts.one_shot, extra_env);
        let handle = match launch_with_interpreter(launch_req, false, req.native_args.clone()).await
        {
            Ok(h) => h,
            Err(err) => {
                drop(slot.permit);
                let out = ExecOutcome::launch_error(&admitted.audit_id, err).with_timing(
                    0,
                    slot.queued_ms,
                    admitted.requested_timeout_ms,
                );
                return Err(self.record_post_admit_failure(admitted, req, out, "error"));
            }
        };

        let handle_key = self.tracked_handles.register_in_flight(Arc::clone(&handle));

        let mut start_rec = base_exec_audit(admitted, req, "start");
        start_rec.pid = Some(handle.pid());
        spawn_session_audit(&self.audit_target, start_rec);

        let arm_ms = if fg_opts.one_shot || fg_opts.reachable_exits.job_wait {
            admitted.requested_timeout_ms
        } else {
            admitted.requested_timeout_ms.min(FOREGROUND_MS)
        };
        handle.arm_timeout(Duration::from_millis(arm_ms));

        Ok(ActiveForeground {
            permit: slot.permit,
            handle,
            handle_key,
            queued_ms: slot.queued_ms,
            waited_in_queue: slot.waited_in_queue,
            rem_after_dir: slot.rem_after_dir,
        })
    }

    async fn wait_foreground_outcome(
        &self,
        req: &ExecuteRequest,
        admitted: &AdmittedLaunch,
        active: &ActiveForeground,
        call: CallCtx<'_>,
        fg_opts: &ForegroundRunOpts,
    ) -> ForegroundOutcome {
        let (budget, hb) = if fg_opts.one_shot {
            (None, None)
        } else {
            let mcp_remaining =
                Duration::from_millis(FOREGROUND_MS).saturating_sub(admitted.call_start.elapsed());
            let mut wait_budget = if active.waited_in_queue {
                active.rem_after_dir
            } else {
                active
                    .rem_after_dir
                    .max(Duration::from_millis(
                        admitted.requested_timeout_ms.min(FOREGROUND_MS),
                    ))
                    .min(mcp_remaining)
            };
            if fg_opts.reachable_exits.job_wait
                && let Some(fms) = req.foreground_wait_ms
            {
                wait_budget = wait_budget.min(Duration::from_millis(fms));
            }
            if let Some(batch_dl) = admitted.batch_deadline {
                wait_budget = wait_budget.min(batch_dl.saturating_duration_since(Instant::now()));
            }
            (Some(wait_budget), call.heartbeat)
        };
        run_with_foreground_budget_abortable(
            &active.handle,
            budget,
            admitted.explicit_timeout,
            call.cancel,
            self.shutdown.clone(),
            hb,
            fg_opts.abort.clone(),
        )
        .await
    }

    async fn settle_foreground_completed(
        &self,
        req: &ExecuteRequest,
        admitted: &AdmittedLaunch,
        active: ActiveForeground,
        snapshot: ExitSnapshot,
        fg_opts: &ForegroundRunOpts,
    ) -> BatchItemExecResult {
        let ActiveForeground {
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

    async fn settle_foreground_handoff(
        &self,
        req: &ExecuteRequest,
        admitted: &AdmittedLaunch,
        active: ActiveForeground,
        fg_opts: &ForegroundRunOpts,
        timed_out: bool,
        kill_failed: bool,
    ) -> BatchItemExecResult {
        let ActiveForeground {
            permit,
            handle,
            handle_key,
            queued_ms,
            ..
        } = active;

        // Normal foreground handoff: transfer ownership of the SAME handle to JobRegistry
        // before removing from `in_flight_handles` or releasing the FIFO permit.
        let job_timeout = if handle.active_timeout_ms() > 0 {
            admitted.requested_timeout_ms
        } else {
            0
        };
        let job = self
            .jobs
            .register_job(build_job_registration(
                admitted,
                &req.command,
                &handle,
                JobMode::Foreground,
                job_timeout,
                queued_ms,
            ))
            .expect("JobMode::Foreground reuses its pre-launch slot and cannot fail admission");
        if let Some(policy) = req.options.verify_compact {
            job.set_default_verify_compact(policy);
        }

        let closed_during_handoff = self.tracked_handles.remove_in_flight(handle_key);
        drop(permit);
        if closed_during_handoff {
            let _ = handle.stop(KillReason::Shutdown, 0).await;
            if job.is_running() {
                let _ = tokio::time::timeout(
                    Duration::from_millis(EXIT_DRAIN_HARD_CAP_MS + KILL_GRACE_MS),
                    job.wait_finished(),
                )
                .await;
            }
            self.jobs.discard_job(&job.job_id);
            let out = ExecOutcome::server_closed(
                &admitted.audit_id,
                "The session closed while handing off the command. The process tree was stopped.",
            );
            return BatchItemExecResult {
                payload: self.record_post_admit_failure(admitted, req, out, "session-closed"),
                clean_success: false,
                deferred_log: None,
                dag_stdout: None,
            };
        }

        let mut ho_rec = base_exec_audit(admitted, req, "handoff");
        ho_rec.job_id = Some(job.job_id.clone());
        ho_rec.pid = Some(job.pid());
        spawn_session_audit(&self.audit_target, ho_rec);

        if kill_failed {
            let mut sf_rec = base_exec_audit(admitted, req, "stop-failed");
            sf_rec.status = Some("running".to_string());
            sf_rec.job_id = Some(job.job_id.clone());
            sf_rec.pid = Some(job.pid());
            sf_rec.reason = Some(
                "Process tree stop failed before handoff; process may still be running."
                    .to_string(),
            );
            spawn_session_audit(&self.audit_target, sf_rec);
        }

        let cancelled = !timed_out && !kill_failed;
        let payload = assemble_handoff_result(
            &handle,
            &job,
            admitted,
            req,
            fg_opts,
            cancelled,
            kill_failed,
        );
        BatchItemExecResult {
            payload,
            clean_success: false,
            deferred_log: None,
            dag_stdout: None,
        }
    }

    async fn settle_aborted_handoff(
        &self,
        req: &ExecuteRequest,
        admitted: &AdmittedLaunch,
        active: ActiveForeground,
        fg_opts: &ForegroundRunOpts,
        timed_out: bool,
    ) -> BatchItemExecResult {
        let ActiveForeground {
            permit,
            handle,
            handle_key,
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
        let _ = self.tracked_handles.remove_in_flight(handle_key);
        drop(permit);

        if let Some(snap) = handle.snapshot() {
            let dag_stdout = capture_dag_stdout_if_needed(&handle, &snap, req, fg_opts).await;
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
                "The command outlived its timeout and the tree kill could not be confirmed. Check the process by pid."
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
        spawn_session_audit(&self.audit_target, sf_rec);

        BatchItemExecResult {
            payload: out.into_value(),
            clean_success: false,
            deferred_log: None,
            dag_stdout: None,
        }
    }

    fn emit_foreground_finish_audit(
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::detect_bash;
    use crate::exec::{ExecOptions, LaunchRequest, Runtime};
    use crate::jobs::{
        AuditTarget, JobListRequest, JobRegistry, RegistryLimits, list_job_summaries,
    };
    use crate::session::admission::StaticWorkspaceProvider;
    use crate::session::service::ExecutionServiceConfig;
    use std::path::Path;

    async fn launch_sleep_handle(bash: &Path, cwd: &Path) -> Arc<ProcessHandle> {
        launch(LaunchRequest {
            runtime: Runtime::Bash,
            executable: bash.to_path_buf(),
            command: "sleep 15".to_string(),
            cwd: cwd.to_path_buf(),
            extra_env: Vec::new(),
            env: Vec::new(),
            stdin: None,
            login: false,
            options: ExecOptions::default(),
            spill_dir: None,
            stdout_tap: None,
            stderr_tap: None,
            reachable_exits: ReachableExits::all_mcp(),
        })
        .await
        .expect("launch bash sleep handle")
    }

    #[tokio::test]
    async fn tracked_handles_after_drain_for_close_rejects_new_in_flight_and_descendants() {
        let Ok(bash) = detect_bash(false, Duration::from_secs(3), CancellationToken::new()).await
        else {
            let _ = crate::shared::require_env_test(
                "tracked_handles_after_drain_for_close_rejects_new_in_flight_and_descendants: Git Bash unavailable",
            );
            return;
        };
        let cwd = std::env::temp_dir();
        let tracked = TrackedHandles::new();
        let shutdown = CancellationToken::new();

        // Pre-close: register + remove_in_flight returns false (`closed_during_handoff == false`).
        let h_open = launch_sleep_handle(&bash.path, &cwd).await;
        let k_open = tracked.register_in_flight(Arc::clone(&h_open));
        assert_eq!(tracked.in_flight_count(), 1);
        assert!(!tracked.remove_in_flight(k_open));
        assert_eq!(tracked.in_flight_count(), 0);
        let _ = h_open.stop(KillReason::Shutdown, 0).await;
        let _ = tokio::time::timeout(Duration::from_secs(5), h_open.wait_settled()).await;

        // Drain active handles during close.
        let h_drain = launch_sleep_handle(&bash.path, &cwd).await;
        let k_drain = tracked.register_in_flight(Arc::clone(&h_drain));
        let drained = tracked.drain_for_close();
        assert_eq!(drained.in_flight.len(), 1);
        assert_eq!(drained.in_flight[0].0, k_drain);
        assert_eq!(tracked.in_flight_count(), 0);
        let _ = h_drain.stop(KillReason::Shutdown, 0).await;
        let _ = tokio::time::timeout(Duration::from_secs(5), h_drain.wait_settled()).await;

        // Post-close: register_in_flight must not insert and must stop the handle immediately.
        let h_late = launch_sleep_handle(&bash.path, &cwd).await;
        let k_late = tracked.register_in_flight(Arc::clone(&h_late));
        assert_eq!(tracked.in_flight_count(), 0);
        let snap_late = tokio::time::timeout(Duration::from_secs(5), h_late.wait_settled())
            .await
            .expect("register_in_flight after close must stop the handle");
        assert_eq!(snap_late.killed_by, Some(KillReason::Shutdown));

        // Post-close: finish_in_flight with a live descendant must not insert and must stop it.
        let h_desc = launch_sleep_handle(&bash.path, &cwd).await;
        tracked.finish_in_flight(k_late, Some(Arc::clone(&h_desc)), &shutdown);
        assert!(tracked.lock().foreground_descendants.is_empty());
        let snap_desc = tokio::time::timeout(Duration::from_secs(5), h_desc.wait_settled())
            .await
            .expect("finish_in_flight descendant after close must stop the handle");
        assert_eq!(snap_desc.killed_by, Some(KillReason::Shutdown));

        // Post-close: remove_in_flight must report `closed_during_handoff == true`.
        assert!(tracked.remove_in_flight(k_late));
    }

    #[tokio::test]
    async fn settle_foreground_handoff_during_close_stops_process_discards_job_and_returns_server_closed()
     {
        let Ok(bash) = detect_bash(false, Duration::from_secs(3), CancellationToken::new()).await
        else {
            let _ = crate::shared::require_env_test(
                "settle_foreground_handoff_during_close_stops_process_discards_job_and_returns_server_closed: Git Bash unavailable",
            );
            return;
        };
        let cwd = std::env::temp_dir();
        let jobs = Arc::new(JobRegistry::with_limits(RegistryLimits {
            audit_target: AuditTarget::Disabled,
            ..RegistryLimits::default()
        }));
        let svc = ExecutionService::with_config(ExecutionServiceConfig {
            jobs,
            workspace: Arc::new(StaticWorkspaceProvider::new(cwd.clone())),
            audit_target: AuditTarget::Disabled,
            ..ExecutionServiceConfig::default()
        });

        let handle = launch_sleep_handle(&bash.path, &cwd).await;
        let handle_key = svc.tracked_handles.register_in_flight(Arc::clone(&handle));
        let permit = svc
            .semaphore
            .acquire(
                Instant::now() + Duration::from_secs(5),
                CancellationToken::new(),
                CancellationToken::new(),
            )
            .await
            .expect("acquire semaphore permit");

        // Simulate `ExecutionService::close()` racing right before `remove_in_flight` during handoff.
        let _ = svc.tracked_handles.drain_for_close();

        let admitted = AdmittedLaunch {
            runtime: Runtime::Bash,
            executable: bash.path.clone(),
            cwd: cwd.clone(),
            cwd_display: cwd.to_string_lossy().into_owned(),
            cwd_verified: true,
            env: Vec::new(),
            known_python_dir: None,
            warnings: Vec::new(),
            audit_id: "aud-handoff-close-race".to_string(),
            requested_timeout_ms: 5_000,
            explicit_timeout: true,
            foreground_budget_ms: 5_000,
            call_start: Instant::now(),
            batch_deadline: None,
        };
        let req = ExecuteRequest {
            command: "sleep 15".to_string(),
            ..ExecuteRequest::default()
        };
        let active = ActiveForeground {
            permit,
            handle: Arc::clone(&handle),
            handle_key,
            queued_ms: 0,
            waited_in_queue: false,
            rem_after_dir: Duration::from_secs(5),
        };
        let fg_opts = ForegroundRunOpts::default();

        let BatchItemExecResult {
            payload,
            clean_success,
            deferred_log: deferred,
            ..
        } = svc
            .settle_foreground_handoff(&req, &admitted, active, &fg_opts, true, false)
            .await;

        assert!(!clean_success);
        assert!(deferred.is_none());
        assert_eq!(payload["error_code"], "SERVER_CLOSED");
        assert_eq!(payload["still_running"], false);
        assert!(payload.get("job_id").is_none());

        let snap = tokio::time::timeout(Duration::from_secs(5), handle.wait_settled())
            .await
            .expect("handoff aborted by close must stop the underlying process");
        assert_eq!(snap.killed_by, Some(KillReason::Shutdown));

        // JobRegistry must contain zero residual jobs after discard.
        assert_eq!(svc.jobs().active_job_count(false), 0);
        assert_eq!(svc.jobs().running_total(), 0);
        let listed = list_job_summaries(svc.jobs(), &JobListRequest::default(), None);
        assert!(
            listed["jobs"].as_array().is_some_and(Vec::is_empty),
            "JobRegistry must retain no discarded handoff job: {listed}"
        );
    }

    #[tokio::test]
    async fn closed_during_handoff_waits_for_job_settlement_and_discards_without_ghost_records() {
        let Ok(bash) = detect_bash(false, Duration::from_secs(3), CancellationToken::new()).await
        else {
            let _ = crate::shared::require_env_test(
                "closed_during_handoff_waits_for_job_settlement_and_discards_without_ghost_records: Git Bash unavailable",
            );
            return;
        };
        let dir =
            std::env::temp_dir().join(format!("agyrs-fg-close-race-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let jobs = Arc::new(JobRegistry::with_limits(RegistryLimits {
            audit_target: AuditTarget::Disabled,
            ..RegistryLimits::default()
        }));
        let svc = ExecutionService::with_config(ExecutionServiceConfig {
            jobs,
            workspace: Arc::new(StaticWorkspaceProvider::new(dir.clone())),
            spill_dir: Some(dir.join("spill")),
            audit_target: AuditTarget::Disabled,
            ..ExecutionServiceConfig::default()
        });

        // Fast-exiting process settles concurrently with `close()` + handoff so completion hooks
        // must finish settling before `discard_job`, leaving zero ghost records or spill files.
        let handle = launch(LaunchRequest {
            runtime: Runtime::Bash,
            executable: bash.path.clone(),
            command: "echo fast-exit".to_string(),
            cwd: dir.clone(),
            extra_env: Vec::new(),
            env: Vec::new(),
            stdin: None,
            login: false,
            options: ExecOptions::default(),
            spill_dir: Some(dir.join("spill")),
            stdout_tap: None,
            stderr_tap: None,
            reachable_exits: ReachableExits::all_mcp(),
        })
        .await
        .expect("launch fast bash handle");
        let _ = tokio::time::timeout(Duration::from_secs(5), handle.wait_settled())
            .await
            .expect("fast command settles");

        let handle_key = svc.tracked_handles.register_in_flight(Arc::clone(&handle));
        let permit = svc
            .semaphore
            .acquire(
                Instant::now() + Duration::from_secs(5),
                CancellationToken::new(),
                CancellationToken::new(),
            )
            .await
            .expect("acquire permit");
        let _ = svc.tracked_handles.drain_for_close();

        let admitted = AdmittedLaunch {
            runtime: Runtime::Bash,
            executable: bash.path,
            cwd: dir.clone(),
            cwd_display: dir.to_string_lossy().into_owned(),
            cwd_verified: true,
            env: Vec::new(),
            known_python_dir: None,
            warnings: Vec::new(),
            audit_id: "aud-fast-close-race".to_string(),
            requested_timeout_ms: 5_000,
            explicit_timeout: true,
            foreground_budget_ms: 5_000,
            call_start: Instant::now(),
            batch_deadline: None,
        };
        let req = ExecuteRequest {
            command: "echo fast-exit".to_string(),
            ..ExecuteRequest::default()
        };
        let active = ActiveForeground {
            permit,
            handle: Arc::clone(&handle),
            handle_key,
            queued_ms: 0,
            waited_in_queue: false,
            rem_after_dir: Duration::from_secs(5),
        };
        let fg_opts = ForegroundRunOpts::default();

        let res = svc
            .settle_foreground_handoff(&req, &admitted, active, &fg_opts, false, false)
            .await;
        assert!(!res.clean_success);
        assert_eq!(res.payload["error_code"], "SERVER_CLOSED");

        tokio::time::sleep(Duration::from_millis(50)).await;
        let snap = svc.jobs().list_snapshot(true);
        assert!(snap.jobs.is_empty(), "ghost jobs left: {:?}", snap.jobs);
        assert!(snap.logs.is_empty(), "ghost logs left: {:?}", snap.logs);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
