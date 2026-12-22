//! Process-tree termination, graceful interrupt,
//! and descendant liveness checks for [`ProcessHandle`].

use super::{KillReason, LifecycleState, ProcessHandle, StopResult};
use crate::shared::limits::{KILL_GRACE_MS, MAX_GRACEFUL_MS};
use crate::win32::{
    CommandJob, StopOutcome, is_pid_alive, is_transient_console_host_name, query_process_names,
};
use std::io;
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::sync::{Notify, watch};
use tokio::time::Instant;

/// Keep tree termination and publication serial. A waiter wakes the current
/// blocking worker when its own grace expires, including immediate stops.
#[derive(Default)]
pub(super) struct StopGate {
    serial: tokio::sync::Mutex<()>,
    urgent: parking_lot::Mutex<Weak<KillReason>>,
    wake: parking_lot::Condvar,
}

impl StopGate {
    async fn enter(
        &self,
        reason: KillReason,
        deadline: Instant,
    ) -> tokio::sync::MutexGuard<'_, ()> {
        if let Ok(guard) = self.serial.try_lock() {
            return guard;
        }

        // Borrow the same lock future across the timeout to keep our queue position.
        let mut lock = std::pin::pin!(self.serial.lock());
        if deadline > Instant::now()
            && let Ok(guard) = tokio::time::timeout_at(deadline, &mut lock).await
        {
            return guard;
        }

        // Preserve the first urgent cause. A cancelled waiter must not leave
        // an escalation armed for a later retry.
        let request = {
            let mut urgent = self.urgent.lock();
            urgent.upgrade().unwrap_or_else(|| {
                let request = Arc::new(reason);
                *urgent = Arc::downgrade(&request);
                self.wake.notify_one();
                request
            })
        };
        let guard = lock.await;
        drop(request);
        guard
    }

    fn wait_for_force(&self, delay: Duration) -> Option<KillReason> {
        let mut urgent = self.urgent.lock();
        if urgent.strong_count() == 0 && !delay.is_zero() {
            self.wake.wait_for(&mut urgent, delay);
        }
        urgent.upgrade().map(|reason| *reason)
    }
}

struct StopInFlightGuard<'a> {
    tx: &'a watch::Sender<bool>,
}

impl Drop for StopInFlightGuard<'_> {
    fn drop(&mut self) {
        let _ = self.tx.send(false);
    }
}

