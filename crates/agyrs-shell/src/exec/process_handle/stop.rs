//! Process-tree termination, graceful interrupt, WSL scope teardown,
//! and descendant liveness checks for [`ProcessHandle`].

use super::{KillReason, LifecycleState, ProcessHandle, StopResult};
use crate::shared::limits::{KILL_GRACE_MS, MAX_GRACEFUL_MS};
use crate::win32::{StopOutcome, query_process_names};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

struct StopInFlightGuard<'a> {
    tx: &'a watch::Sender<bool>,
}

impl Drop for StopInFlightGuard<'_> {
    fn drop(&mut self) {
        let _ = self.tx.send(false);
    }
}

enum RawTreeStop {
    Stopped(Option<&'static str>),
    AlreadyEmpty,
    Failed(String),
}

impl ProcessHandle {
    /// Returns `true` when managed descendants are confirmed still active inside the WSL
    /// systemd scope or Windows `CommandJob`.
    pub fn has_live_descendants(&self) -> bool {
        if let Some(ref wsl) = self.wsl {
            return wsl.has_live_wsl_members().unwrap_or(false);
        }
        if let Some(ref job) = self.job {
            return job.active_processes().is_ok_and(|count| count > 0);
        }
        false
    }

    /// Returns `true` while pipe drain must not give up on `idle_budget` (either a pipe reader
    /// thread has not started yet, or the Windows Job Object confirms zero live processes remain
    /// so the kernel has already closed the pipe write ends and EOF is guaranteed).
    pub(super) fn should_keep_draining(&self) -> bool {
        self.readers_pending
            .load(std::sync::atomic::Ordering::Acquire)
            > 0
            || self
                .job
                .as_ref()
                .is_some_and(|job| job.active_processes().is_ok_and(|count| count == 0))
    }

    /// Formats a bounded single-line summary of live processes inside this handle's Windows
    /// Job Object (up to 5 entries) to aid stall and handoff diagnosis.
    pub fn active_process_tree_summary(&self) -> Option<String> {
        const MAX_SHOWN: usize = 5;
        let mut pids: Vec<u32> = match self.job.as_ref() {
            Some(job) => match job.job_pids() {
                Ok(found) => found.into_iter().filter(|&pid| pid != 0).collect(),
                Err(_) if !self.is_exited() && self.pid != 0 => vec![self.pid],
                Err(_) => Vec::new(),
            },
            None if !self.is_exited() && self.pid != 0 => vec![self.pid],
            None => Vec::new(),
        };
        if pids.is_empty() {
            return None;
        }
        pids.sort_unstable();
        pids.dedup();
        let total = pids.len();
        let shown: Vec<u32> = pids.into_iter().take(MAX_SHOWN).collect();
        let labels: Vec<String> = query_process_names(&shown)
            .into_iter()
            .map(|(pid, name)| match name {
                Some(exe) if !exe.is_empty() => format!("{exe} ({pid})"),
                _ => format!("pid {pid}"),
            })
            .collect();
        let overflow = if total > MAX_SHOWN {
            format!(", +{} more", total - MAX_SHOWN)
        } else {
            String::new()
        };
        Some(format!(
            "Active processes ({total}): {}{overflow}",
            labels.join(", ")
        ))
    }

    pub fn is_kill_pending(&self) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.lifecycle != LifecycleState::Settled && st.kill_pending && !st.kill_failed
    }

    pub fn kill_failed(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .kill_failed
    }

