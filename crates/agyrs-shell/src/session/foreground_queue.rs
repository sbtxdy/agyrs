//! Foreground FIFO queue admission, post-queue working directory re-verification, and
//! pre-launch budget/capacity checks implemented on [`ExecutionService`].

use crate::exec::{Heartbeat, PreflightError, check_windows_cwd};
use crate::session::admission::{
    AdmittedLaunch, StopCause, elapsed_ms_since, posix_system_dir_hint, preflight_timeout_hint,
    run_cancellable,
};
use crate::session::outcomes::ExecOutcome;
use crate::session::semaphore::{AcquireError, FifoPermit};
use crate::session::service::ExecutionService;
use crate::session::validate::ExecuteRequest;
use crate::shared::error_code::ErrorCode;
use crate::shared::limits::{HEARTBEAT_MS, MAX_CONCURRENCY, QUEUE_FLOOR_MS};
use crate::shared::tools::ReachableExits;
use serde_json::Value;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

pub(super) struct AcquiredForegroundSlot {
    pub(super) permit: FifoPermit,
    pub(super) queued_ms: u64,
    pub(super) waited_in_queue: bool,
    pub(super) rem_after_dir: Duration,
}

impl ExecutionService {
    pub(super) async fn acquire_foreground_slot(
        &self,
        req: &ExecuteRequest,
        admitted: &AdmittedLaunch,
        cancel: &CancellationToken,
        heartbeat: Option<&dyn Heartbeat>,
        one_shot: bool,
        reachable_exits: ReachableExits,
    ) -> Result<AcquiredForegroundSlot, Value> {
        if let Some(hb) = heartbeat {
            hb.beat("queued", None);
        }

        let call_deadline =
            admitted.call_start + Duration::from_millis(admitted.foreground_budget_ms);
        let gate_enter = Instant::now();

        // Check admission budget before acquiring the gate so an already-exhausted preflight
        // attributes to `preflight-timeout` rather than the concurrency gate.
        if !one_shot
            && call_deadline.saturating_duration_since(gate_enter)
                <= Duration::from_millis(QUEUE_FLOOR_MS)
        {
            let out = ExecOutcome::queue_timeout(
                &admitted.audit_id,
                elapsed_ms_since(admitted.call_start),
                0,
                admitted.requested_timeout_ms,
                &admitted.warnings,
                "Preflight checks left too little time to start the command. Verify the working directory and runtime are ready, then retry.",
            );
            return Err(self.record_post_admit_failure(admitted, req, out, "preflight-timeout"));
        }

        let acquire_deadline = if one_shot {
            admitted.call_start + Duration::from_millis(admitted.requested_timeout_ms)
        } else {
            call_deadline
        };

        let acquire =
            self.semaphore
                .acquire(acquire_deadline, cancel.clone(), self.shutdown.clone());
        let acquired = if let Some(hb) = heartbeat {
            // Recreating the acquire future on a tick would lose this request's FIFO position.
            tokio::pin!(acquire);
            loop {
                tokio::select! {
                    biased;
                    result = &mut acquire => break result,
                    () = tokio::time::sleep(Duration::from_millis(HEARTBEAT_MS)) => {
                        hb.beat("queued", None);
                    }
                }
            }
        } else {
            acquire.await
        };
        let permit = match acquired {
            Ok(p) => p,
            Err(AcquireError::Closed) => {
                let queued_ms = elapsed_ms_since(gate_enter);
                let elapsed = elapsed_ms_since(admitted.call_start);
                let out = ExecOutcome::server_closed(
                    &admitted.audit_id,
                    "The server session ended while this command was queued.",
                )
                .with_timing(elapsed.max(queued_ms), queued_ms, 0);
                return Err(self.record_post_admit_failure(admitted, req, out, "session-closed"));
            }
            Err(AcquireError::Cancelled) => {
                let queued_ms = elapsed_ms_since(gate_enter);
                let elapsed = elapsed_ms_since(admitted.call_start);
                let out = ExecOutcome::failure(
                    ErrorCode::ExecCancelled,
                    "The request was cancelled before a foreground slot was available. The command was not started.",
                )
                .with_audit_id(&admitted.audit_id)
                .with_timing(elapsed.max(queued_ms), queued_ms, 0);
                return Err(self.record_post_admit_failure(admitted, req, out, "queue-cancelled"));
            }
            Err(AcquireError::Timeout) => {
                let queued_ms = elapsed_ms_since(gate_enter);
                let elapsed = elapsed_ms_since(admitted.call_start);
                let out = queue_timeout_outcome(admitted, queued_ms, elapsed, reachable_exits);
                return Err(self.record_post_admit_failure(admitted, req, out, "queue-timeout"));
            }
        };

        let queued_ms = permit.queued_ms();
        let waited_in_queue = queued_ms >= 50;
        let avail = acquire_deadline.saturating_duration_since(Instant::now());

        // Post-queue working directory check: verify unverified CWDs (e.g. explicit or cached
        // roots) and re-check verified CWDs if the call waited in the FIFO queue.
        let dir_elapsed_ms = if !admitted.cwd_verified || queued_ms > 0 {
            let dir_start = Instant::now();
            if let Some(rejection) = self
                .recheck_directory_after_queue(req, admitted, avail, queued_ms, cancel)
                .await
            {
                drop(permit);
                return Err(rejection);
            }
            elapsed_ms_since(dir_start)
        } else {
            if self.shutdown.is_cancelled() {
                drop(permit);
                let out = ExecOutcome::server_closed(
                    &admitted.audit_id,
                    "The server session ended before this command could start.",
                );
                return Err(self.record_post_admit_failure(admitted, req, out, "session-closed"));
            }
            if cancel.is_cancelled() {
                drop(permit);
                let out = ExecOutcome::cancelled_before_start(&admitted.audit_id);
                return Err(self.record_post_admit_failure(
                    admitted,
                    req,
                    out,
                    "preflight-cancelled",
                ));
            }
            0
        };

        let rem_after_dir = acquire_deadline.saturating_duration_since(Instant::now());
        if !one_shot && rem_after_dir <= Duration::from_millis(QUEUE_FLOOR_MS) {
            drop(permit);
            let elapsed = elapsed_ms_since(admitted.call_start);
            if queued_ms == 0 || dir_elapsed_ms >= queued_ms {
                let out = preflight_timeout_outcome(admitted, elapsed, queued_ms);
                return Err(self.record_post_admit_failure(
                    admitted,
                    req,
                    out,
                    "preflight-timeout",
                ));
            }
            let out = queue_timeout_outcome(admitted, queued_ms, elapsed, reachable_exits);
            return Err(self.record_post_admit_failure(admitted, req, out, "queue-timeout"));
        }

        if let Some(full) = self.capacity_failure(&admitted.audit_id, false) {
            drop(permit);
            return Err(self.record_post_admit_failure(admitted, req, full, "not-accepted"));
        }

        Ok(AcquiredForegroundSlot {
            permit,
            queued_ms,
            waited_in_queue,
            rem_after_dir,
        })
    }

