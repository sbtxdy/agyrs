//! Foreground execution pipeline (`exec`, `exec_batch` items, and one-shot CLI commands)
//! implemented on [`ExecutionService`]: process launch, foreground budget waiting, and
//! completion or handoff settlement.

#[cfg(test)]
#[path = "foreground/audit_tests.rs"]
mod audit_tests;
mod completion;

#[cfg(test)]
use crate::exec::launch;
use crate::exec::{
    ForegroundOutcome, KillReason, ProcessHandle, launch_with_interpreter,
    run_with_foreground_budget_abortable,
};
use crate::jobs::{JobMode, JobRegistrationOptions};
use crate::output::{CheckRequest, PendingCheck};
use crate::session::admission::{AdmittedLaunch, spawn_session_audit};
use crate::session::foreground_queue::AcquiredForegroundSlot;
use crate::session::foreground_result::{HandoffStatus, assemble_handoff_result};
use crate::session::outcomes::ExecOutcome;
use crate::session::semaphore::FifoPermit;
use crate::session::service::{
    BatchItemExecResult, CallCtx, ExecutionService, base_exec_audit, build_job_registration,
    ensure_server_job_attached, fail_fast_not_started_result,
};
use crate::session::validate::ExecuteRequest;
use crate::shared::limits::{EXIT_DRAIN_HARD_CAP_MS, FOREGROUND_MS, KILL_GRACE_MS};
use crate::shared::present::ShellWireBudget;
use crate::shared::tools::ReachableExits;
use parking_lot::{Mutex, MutexGuard};
use regex::Regex;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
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
    foreground_finished: Arc<Notify>,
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
            foreground_finished: Arc::new(Notify::new()),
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

    fn try_register(&self, handle: &Arc<ProcessHandle>) -> Option<u64> {
        let mut st = self.lock();
        if st.closed {
            return None;
        }
        let key = self.next_key.fetch_add(1, Ordering::Relaxed);
        st.in_flight.insert(key, Arc::clone(handle));
        Some(key)
    }

    pub(super) fn register_in_flight(&self, handle: Arc<ProcessHandle>) -> u64 {
        if let Some(key) = self.try_register(&handle) {
            return key;
        }
        spawn_shutdown_stop(handle);
        self.next_key.fetch_add(1, Ordering::Relaxed)
    }

    pub(super) fn remove_in_flight(&self, key: u64) -> bool {
        let mut st = self.lock();
        st.in_flight.remove(&key);
        st.closed
    }

    pub(super) async fn finish_in_flight(
        &self,
        key: u64,
        live_descendant: Option<Arc<ProcessHandle>>,
        shutdown: &CancellationToken,
    ) {
        self.foreground_finished.notify_waiters();
        let Some(handle) = live_descendant else {
            self.remove_in_flight(key);
            return;
        };
        let closed = {
            let mut st = self.lock();
            st.in_flight.remove(&key);
            if !st.closed {
                st.foreground_descendants.insert(key, Arc::clone(&handle));
            }
            st.closed
        };
        if closed {
            ExecutionService::stop_for_shutdown(&handle).await;
            return;
        }
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let inner = Arc::clone(&self.inner);
            let retry = Arc::clone(&self.foreground_finished);
            let shutdown = shutdown.clone();
            rt.spawn(async move {
                let wait = async {
                    loop {
                        // If Windows denies a wait, keep control and retry on session activity.
                        let mut next_completion = std::pin::pin!(retry.notified());
                        next_completion.as_mut().enable();
                        if handle.wait_for_descendants().await.is_ok() {
                            return;
                        }
                        next_completion.await;
                    }
                };
                tokio::select! {
                    biased;
                    () = shutdown.cancelled() => {}
                    () = wait => {
                        inner.lock().foreground_descendants.remove(&key);
                        retry.notify_waiters();
                    }
                }
            });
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
    pub(super) wire_budget: Option<ShellWireBudget>,
    pub(super) defer_screen_log: bool,
    pub(super) one_shot: bool,
    pub(super) reachable_exits: ReachableExits,
    pub(super) extra_env: Vec<(String, String)>,
    pub(super) abort: Option<CancellationToken>,
}

struct ActiveForeground {
    check: Option<PendingCheck>,
    lease: ForegroundLease,
    handle: Arc<ProcessHandle>,
    queued_ms: u64,
    waited_in_queue: bool,
    rem_after_dir: Duration,
}

/// A dropped caller must not abandon a spawn that is already running on a blocking thread.
/// Keep the close barrier until the handle has settled or transferred to the job registry.
struct ForegroundLease {
    service: Arc<ExecutionService>,
    resources: Option<(FifoPermit, tokio::sync::OwnedRwLockReadGuard<()>)>,
    handle_key: u64,
}