    pub fn killed_by(&self) -> Option<KillReason> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .killed_by
    }

    pub fn stop_method(&self) -> Option<&'static str> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stop_method
    }

    pub fn subscribe_kill_failure(&self) -> watch::Receiver<u64> {
        self.kill_fail_rx.clone()
    }

    /// Synchronously prepare a stop attempt before spawning [`Self::stop`], clearing any prior
    /// `kill_failed` flag so callers waiting on this attempt cannot observe a stale failure.
    pub fn prepare_stop(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.lifecycle != LifecycleState::Settled {
            st.kill_queued += 1;
            st.kill_pending = true;
            st.kill_failed = false;
            st.lifecycle = LifecycleState::Killing;
        }
    }

    #[cfg(test)]
    pub fn simulate_kill_failure_for_test(&self) {
        let attempt = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.lifecycle == LifecycleState::Settled {
                return;
            }
            st.kill_attempt += 1;
            st.kill_queued = st.kill_queued.max(st.kill_attempt);
            st.kill_attempt
        };
        self.record_kill_failure(attempt);
    }

    fn record_kill_failure(&self, my_attempt: u64) {
        let attempt = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.lifecycle == LifecycleState::Settled || st.kill_queued > my_attempt {
                return;
            }
            st.kill_pending = false;
            st.kill_failed = !st.direct_exited || st.raw_exit_code != Some(0);
            st.lifecycle = if st.direct_exited {
                LifecycleState::Draining
            } else {
                LifecycleState::Running
            };
            st.kill_attempt
        };
        let _ = self.kill_fail_tx.send(attempt);
    }

    /// Stop the entire process tree (Windows `CommandJob` or WSL systemd scope).
    /// Serializes concurrent stop callers safely without holding any synchronous mutex across `.await`.
    pub async fn stop(self: &Arc<Self>, reason: KillReason, grace_ms: u64) -> StopResult {
        let _serial = self.stop_mutex.lock().await;

        let clamped_grace = grace_ms.min(MAX_GRACEFUL_MS);
        let (was_direct_exited, was_settled, prior_killed_by, prior_method, my_attempt) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let exited = st.direct_exited;
            let settled = st.lifecycle == LifecycleState::Settled;
            let prior_killed = st.killed_by;
            let prior_method = st.stop_method;
            let mut attempt = st.kill_attempt;
            if !settled {
                st.kill_attempt += 1;
                st.kill_queued = st.kill_queued.max(st.kill_attempt);
                st.kill_pending = true;
                st.kill_failed = false;
                st.lifecycle = LifecycleState::Killing;
                attempt = st.kill_attempt;
            }
            (exited, settled, prior_killed, prior_method, attempt)
        };

        // If already stopped cleanly and no unmanaged/residual tree check is needed, return quickly.
        if was_settled && prior_killed_by.is_some() && !self.has_live_descendants() {
            return StopResult {
                stopped: false,
                already_exited: true,
                method: prior_method,
                kill_failed: false,
                hint: None,
            };
        }

        let _ = self.stop_in_flight_tx.send(true);
        let in_flight_guard = StopInFlightGuard {
            tx: &self.stop_in_flight_tx,
        };

        let raw_outcome = if let Some(ref wsl) = self.wsl {
            // For session-bound scopes (no LAUNCH_GATE) on forced stop, terminate the Windows
            // `wsl.exe` wrapper first so it cannot register a late scope after `STATE` sees inactive.
            let mut host_stopped_early = false;
            if wsl.is_session_bound()
                && clamped_grace == 0
                && !was_direct_exited
                && self.job.is_some()
                && let RawTreeStop::Stopped(_) = self.stop_windows_job(0).await
            {
                host_stopped_early = true;
            }
            let mut wsl_res = wsl
                .stop_wsl_scope_with_exit(clamped_grace, was_direct_exited || host_stopped_early)
                .await;
            match wsl_res.confirmed {
                None => RawTreeStop::Failed(
                    "Could not verify that the WSL systemd user scope stopped completely."
                        .to_string(),
                ),
                Some(did_stop) if !self.is_exited() => {
                    // Ensure the Windows `wsl.exe` wrapper process itself is also torn down if still alive.
                    let host_res = if self.job.is_some() {
                        self.stop_windows_job(0).await
                    } else {
                        RawTreeStop::Failed(
                            "missing Windows Job Object for wsl.exe wrapper".to_string(),
                        )
                    };
                    // If a session-bound scope looked inactive while `wsl.exe` was still launching,
                    // re-verify and stop any scope that raced past `StartTransientUnit` before dying.
                    if wsl.is_session_bound()
                        && !did_stop
                        && !matches!(host_res, RawTreeStop::Failed(_))
                    {
                        wsl_res = wsl.stop_wsl_scope_with_exit(0, true).await;
                        if wsl_res.confirmed.is_none() {
                            return self.fail_stop_after_in_flight(
                                in_flight_guard,
                                "Could not verify that the WSL systemd user scope stopped completely."
                                    .to_string(),
                                my_attempt,
                            );
                        }
                    }
                    let effective_did_stop =
                        did_stop || host_stopped_early || wsl_res.confirmed == Some(true);
                    match host_res {
                        RawTreeStop::Failed(detail) if !self.is_exited() => {
                            RawTreeStop::Failed(format!(
                                "The WSL scope stopped, but terminating the Windows wsl.exe wrapper failed: {detail}"
                            ))
                        }
                        RawTreeStop::Stopped(_) => {
                            RawTreeStop::Stopped(wsl_res.method.or(Some("forced")))
                        }
                        _ if effective_did_stop => {
                            RawTreeStop::Stopped(wsl_res.method.or(Some("forced")))
                        }
                        _ => RawTreeStop::AlreadyEmpty,
                    }
                }
                Some(true) => RawTreeStop::Stopped(wsl_res.method),
                Some(false) if host_stopped_early => RawTreeStop::Stopped(Some("forced")),
                Some(false) => RawTreeStop::AlreadyEmpty,
            }
        } else if self.job.is_some() {
            self.stop_windows_job(clamped_grace).await
        } else if self.is_exited() {
            RawTreeStop::AlreadyEmpty
        } else {
            RawTreeStop::Failed(
                "Process was launched without a Windows Job Object and cannot be tree-stopped."
                    .to_string(),
            )
        };

        match raw_outcome {
            RawTreeStop::Stopped(method) => {
                if !was_direct_exited {
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if st.lifecycle != LifecycleState::Settled {
                        st.killed_by = Some(reason);
                        st.stop_method = method;
                        st.kill_failed = false;
                    }
                } else {
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.stop_method = method;
                }

                // Release in-flight gate so `on_direct_process_exit` can finish its drain and settle.
                drop(in_flight_guard);

                if !was_direct_exited {
                    let mut done_rx = self.done_rx.clone();
                    if done_rx.borrow().is_none() {
                        let _ = tokio::time::timeout(
                            Duration::from_millis(KILL_GRACE_MS),
                            done_rx.wait_for(|v| v.is_some()),
                        )
                        .await;
                    }
                    if !self.is_settled() {
                        self.finalize_settlement(None);
                    }
                }

                StopResult {
                    stopped: true,
                    already_exited: was_direct_exited,
                    method,
                    kill_failed: false,
                    hint: None,
                }
            }
            RawTreeStop::AlreadyEmpty => {
                {
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if st.kill_queued <= my_attempt {
                        st.kill_pending = false;
                        if st.lifecycle == LifecycleState::Killing {
                            st.lifecycle = if st.direct_exited {
                                LifecycleState::Draining
                            } else {
                                LifecycleState::Running
                            };
                        }
                    }
                }
                drop(in_flight_guard);

                if !self.is_exited() {
                    let mut done_rx = self.done_rx.clone();
                    let _ = tokio::time::timeout(
                        Duration::from_millis(KILL_GRACE_MS),
                        done_rx.wait_for(|v| v.is_some()),
                    )
                    .await;
                }

                if self.is_exited() || self.is_settled() {
                    StopResult {
                        stopped: false,
                        already_exited: true,
                        method: None,
                        kill_failed: false,
                        hint: None,
                    }
                } else {
                    self.record_kill_failure(my_attempt);
                    StopResult {
                        stopped: false,
                        already_exited: false,
                        method: None,
                        kill_failed: true,
                        hint: Some(
                            "The job object reported no active processes while the launcher handle had not exited."
                                .to_string(),
                        ),
                    }
                }
            }
            RawTreeStop::Failed(reason_msg) => {
                drop(in_flight_guard);
                self.record_kill_failure(my_attempt);
                StopResult {
                    stopped: false,
                    already_exited: self.is_exited(),
                    method: None,
                    kill_failed: true,
                    hint: Some(reason_msg),
                }
            }
        }
    }

    fn fail_stop_after_in_flight(
        &self,
        in_flight_guard: StopInFlightGuard<'_>,
        reason_msg: String,
        my_attempt: u64,
    ) -> StopResult {
        drop(in_flight_guard);
        self.record_kill_failure(my_attempt);
        StopResult {
            stopped: false,
            already_exited: self.is_exited(),
            method: None,
            kill_failed: true,
            hint: Some(reason_msg),
        }
    }

    async fn stop_windows_job(self: &Arc<Self>, grace_ms: u64) -> RawTreeStop {
        let h = Arc::clone(self);
        match tokio::task::spawn_blocking(move || {
            h.job
                .as_ref()
                .expect("checked job.is_some()")
                .graceful_stop(grace_ms)
        })
        .await
        {
            Ok(Ok(StopOutcome::Graceful)) => RawTreeStop::Stopped(Some("graceful")),
            Ok(Ok(StopOutcome::Forced)) => RawTreeStop::Stopped(Some("forced")),
            Ok(Ok(StopOutcome::AlreadyEmpty)) => RawTreeStop::AlreadyEmpty,
            Ok(Err(err)) => RawTreeStop::Failed(format!("Windows Job Object stop failed: {err}")),
            Err(join_err) => RawTreeStop::Failed(format!("stop worker panicked: {join_err}")),
        }
    }
}