    async fn recheck_directory_after_queue(
        &self,
        req: &ExecuteRequest,
        admitted: &AdmittedLaunch,
        budget: Duration,
        queued_ms: u64,
        cancel: &CancellationToken,
    ) -> Option<Value> {
        let res = run_cancellable(cancel, &self.shutdown, |tok| {
            check_windows_cwd(&admitted.cwd, budget, tok)
        })
        .await;
        match res {
            Ok(Ok(_)) => None,
            Err(StopCause::Closed) => {
                let out = ExecOutcome::server_closed(
                    &admitted.audit_id,
                    "The server session ended before this command could start.",
                );
                Some(self.record_post_admit_failure(admitted, req, out, "session-closed"))
            }
            Err(StopCause::Cancelled) | Ok(Err(PreflightError::Cancelled)) => {
                let out = ExecOutcome::cancelled_before_start(&admitted.audit_id);
                Some(self.record_post_admit_failure(admitted, req, out, "preflight-cancelled"))
            }
            Ok(Err(PreflightError::Timeout)) => {
                let out = preflight_timeout_outcome(
                    admitted,
                    elapsed_ms_since(admitted.call_start),
                    queued_ms,
                );
                Some(self.record_post_admit_failure(admitted, req, out, "preflight-timeout"))
            }
            Ok(Err(PreflightError::InvalidCwd { cwd, message, hint })) => {
                let eff_hint = posix_system_dir_hint(req.cwd.as_deref()).unwrap_or(&hint);
                let mut out = ExecOutcome::invalid_cwd(&admitted.audit_id, cwd, message, eff_hint);
                out.queued_ms = queued_ms;
                Some(self.record_post_admit_failure(admitted, req, out, "error"))
            }
        }
    }
}