impl ForegroundLease {
    /// Release the FIFO concurrency permit immediately while keeping the shutdown launch
    /// barrier held until post-exit audit emission, job discard, or cleanup completes.
    pub(super) fn into_close_gate(mut self) -> Option<tokio::sync::OwnedRwLockReadGuard<()>> {
        self.resources.take().map(|(_permit, gate)| gate)
    }
}

impl Drop for ForegroundLease {
    fn drop(&mut self) {
        let key = self.handle_key;
        let tracked = &self.service.tracked_handles;
        let Some(handle) = tracked.lock().in_flight.get(&key).cloned() else {
            return;
        };
        let resources = self.resources.take();
        let service = Arc::clone(&self.service);
        tokio::spawn(async move {
            // Keep drainStatus and the FIFO in sync until the child has stopped.
            let _resources = resources;
            ExecutionService::stop_for_shutdown(&handle).await;
            service.tracked_handles.remove_in_flight(key);
        });
    }
}

impl ExecutionService {
    pub(super) async fn run_foreground(
        self: &Arc<Self>,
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
        let check = if fg_opts.batch_deadline.is_none()
            && let Some(backend) = self.output_compactor.as_deref().and_then(|c| c.checks())
        {
            backend
                .start(CheckRequest {
                    cwd: &admitted.cwd,
                    audit_id: &admitted.audit_id,
                    runtime: admitted.runtime.as_str(),
                    command: &req.command,
                    args: req.native_args.as_deref(),
                    stdin: req.stdin.as_deref(),
                    login: req.login,
                    record: req.verify_record,
                })
                .await
        } else {
            None
        };
        let launch = if call.cancel.is_cancelled() || self.shutdown.is_cancelled() {
            drop(slot.permit);
            let out = ExecOutcome::cancelled_before_start(&admitted.audit_id);
            Err(self.record_post_admit_failure(admitted, req, out, "cancelled"))
        } else {
            self.launch_foreground_process(req, admitted, slot, &fg_opts, extra_env)
                .await
        };
        let mut active = match launch {
            Ok(active) => active,
            Err(mut rejection) => {
                if let Some(check) = check {
                    rejection["verify_record"] = check.failed_to_start().await;
                }
                return BatchItemExecResult {
                    payload: rejection,
                    clean_success: false,
                    deferred_log: None,
                };
            }
        };

        active.check = check;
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
        self: &Arc<Self>,
        req: &ExecuteRequest,
        admitted: &AdmittedLaunch,
        slot: AcquiredForegroundSlot,
        fg_opts: &ForegroundRunOpts,
        extra_env: Vec<(String, String)>,
    ) -> Result<ActiveForeground, Value> {
        let gate = Arc::clone(&self.launches).read_owned().await;
        if self.shutdown.is_cancelled() {
            return Err(ExecOutcome::server_closed(
                &admitted.audit_id,
                "The server session ended before launch.",
            )
            .into_value());
        }
        ensure_server_job_attached();
        let launch_req = self.build_launch_request(req, admitted, fg_opts.one_shot, extra_env);
        let service = Arc::clone(self);
        let request = req.clone();
        let mut admission = admitted.clone();
        // Keep the per-exec lookup out of shared batch deadlines, including after handoff.
        admission.failure_hints.lookup_file_locks = admission.batch_deadline.is_none();
        if let Some(args) = req.native_args.as_deref() {
            admission
                .failure_hints
                .set_native_search(&admission.executable, args);
        }
        let launch = tokio::spawn(async move {
            let req = &request;
            let admitted = &admission;
            let native = req.native_args.clone().zip(admitted.native_target.clone());
            let process =
                launch_with_interpreter(launch_req, false, native, admitted.failure_hints);
            let handle = match process.await {
                Ok(h) => h,
                Err(err) => {
                    drop(slot.permit);
                    let out = ExecOutcome::launch_error(&admitted.audit_id, err).with_timing(
                        0,
                        slot.queued_ms,
                        admitted.requested_timeout_ms,
                    );
                    return Err(service.record_post_admit_failure(admitted, req, out, "error"));
                }
            };
            #[cfg(test)]
            if let Some((started, resume)) = service.before_foreground_registration.get() {
                started.send(handle.pid()).await.unwrap();
                resume.notified().await;
            }
            let Some(handle_key) = service.tracked_handles.try_register(&handle) else {
                Self::stop_for_shutdown(&handle).await;
                let out = ExecOutcome::server_closed(
                    &admitted.audit_id,
                    "The server session ended during foreground launch.",
                );
                return Err(service.record_post_admit_failure(
                    admitted,
                    req,
                    out,
                    "session-closed",
                ));
            };

            let mut start_rec = base_exec_audit(admitted, req, "start");
            start_rec.pid = Some(handle.pid());
            spawn_session_audit(&service.audit_target, start_rec);

            handle.arm_timeout(Duration::from_millis(admitted.requested_timeout_ms));

            Ok(ActiveForeground {
                check: None,
                lease: ForegroundLease {
                    service,
                    resources: Some((slot.permit, gate)),
                    handle_key,
                },
                handle,
                queued_ms: slot.queued_ms,
                waited_in_queue: slot.waited_in_queue,
                rem_after_dir: slot.rem_after_dir,
            })
        });
        launch.await.unwrap_or_else(|err| {
            Err(ExecOutcome::failure(
                crate::shared::error_code::ErrorCode::ExecFailed,
                format!("Foreground launch task failed: {err}"),
            )
            .with_audit_id(admitted.audit_id.clone())
            .into_value())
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

    async fn settle_foreground_handoff(
        &self,
        req: &ExecuteRequest,
        admitted: &AdmittedLaunch,
        active: ActiveForeground,
        fg_opts: &ForegroundRunOpts,
        wait_expired: bool,
        kill_failed: bool,
    ) -> BatchItemExecResult {
        let ActiveForeground {
            check,
            lease,
            handle,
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
        let receipt = check.as_ref().map(|check| check.receipt("pending"));
        let job = self
            .jobs
            .register_job_with_options(
                build_job_registration(
                    admitted,
                    &req.command,
                    &handle,
                    JobMode::Foreground,
                    job_timeout,
                    queued_ms,
                ),
                0,
                JobRegistrationOptions {
                    native_args: req.native_args.as_deref(),
                    login: req.login,
                    check,
                },
            )
            .expect("JobMode::Foreground reuses its pre-launch slot and cannot fail admission");
        if let Some(policy) = req.options.verify_compact {
            job.set_default_verify_compact(policy);
        }

        let closed_during_handoff = self.tracked_handles.remove_in_flight(lease.handle_key);
        let _close_gate = lease.into_close_gate();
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
            };
        }

        let mut ho_rec = base_exec_audit(admitted, req, "handoff");
        ho_rec.job_id = Some(job.job_id.clone());
        ho_rec.pid = Some(job.pid());
        // The runner reports foreground budget expiry separately from a process
        // timeout. Use that decision even if cancellation races with registration.
        let trigger = if kill_failed {
            crate::audit::STOP_FAILED
        } else if wait_expired {
            crate::audit::FOREGROUND_WAIT_ELAPSED
        } else {
            crate::audit::MCP_CANCELLED
        };
        ho_rec.reason = Some(trigger.to_owned());
        ho_rec.duration_ms = Some(handle.elapsed_ms());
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

        let payload = assemble_handoff_result(
            &handle,
            &job,
            admitted,
            req,
            fg_opts,
            HandoffStatus {
                cancelled: !wait_expired && !kill_failed,
                kill_failed,
                verify_record: receipt,
            },
        );
        BatchItemExecResult {
            payload,
            clean_success: false,
            deferred_log: None,
        }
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

    #[tokio::test]
    async fn no_match_hints_preserve_real_grep_job_and_batch_exit_codes() {
        use crate::session::{BatchCommandItem, BatchRequest};

        if detect_bash(false, Duration::from_secs(5), CancellationToken::new())
            .await
            .is_err()
        {
            let _ = crate::shared::require_env_test("no_match_hints: Git Bash unavailable");
            return;
        }
        let svc = ExecutionService::with_config(ExecutionServiceConfig {
            jobs: Arc::new(JobRegistry::with_limits(RegistryLimits {
                audit_target: AuditTarget::Disabled,
                ..Default::default()
            })),
            audit_target: AuditTarget::Disabled,
            workspace: Arc::new(StaticWorkspaceProvider::new(std::env::temp_dir())),
            ..Default::default()
        });
        let search = ExecuteRequest {
            command: "grep -q needle".into(),
            stdin: Some("haystack\n".into()),
            run_in_background: true,
            timeout_ms: Some(15_000),
            ..Default::default()
        };
        let started = svc
            .execute(search.clone(), CancellationToken::new(), None, None)
            .await
            .unwrap();
        let job = svc
            .jobs()
            .get_job(started["job_id"].as_str().unwrap())
            .unwrap();
        job.wait_finished().await;
        let state = job.state_snapshot();
        assert_eq!(state.exit_code, Some(1));
        assert!(state.hint.unwrap().contains("No matches."));
        let batch = svc
            .execute_batch(
                BatchRequest {
                    commands: vec![
                        BatchCommandItem {
                            command: search.command,
                            stdin: search.stdin,
                            ..Default::default()
                        },
                        BatchCommandItem {
                            command: "grep -q needle || exit 1".into(),
                            stdin: Some("haystack\n".into()),
                            ..Default::default()
                        },
                        BatchCommandItem {
                            command: "grep -iv haystack".into(),
                            stdin: Some("haystack\n".into()),
                            ..Default::default()
                        },
                    ],
                    fail_fast: Some(false),
                    ..Default::default()
                },
                CancellationToken::new(),
                None,
                None,
            )
            .await
            .unwrap();
        svc.close().await;
        assert_eq!(batch["failed"], 3, "{batch}");
        for index in 0..3 {
            let item = &batch["results"][index];
            assert_eq!(item["exit_code"], 1, "{item}");
            assert_eq!(
                item["hint"]
                    .as_str()
                    .is_some_and(|s| s.contains("No matches.")),
                index == 0,
                "{item}"
            );
        }
    }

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
    async fn foreground_descendants_retire_on_exit_and_remain_controllable_until_shutdown() {
        use crate::exec::ProcessHandleArgs;
        use crate::output::StreamEncoding;
        use crate::win32::SpawnSpec;

        let spec = SpawnSpec {
            executable: crate::env::system_tool(&["cmd.exe"]),
            args: Vec::new(),
            cwd: std::env::temp_dir(),
            env: Vec::new(),
            has_stdin: true,
            merge_stderr: true,
            use_job: true,
        };
        let findstr = crate::env::system_tool(&["findstr.exe"]);
        let command = format!(r#"start "" /b "{}" needle"#, findstr.display());
        for close_session in [false, true] {
            let tracked = TrackedHandles::new();
            let shutdown = CancellationToken::new();
            let mut spawned = spec.spawn_cmd_command(&command, false).unwrap();
            // Keep findstr alive after its parent settles, without relying on a timed sleep.
            let stdin = spawned.stdin.take().unwrap();
            let handle = ProcessHandle::from_spawned(ProcessHandleArgs {
                spawned,
                runtime: Runtime::Bash,
                cwd: spec.cwd.clone(),
                merge_stderr: true,
                stdout_encoding: StreamEncoding::Auto,
                stderr_encoding: StreamEncoding::Auto,
                strip_ansi: true,
                spill_dir: None,
                stdout_tap: None,
                stderr_tap: None,
                stdin_bytes: None,
                temp_script: None,
            })
            .unwrap();
            let key = tracked.register_in_flight(Arc::clone(&handle));
            let snap = tokio::time::timeout(Duration::from_secs(10), handle.wait_settled())
                .await
                .expect("cmd must settle before its child");
            assert_eq!(snap.exit_code, 0);
            assert_eq!(snap.killed_by, None);
            tracked
                .finish_in_flight(key, Some(Arc::clone(&handle)), &shutdown)
                .await;
            tokio::task::yield_now().await;
            assert!(tracked.lock().foreground_descendants.contains_key(&key));
            let tree = handle.active_process_tree_summary().unwrap().to_lowercase();
            assert!(
                tree.starts_with("active processes (1): findstr.exe ("),
                "{tree}"
            );
            if close_session {
                shutdown.cancel();
                tracked.close().await;
                tokio::time::timeout(Duration::from_secs(5), handle.wait_for_descendants())
                    .await
                    .expect("shutdown must terminate the child even with stdin open")
                    .unwrap();
            } else {
                let retired = tracked.foreground_finished.notified();
                drop(stdin);
                tokio::time::timeout(Duration::from_secs(5), retired)
                    .await
                    .expect("the final child exit must wake the tracker without another command");
            }
            assert!(tracked.lock().foreground_descendants.is_empty());
            assert!(!handle.has_live_descendants());
            assert_eq!(handle.active_process_tree_summary(), None);
        }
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
        tracked
            .finish_in_flight(k_late, Some(Arc::clone(&h_desc)), &shutdown)
            .await;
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
            native_target: None,
            executable: bash.path.clone(),
            cwd: cwd.clone(),
            cwd_display: cwd.to_string_lossy().into_owned(),
            cwd_verified: true,
            env: Vec::new(),
            failure_hints: Default::default(),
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
            check: None,
            lease: ForegroundLease {
                service: Arc::clone(&svc),
                resources: Some((permit, Arc::clone(&svc.launches).read_owned().await)),
                handle_key,
            },
            handle: Arc::clone(&handle),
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
            native_target: None,
            executable: bash.path,
            cwd: dir.clone(),
            cwd_display: dir.to_string_lossy().into_owned(),
            cwd_verified: true,
            env: Vec::new(),
            failure_hints: Default::default(),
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
            check: None,
            lease: ForegroundLease {
                service: Arc::clone(&svc),
                resources: Some((permit, Arc::clone(&svc.launches).read_owned().await)),
                handle_key,
            },
            handle: Arc::clone(&handle),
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