enum RawTreeStop {
    Stopped(Option<&'static str>, KillReason),
    AlreadyEmpty,
    Failed(String),
}

fn is_live_command_process((pid, name): &(u32, Option<String>)) -> bool {
    !name.as_deref().is_some_and(is_transient_console_host_name) && is_pid_alive(*pid)
}

fn first_live_member(job: &CommandJob) -> io::Result<Option<u32>> {
    let pids = job.job_pids()?;
    // A liveness probe can stop at the first real process even for a large build tree.
    Ok(pids
        .chunks(16)
        .flat_map(query_process_names)
        .find(is_live_command_process)
        .map(|(pid, _)| pid))
}

fn summarize_processes(mut processes: Vec<(u32, Option<String>)>) -> Option<String> {
    const MAX_SHOWN: usize = 5;
    processes.retain(is_live_command_process);
    let total = processes.len();
    if total == 0 {
        return None;
    }
    let labels: Vec<String> = processes
        .into_iter()
        .take(MAX_SHOWN)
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

impl ProcessHandle {
    /// Retain the unknown state when checking whether an evicted job can be discarded.
    pub(crate) fn probe_live_descendants(&self) -> Option<bool> {
        let job = self.command_job()?;
        let active = job.active_processes().ok();
        if active == Some(0) {
            return Some(false);
        }
        match first_live_member(job) {
            Ok(member) => Some(member.is_some()),
            Err(_) => active.map(|count| count > 0),
        }
    }

    /// Includes the direct child while running, but excludes Windows console hosts.
    pub fn has_live_descendants(&self) -> bool {
        self.probe_live_descendants() == Some(true)
    }

    /// The direct child has settled and released its IOCP watch. One registered wait
    /// suffices: the tree cannot empty until this member exits. Re-enumerate then to
    /// include descendants it spawned after the previous snapshot.
    pub(crate) async fn wait_for_descendants(&self) -> io::Result<()> {
        let Some(job) = self.command_job() else {
            return Ok(());
        };
        let exited = Arc::new(Notify::new());
        while let Some(pid) = first_live_member(job)? {
            let wake = Arc::clone(&exited);
            if let Some(_watch) = job.watch_member_exit(pid, move || wake.notify_one())? {
                // notify_one retains a permit even if the member already exited at registration.
                exited.notified().await;
            }
        }
        Ok(())
    }

    /// Returns `true` while pipe drain must not give up on `idle_budget` (an IOCP pipe reader
    /// has not armed yet, an offloaded blocking push is still in flight, or the Windows Job Object
    /// confirms zero live processes remain so the kernel has closed write ends and EOF is guaranteed).
    pub(super) fn should_keep_draining(&self) -> bool {
        self.readers_pending
            .load(std::sync::atomic::Ordering::Acquire)
            > 0
            || self
                .blocking_pushes_in_flight
                .load(std::sync::atomic::Ordering::Acquire)
                > 0
            || self
                .job_active_zero
                .load(std::sync::atomic::Ordering::Acquire)
            || self
                .job
                .as_ref()
                .is_some_and(|job| job.active_processes().is_ok_and(|count| count == 0))
    }

    /// Waits boundedly after `release_iocp_registrations()` for all stream EOFs and any already
    /// dequeued offloaded `spawn_blocking` chunk pushes to finish before `finalize_settlement`.
    pub(super) async fn wait_for_cancelled_streams_and_pushes(&self, timeout: Duration) {
        let settled = || {
            self.streams_remaining
                .load(std::sync::atomic::Ordering::Acquire)
                == 0
                && self
                    .blocking_pushes_in_flight
                    .load(std::sync::atomic::Ordering::Acquire)
                    == 0
        };
        if settled() {
            return;
        }
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let mut streams_notified = std::pin::pin!(self.streams_done_notify.notified());
            streams_notified.as_mut().enable();
            let mut pushes_notified = std::pin::pin!(self.blocking_pushes_done.notified());
            pushes_notified.as_mut().enable();
            if settled() {
                return;
            }
            if tokio::time::Instant::now() >= deadline {
                return;
            }
            let _ = tokio::time::timeout_at(deadline, async {
                tokio::select! {
                    () = &mut streams_notified => {}
                    () = &mut pushes_notified => {}
                }
            })
            .await;
        }
    }

    /// Formats a bounded single-line summary of live processes inside this handle's Windows
    /// Job Object (up to 5 entries) to aid stall and handoff diagnosis.
    pub fn active_process_tree_summary(&self) -> Option<String> {
        let mut pids: Vec<u32> = match self.job.as_ref() {
            Some(job) => match job.job_pids() {
                Ok(found) => found,
                Err(_) if !self.is_exited() && self.pid != 0 => vec![self.pid],
                Err(_) => Vec::new(),
            },
            None if !self.is_exited() && self.pid != 0 => vec![self.pid],
            None => Vec::new(),
        };
        pids.sort_unstable();
        pids.dedup();
        summarize_processes(query_process_names(&pids))
    }

    pub fn is_kill_pending(&self) -> bool {
        let st = self.state.lock();
        st.lifecycle != LifecycleState::Settled && st.kill_pending && !st.kill_failed
    }

    pub fn kill_failed(&self) -> bool {
        self.state.lock().kill_failed
    }

    pub fn killed_by(&self) -> Option<KillReason> {
        self.state.lock().killed_by
    }

    pub fn stop_method(&self) -> Option<&'static str> {
        self.state.lock().stop_method
    }

    pub fn subscribe_kill_failure(&self) -> watch::Receiver<u64> {
        self.kill_fail_rx.clone()
    }