fn preflight_timeout_outcome(
    admitted: &AdmittedLaunch,
    elapsed_ms: u64,
    queued_ms: u64,
) -> ExecOutcome {
    ExecOutcome::queue_timeout(
        &admitted.audit_id,
        elapsed_ms,
        queued_ms,
        admitted.requested_timeout_ms,
        &admitted.warnings,
        preflight_timeout_hint(admitted.foreground_budget_ms, false),
    )
}

fn queue_timeout_outcome(
    admitted: &AdmittedLaunch,
    queued_ms: u64,
    elapsed_ms: u64,
    reachable_exits: ReachableExits,
) -> ExecOutcome {
    let tail = if reachable_exits.job_start {
        "Start it with job_start, or wait for a slot to free up."
    } else {
        "Retry when a slot is available."
    };
    let hint = format!(
        "The concurrency gate ({MAX_CONCURRENCY} at a time) held this call for {queued_ms}ms. Too little foreground time remained to start it. {tail}"
    );
    ExecOutcome::queue_timeout(
        &admitted.audit_id,
        elapsed_ms,
        queued_ms,
        admitted.requested_timeout_ms,
        &admitted.warnings,
        hint,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::Runtime;
    use crate::jobs::{AuditTarget, JobRegistry, RegistryLimits};
    use crate::session::semaphore::FifoSemaphore;
    use crate::session::service::ExecutionServiceConfig;
    use serde_json::json;
    use std::path::PathBuf;
    use std::sync::Arc;
    use uuid::Uuid;

    fn test_service(limit: usize) -> Arc<ExecutionService> {
        let jobs = Arc::new(JobRegistry::with_limits(RegistryLimits {
            audit_target: AuditTarget::Disabled,
            ..RegistryLimits::default()
        }));
        ExecutionService::with_config(ExecutionServiceConfig {
            jobs,
            semaphore: Arc::new(FifoSemaphore::new(limit)),
            audit_target: AuditTarget::Disabled,
            ..ExecutionServiceConfig::default()
        })
    }

    fn test_admitted(cwd: PathBuf, cwd_verified: bool) -> AdmittedLaunch {
        let cwd_display = cwd.to_string_lossy().into_owned();
        AdmittedLaunch {
            runtime: Runtime::Bash,
            native_target: None,
            executable: PathBuf::from("bash.exe"),
            cwd,
            cwd_display,
            cwd_verified,
            env: Vec::new(),
            failure_hints: Default::default(),
            known_python_dir: None,
            warnings: Vec::new(),
            audit_id: "aud-fg-queue-test".to_string(),
            requested_timeout_ms: 5_000,
            explicit_timeout: true,
            foreground_budget_ms: 5_000,
            call_start: Instant::now(),
            batch_deadline: None,
        }
    }

    #[tokio::test]
    async fn queued_heartbeat_preserves_fifo_position() {
        use parking_lot::Mutex;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct ReleaseOnHeartbeat {
            beats: AtomicUsize,
            held: Mutex<Option<FifoPermit>>,
        }

        impl Heartbeat for ReleaseOnHeartbeat {
            fn beat(&self, phase: &str, _: Option<&str>) {
                assert_eq!(phase, "queued");
                // Release the only slot on the first periodic beat after the initial report.
                if self.beats.fetch_add(1, Ordering::Relaxed) == 1 {
                    self.held.lock().take();
                }
            }

            fn finish(&self, _: &str, _: Option<&str>) {
                panic!("queued beats must respect the progress throttle");
            }
        }

        let svc = test_service(1);
        let cancel = CancellationToken::new();
        let req = ExecuteRequest::default();
        let mut admitted = test_admitted(std::env::temp_dir(), true);
        admitted.foreground_budget_ms = 3 * HEARTBEAT_MS;
        let deadline = admitted.call_start + Duration::from_millis(admitted.foreground_budget_ms);
        let gate = svc.semaphore();
        let held = gate
            .acquire(deadline, cancel.clone(), svc.shutdown_token())
            .await
            .unwrap();
        let hb = ReleaseOnHeartbeat {
            beats: AtomicUsize::new(0),
            held: Mutex::new(Some(held)),
        };
        let first = svc.acquire_foreground_slot(
            &req,
            &admitted,
            &cancel,
            Some(&hb),
            false,
            ReachableExits::all_mcp(),
        );
        let second = gate.acquire(deadline, cancel.clone(), svc.shutdown_token());
        tokio::select! {
            biased;
            result = first => assert!(result.unwrap().waited_in_queue),
            _ = second => panic!("a heartbeat lost the first request's queue position"),
        }
        assert_eq!(hb.beats.load(Ordering::Relaxed), 2);
        assert_eq!(gate.active(), 0);
        svc.close().await;
    }

    #[tokio::test]
    async fn acquire_foreground_slot_skips_recheck_only_when_verified_and_unqueued() {
        let svc = test_service(1);
        let missing = std::env::temp_dir().join(format!("gbm-fg-missing-{}", Uuid::new_v4()));
        let req = ExecuteRequest {
            command: "echo ok".to_string(),
            ..ExecuteRequest::default()
        };

        // 1. Freshly verified CWD + unqueued fast path skips post-queue stat.
        let verified = test_admitted(missing.clone(), true);
        let slot = svc
            .acquire_foreground_slot(
                &req,
                &verified,
                &CancellationToken::new(),
                None,
                false,
                ReachableExits::all_mcp(),
            )
            .await
            .expect("verified unqueued call should skip redundant stat");
        assert_eq!(slot.queued_ms, 0);
        drop(slot);

        // 2. Unverified CWD still checks and rejects missing directory with INVALID_CWD.
        let unverified = test_admitted(missing.clone(), false);
        let err_unverified = svc
            .acquire_foreground_slot(
                &req,
                &unverified,
                &CancellationToken::new(),
                None,
                false,
                ReachableExits::all_mcp(),
            )
            .await
            .err()
            .expect("unverified missing cwd must fail with INVALID_CWD");
        assert_eq!(err_unverified["error_code"], json!("INVALID_CWD"));

        // 3. Verified CWD that waited in queue (`queued_ms > 0`) MUST re-check and reject.
        let held = svc
            .semaphore()
            .acquire(
                Instant::now() + Duration::from_secs(5),
                CancellationToken::new(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let release = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            drop(held);
        });
        let queued_verified = test_admitted(missing, true);
        let err_queued = svc
            .acquire_foreground_slot(
                &req,
                &queued_verified,
                &CancellationToken::new(),
                None,
                false,
                ReachableExits::all_mcp(),
            )
            .await
            .err()
            .expect("queued call must re-check directory even when cwd_verified is true");
        release.await.unwrap();
        assert_eq!(err_queued["error_code"], json!("INVALID_CWD"));
        assert!(err_queued["queued_ms"].as_u64().is_some_and(|ms| ms > 0));

        svc.close().await;
    }
}