    /// Synchronously prepare a stop attempt before spawning [`Self::stop`], clearing any prior
    /// `kill_failed` flag so callers waiting on this attempt cannot observe a stale failure.
    pub fn prepare_stop(&self) {
        let mut st = self.state.lock();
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
            let mut st = self.state.lock();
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
            let mut st = self.state.lock();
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

    /// Stop the entire process tree (Windows `CommandJob`).
    /// Serializes concurrent stop callers safely without holding any synchronous mutex across `.await`.
    pub async fn stop(self: &Arc<Self>, reason: KillReason, grace_ms: u64) -> StopResult {
        let deadline = Instant::now() + Duration::from_millis(grace_ms.min(MAX_GRACEFUL_MS));
        let _serial = self.stop_gate.enter(reason, deadline).await;
        let (was_direct_exited, was_settled, prior_killed_by, prior_method, my_attempt) = {
            let mut st = self.state.lock();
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

        let raw_outcome = if self.job.is_some() {
            self.stop_windows_job(reason, deadline).await
        } else if self.is_exited() {
            RawTreeStop::AlreadyEmpty
        } else {
            RawTreeStop::Failed(
                "Process was launched without a Windows Job Object and cannot be tree-stopped."
                    .to_string(),
            )
        };

        match raw_outcome {
            RawTreeStop::Stopped(method, reason) => {
                if !was_direct_exited {
                    let mut st = self.state.lock();
                    if st.lifecycle != LifecycleState::Settled {
                        st.killed_by = Some(reason);
                        st.stop_method = method;
                        st.kill_failed = false;
                    }
                } else {
                    let mut st = self.state.lock();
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
                        self.release_iocp_registrations();
                        self.wait_for_cancelled_streams_and_pushes(Duration::from_millis(500))
                            .await;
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
                    let mut st = self.state.lock();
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

    async fn stop_windows_job(
        self: &Arc<Self>,
        reason: KillReason,
        deadline: Instant,
    ) -> RawTreeStop {
        let h = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let job = h.job.as_ref().expect("checked job.is_some()");
            // A retry only gets the time left after queuing, rounded up to whole milliseconds.
            let remaining = deadline.saturating_duration_since(Instant::now());
            let grace_ms = remaining.as_nanos().div_ceil(1_000_000) as u64;
            let mut forced_by = reason;
            let result = job.graceful_stop_with_wait(grace_ms, |delay| {
                if let Some(urgent) = h.stop_gate.wait_for_force(delay) {
                    forced_by = urgent;
                    return true;
                }
                false
            });
            match result {
                Ok(StopOutcome::Graceful) => RawTreeStop::Stopped(Some("graceful"), reason),
                Ok(StopOutcome::Forced) => RawTreeStop::Stopped(Some("forced"), forced_by),
                Ok(StopOutcome::AlreadyEmpty) => RawTreeStop::AlreadyEmpty,
                Err(err) => RawTreeStop::Failed(format!("Windows Job Object stop failed: {err}")),
            }
        })
        .await
        .unwrap_or_else(|err| RawTreeStop::Failed(format!("stop worker panicked: {err}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn urgent_waiters_preserve_the_first_reason_and_disarm_on_cancellation() {
        let gate = StopGate::default();
        let now = Instant::now();
        let _held = gate
            .enter(KillReason::Kill, now + Duration::from_millis(500))
            .await;
        {
            let mut first = std::pin::pin!(gate.enter(KillReason::Timeout, now));
            let mut second = std::pin::pin!(gate.enter(KillReason::Shutdown, now));
            tokio::select! {
                biased;
                _ = &mut first => panic!("concurrent stop entered"),
                _ = &mut second => panic!("concurrent stop entered"),
                () = std::future::ready(()) => {}
            }
            assert_eq!(
                gate.wait_for_force(Duration::ZERO),
                Some(KillReason::Timeout)
            );
        }
        assert_eq!(gate.wait_for_force(Duration::ZERO), None);
    }

    #[test]
    fn console_hosts_and_dead_pids_are_excluded_before_counting_or_limiting_the_tree() {
        let pid = std::process::id();
        let hosts = vec![
            (pid, Some("ConHost.EXE".into())),
            (pid, Some("OPENCONSOLE.exe".into())),
            (0, None),
        ];
        assert!(hosts.iter().all(|item| !is_live_command_process(item)));
        assert_eq!(summarize_processes(hosts.clone()), None);

        let mut mixed = hosts;
        mixed.push((pid, None));
        mixed.extend((1..=5).map(|i| (pid, Some(format!("tool{i}.exe")))));
        let summary = summarize_processes(mixed).unwrap();
        assert_eq!(
            summary,
            format!(
                "Active processes (6): pid {pid}, tool1.exe ({pid}), tool2.exe ({pid}), tool3.exe ({pid}), tool4.exe ({pid}), +1 more"
            )
        );
    }
}
