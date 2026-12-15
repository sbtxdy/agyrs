//! Blue-green reload transitions, worker crash recovery, and supervisor shutdown.

use super::control::{ControlCommand, ReloadOutcome, StatusOutcome};
use super::protocol::{SwappedWorker, compute_tools_digest, handshake_and_probe_worker};
use super::proxy::{ActiveWorker, ProxyCtx, ProxyState, ReloadPlan, SwapInFlight};
use super::worker::{WorkerIo, schedule_shutdown, spawn_worker_reader};
use serde_json::{Map, Value, json};
use std::io;
use std::sync::Arc;
use tokio::time::{Duration, Instant};

pub(super) const DRAIN_QUEUE_TIMEOUT: Duration = Duration::from_secs(10);
const DRAIN_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const TOOLS_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
pub(super) const DEFER_RECHECK_INTERVAL: Duration = Duration::from_secs(2);
const CRASH_WINDOW: Duration = Duration::from_secs(10);
const MAX_CRASHES_IN_WINDOW: usize = 3;
const MAX_RECOVERY_ATTEMPTS: usize = 3;
const RECOVERY_TIMEOUT: Duration = Duration::from_secs(15);

// A candidate only completes recovery once it has taken the queued requests. Move
// this budget back from the handshake task so a broken handoff cannot restart it.
pub(super) struct RecoveryBudget {
    deadline: Instant,
    attempts: usize,
}

impl RecoveryBudget {
    fn new(deadline: Instant) -> Self {
        Self {
            deadline,
            attempts: 0,
        }
    }

    async fn finish_handoff(&self, handoff: impl Future<Output = bool>) -> bool {
        Instant::now() < self.deadline
            && matches!(
                tokio::time::timeout_at(self.deadline, handoff).await,
                Ok(true)
            )
    }
}

pub(super) type SwapResult = Result<(SwappedWorker, Option<RecoveryBudget>), String>;

async fn recover_worker<T, F: Future<Output = Result<T, String>>>(
    mut handshake: impl FnMut() -> F,
    budget: &mut RecoveryBudget,
) -> Result<T, String> {
    let deadline = budget.deadline;
    let attempts = async {
        loop {
            if Instant::now() >= deadline {
                return Err("worker recovery exceeded its total deadline".to_owned());
            }
            if budget.attempts >= MAX_RECOVERY_ATTEMPTS {
                return Err(format!(
                    "worker recovery failed {} times: queued handoff failed",
                    budget.attempts
                ));
            }
            budget.attempts += 1;
            match handshake().await {
                Ok(worker) => return Ok(worker),
                Err(error) => {
                    if budget.attempts >= MAX_RECOVERY_ATTEMPTS {
                        return Err(format!(
                            "worker recovery failed {} times: {error}",
                            budget.attempts
                        ));
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        }
    };
    tokio::time::timeout_at(deadline, attempts)
        .await
        .map_err(|_| "worker recovery exceeded its total deadline".to_owned())?
}

impl ProxyCtx {
    fn attach_worker(&mut self, worker: WorkerIo) {
        self.fingerprints.abort_all();
        self.next_gen = self.next_gen.wrapping_add(1);
        let reader_task = spawn_worker_reader(self.next_gen, worker.stdout, self.worker_tx.clone());
        let old = std::mem::replace(
            &mut self.active,
            ActiveWorker {
                generation: self.next_gen,
                stdin: Some(worker.stdin),
                pid: worker.pid,
                sha256: worker.sha256,
                file_stamp: worker.file_stamp,
                shutdown: Some(worker.shutdown),
                reader_task: Some(reader_task),
            },
        );
        old.retire(&mut self.teardown_tasks);

        if self.outbound_worker_reqs.len() > 256 {
            let cur_gen = self.active.generation;
            self.outbound_worker_reqs.retain(|_, (g, _)| *g == cur_gen);
        }
        self.active_exited_during_swap = false;
        self.ipc_pause_requested = worker.ipc_starts_paused;
    }

    async fn publish_active_worker(
        &mut self,
        new_tools_digest: Option<[u8; 32]>,
    ) -> io::Result<()> {
        self.last_active_jobs = Some(0);
        self.last_has_checkpoints = false;
        self.state = ProxyState::Running;
        if let Some(ref ctrl) = self.control {
            ctrl.update_worker(self.active.pid, self.active.sha256.clone())
                .await;
        }

        if self.bootstrap.init_request.is_some()
            && let (Some(old_d), Some(new_d)) = (self.bootstrap.tools_digest, new_tools_digest)
            && old_d != new_d
        {
            let notif = json!({
                "jsonrpc": "2.0",
                "method": "notifications/tools/list_changed",
            });
            self.send_to_host(notif.to_string())?;
        }
        if new_tools_digest.is_some() {
            self.bootstrap.tools_digest = new_tools_digest;
        }
        Ok(())
    }

    pub(super) async fn enable_active_ipc(&mut self) -> io::Result<()> {
        if self.host_input_closed.is_cancelled() {
            // A worker activated solely to drain the last queued stdio frames must
            // never acquire new IPC work on behalf of a disconnected host.
            return Ok(());
        }
        self.set_ipc_paused(false).await
    }

    async fn set_ipc_paused(&mut self, paused: bool) -> io::Result<()> {
        if self.ipc_pause_requested != paused {
            let notification = json!({
                "jsonrpc": "2.0", "method": agyrs_core::mcp_proto::WORKER_IPC_PAUSE,
                "params": { "paused": paused },
            });
            self.send_to_active_worker(notification.to_string()).await?;
            self.ipc_pause_requested = paused;
        }
        Ok(())
    }

    async fn start_drain_probe(&mut self, plan: ReloadPlan) -> io::Result<()> {
        let probe_id = self.next_sup_id("drain");
        let req = json!({ "jsonrpc": "2.0", "id": probe_id, "method": "agyrs/drainStatus", "params": {} });
        if let Err(err) = self.send_to_active_worker(req.to_string()).await {
            self.fail_reload(plan, format!("failed to send drain probe to worker: {err}"));
            return self.recover_unexpected_worker_exit().await;
        }
        self.state = ProxyState::ProbingDrain {
            probe_id,
            deadline: Instant::now() + DRAIN_PROBE_TIMEOUT,
            plan,
        };
        Ok(())
    }

    pub(super) async fn initiate_reload(&mut self, plan: ReloadPlan) -> io::Result<()> {
        if self.in_flight_client_reqs.is_empty() {
            self.start_drain_probe(plan).await
        } else {
            self.state = ProxyState::Draining {
                deadline: plan.started_at + DRAIN_QUEUE_TIMEOUT,
                plan,
            };
            Ok(())
        }
    }

    fn spawn_swap_task(&mut self, plan: ReloadPlan, mut recovery: Option<RecoveryBudget>) {
        let spawner = Arc::clone(&self.spawner);
        let init = self.bootstrap.init_request.clone();
        let initialized_sent = self.bootstrap.initialized_sent;
        let restore_roots = self.cached_restore_roots();
        self.state = if recovery.is_some() {
            ProxyState::Recovering
        } else {
            ProxyState::Swapping
        };
        let handshake = move || {
            handshake_and_probe_worker(
                Arc::clone(&spawner),
                init.clone(),
                initialized_sent,
                restore_roots.clone(),
            )
        };
        let task = tokio::spawn(async move {
            let swapped = match &mut recovery {
                Some(budget) => recover_worker(handshake, budget).await?,
                None => handshake().await?,
            };
            Ok((swapped, recovery))
        });
        self.swap_in_flight = Some(SwapInFlight {
            plan,
            old_worker_pid: self.active.pid,
            had_checkpoints: self.last_has_checkpoints,
            task,
        });
    }

    fn fail_reload(&mut self, plan: ReloadPlan, error: impl Into<String>) {
        let outcome = ReloadOutcome::failed(
            self.active.pid,
            self.in_flight_client_reqs.len() as u64,
            plan.elapsed_ms(),
            error,
        );
        self.reply_reload_waiters(plan.waiters, outcome);
        self.state = ProxyState::Running;
    }

    async fn resume_active(&mut self) -> io::Result<()> {
        if self.active_exited_during_swap || self.enable_active_ipc().await.is_err() {
            return self.recover_unexpected_worker_exit().await;
        }
        self.flush_queued_to_active().await
    }

    async fn defer_reload(&mut self, plan: ReloadPlan, foreground: u64) -> io::Result<()> {
        let outcome = ReloadOutcome::deferred(
            self.active.pid,
            self.last_active_jobs.unwrap_or(0),
            foreground,
            plan.elapsed_ms(),
        );
        if self.enable_active_ipc().await.is_err() || !self.try_flush_queued_to_active().await {
            self.fail_reload(
                plan,
                "worker exited unexpectedly while flushing deferred requests",
            );
            return self.recover_unexpected_worker_exit().await;
        }
        self.reply_reload_waiters(plan.waiters, outcome);
        self.state = ProxyState::ReloadDeferred {
            expected_sha256: plan.expected_sha256,
            next_probe_at: Instant::now() + DEFER_RECHECK_INTERVAL,
        };
        Ok(())
    }

    async fn complete_drain_probe(&mut self, outcome: Result<Value, Value>) -> io::Result<()> {
        let ProxyState::ProbingDrain { plan, .. } =
            std::mem::replace(&mut self.state, ProxyState::Running)
        else {
            return Ok(());
        };
        let ipc_paused = outcome
            .as_ref()
            .ok()
            .and_then(|val| val.get("ipc_paused"))
            .and_then(Value::as_bool);
        let status = outcome.and_then(|val| self.record_drain_status(&val));
        let (jobs, foreground, in_flight, has_checkpoints) = match status {
            Ok(status) => status,
            Err(err)
                if !self.ipc_pause_requested
                    && err.get("code").and_then(Value::as_i64) == Some(-32601) =>
            {
                (0, 0, 0, false)
            }
            Err(err) => {
                self.fail_reload(plan, format!("worker drain probe failed: {err}"));
                return self.resume_active().await;
            }
        };
        self.last_active_jobs = Some(jobs);
        self.last_has_checkpoints = has_checkpoints;
        let foreground = foreground
            .max(in_flight)
            .max(self.in_flight_client_reqs.len() as u64);
        if jobs > 0 || foreground > 0 {
            return self.defer_reload(plan, foreground).await;
        }
        // A worker with IPC advertises its gate. Pause only after the cheap busy probe,
        // then take a fresh snapshot in stream order, including late registrations.
        if self.ipc_pause_requested && ipc_paused != Some(true) {
            self.fail_reload(plan, "worker failed to confirm IPC pause");
            return self.resume_active().await;
        }
        if !self.ipc_pause_requested && ipc_paused.is_some() {
            if let Err(err) = self.set_ipc_paused(true).await {
                self.fail_reload(plan, format!("failed to pause worker IPC: {err}"));
                return self.recover_unexpected_worker_exit().await;
            }
            return self.start_drain_probe(plan).await;
        }
        if self.bootstrap.init_request.is_some() && self.bootstrap.tools_digest.is_none() {
            let probe_id = self.next_sup_id("w1tools");
            let req =
                json!({ "jsonrpc": "2.0", "id": probe_id, "method": "tools/list", "params": {} });
            if self.send_to_active_worker(req.to_string()).await.is_ok() {
                self.state = ProxyState::ProbingW1Tools {
                    probe_id,
                    deadline: Instant::now() + TOOLS_PROBE_TIMEOUT,
                    plan,
                };
                return Ok(());
            }
            self.active_exited_during_swap = true;
        }
        self.spawn_swap_task(plan, None);
        Ok(())
    }

    pub(super) async fn handle_swap_finished(
        &mut self,
        res: Result<SwapResult, tokio::task::JoinError>,
    ) -> io::Result<()> {
        let Some(swap) = self.swap_in_flight.take() else {
            return Ok(());
        };
        let elapsed_ms = swap.plan.elapsed_ms();
        let result = res.unwrap_or_else(|err| {
            #[cfg(test)]
            if err.is_panic() {
                std::panic::resume_unwind(err.into_panic());
            }
            Err(format!("swap task failed: {err}"))
        });
        let (swapped, recovery) = match result {
            Ok((candidate, budget)) if swap.plan.accepts(candidate.worker.sha256.as_deref()) => {
                (candidate, budget)
            }
            Ok((candidate, _)) => {
                let worker = candidate.worker;
                let reason = format!(
                    "replacement SHA-256 {} did not match requested build",
                    worker.sha256.as_deref().unwrap_or("unknown")
                );
                drop(worker.stdin);
                schedule_shutdown(&mut self.teardown_tasks, worker.pid, worker.shutdown);
                self.fail_reload(swap.plan, &reason);
                self.fail_followup_reloads(self.active.pid, elapsed_ms, &reason);
                return self.resume_active().await;
            }
            Err(error) => {
                let recovering = matches!(self.state, ProxyState::Recovering);
                self.fail_reload(swap.plan, &error);
                self.fail_followup_reloads(self.active.pid, elapsed_ms, &error);
                if recovering {
                    self.fail_unforwarded_requests()?;
                    return Err(io::Error::other(error));
                }
                return self.resume_active().await;
            }
        };
        self.attach_worker(swapped.worker);
        if let Some(budget) = recovery {
            // Preserve the original deadline even if stdin blocks after a successful
            // handshake. Do not publish success to waiting reloads until handoff ends.
            let handoff = async {
                self.try_flush_queued_to_active().await && self.enable_active_ipc().await.is_ok()
            };
            if !budget.finish_handoff(handoff).await {
                return self.restart_worker(budget).await;
            }
        } else if let Err(err) = self.enable_active_ipc().await {
            self.fail_reload(
                swap.plan,
                format!("replacement IPC activation failed: {err}"),
            );
            return self.recover_unexpected_worker_exit().await;
        }
        self.publish_active_worker(swapped.tools_digest).await?;
        let outcome = ReloadOutcome {
            ok: true,
            status: "reloaded",
            pid: std::process::id(),
            old_worker_pid: swap.old_worker_pid,
            new_worker_pid: Some(self.active.pid),
            requested_sha: None,
            active_sha: None,
            active_jobs: 0,
            running_foreground: 0,
            checkpoints_reset: swap.had_checkpoints,
            elapsed_ms,
            error: None,
        };
        self.reply_reload_waiters(swap.plan.waiters, outcome.clone());
        self.process_followup_reloads(&outcome).await?;
        if !self.state.is_queuing() {
            self.flush_queued_to_active().await?;
        }
        Ok(())
    }

    pub(super) async fn handle_internal_worker_reply(
        &mut self,
        id_str: &str,
        obj: &Map<String, Value>,
    ) -> io::Result<()> {
        let result_or_err = if let Some(res) = obj.get("result") {
            Ok(res.clone())
        } else {
            Err(obj.get("error").cloned().unwrap_or(Value::Null))
        };

        if let ProxyState::ProbingDrain { ref probe_id, .. } = self.state
            && probe_id == id_str
        {
            return self.complete_drain_probe(result_or_err).await;
        }

        if let ProxyState::ProbingW1Tools { ref probe_id, .. } = self.state
            && probe_id == id_str
        {
            let prev = std::mem::replace(&mut self.state, ProxyState::Running);
            if let ProxyState::ProbingW1Tools { plan, .. } = prev {
                if let Ok(res) = result_or_err
                    && let Some(digest) = compute_tools_digest(res.get("tools"))
                {
                    self.bootstrap.tools_digest = Some(digest);
                }
                self.spawn_swap_task(plan, None);
            }
        }
        Ok(())
    }

    pub(super) async fn handle_state_deadline(&mut self) -> io::Result<()> {
        let prev = std::mem::replace(&mut self.state, ProxyState::Running);
        match prev {
            ProxyState::CheckingHash { plan, .. } => {
                self.initiate_reload(plan).await?;
            }
            ProxyState::Draining { plan, .. } => {
                self.defer_reload(plan, self.in_flight_client_reqs.len() as u64)
                    .await?;
            }
            ProxyState::ProbingDrain { plan, .. } => {
                self.fail_reload(plan, "drainStatus probe timed out after 2s");
                self.resume_active().await?;
            }
            ProxyState::ProbingW1Tools { plan, .. } => {
                self.spawn_swap_task(plan, None);
            }
            ProxyState::ReloadDeferred {
                expected_sha256, ..
            } => {
                if self.in_flight_client_reqs.is_empty() {
                    self.start_drain_probe(ReloadPlan::new(expected_sha256, Vec::new()))
                        .await?;
                } else {
                    self.state = ProxyState::ReloadDeferred {
                        expected_sha256,
                        next_probe_at: Instant::now() + DEFER_RECHECK_INTERVAL,
                    };
                }
            }
            other => {
                self.state = other;
            }
        }
        Ok(())
    }

    pub(super) async fn handle_control_command(&mut self, cmd: ControlCommand) -> io::Result<()> {
        match cmd {
            ControlCommand::Status(req) => {
                let _ = req.reply.send(StatusOutcome {
                    ok: true,
                    pid: std::process::id(),
                    state: self.state.as_str(),
                    worker_pid: self.active.pid,
                    worker_sha256: self.active.sha256.clone(),
                    active_jobs: self.last_active_jobs,
                    running_foreground: Some(self.in_flight_client_reqs.len() as u64),
                    reload_pending: !matches!(self.state, ProxyState::Running),
                    #[cfg(test)]
                    output_capacity: self.host_writer.capacity(),
                    #[cfg(test)]
                    queued_frames: self.pending_host_queue.len(),
                });
            }
            ControlCommand::Reload(req) => match &mut self.state {
                ProxyState::Running => {
                    let check_sha = !req.force && req.expected_sha256.is_some();
                    if check_sha && req.matches(self.active.sha256.as_deref()) {
                        self.reply_unchanged(req);
                    } else if check_sha
                        && self.active.sha256.is_none()
                        && !self.fingerprints.is_empty()
                    {
                        // An early sync can arrive before the startup hash. Keep forwarding
                        // normal traffic and let only these reload callers wait for it.
                        self.state = ProxyState::CheckingHash {
                            plan: ReloadPlan::new(req.expected_sha256.clone(), vec![req]),
                            deadline: Instant::now() + DRAIN_PROBE_TIMEOUT,
                        };
                    } else {
                        let plan = ReloadPlan::new(req.expected_sha256.clone(), vec![req]);
                        self.initiate_reload(plan).await?;
                    }
                }
                ProxyState::ReloadDeferred {
                    expected_sha256, ..
                } => {
                    let check_sha = !req.force && req.expected_sha256.is_some();
                    if check_sha && req.matches(self.active.sha256.as_deref()) {
                        self.reply_unchanged(req);
                    } else {
                        let merged_sha = if req.force && req.expected_sha256.is_none() {
                            None
                        } else {
                            req.expected_sha256
                                .clone()
                                .or_else(|| expected_sha256.clone())
                        };
                        let plan = ReloadPlan::new(merged_sha, vec![req]);
                        self.initiate_reload(plan).await?;
                    }
                }
                ProxyState::CheckingHash { plan, .. }
                | ProxyState::Draining { plan, .. }
                | ProxyState::ProbingDrain { plan, .. }
                | ProxyState::ProbingW1Tools { plan, .. } => {
                    plan.push(req);
                }
                ProxyState::Swapping | ProxyState::Recovering => {
                    self.followup_reloads.push(req);
                }
            },
        }
        Ok(())
    }

    fn reply_unchanged(&self, req: super::control::ReloadRequest) {
        let outcome = ReloadOutcome {
            ok: true,
            status: "unchanged",
            pid: std::process::id(),
            old_worker_pid: self.active.pid,
            new_worker_pid: Some(self.active.pid),
            requested_sha: None,
            active_sha: None,
            active_jobs: 0,
            running_foreground: self.in_flight_client_reqs.len() as u64,
            checkpoints_reset: false,
            elapsed_ms: 0,
            error: None,
        };
        req.complete(outcome, self.active.sha256.as_deref());
    }

    pub(super) async fn resolve_hash_check(&mut self) -> io::Result<()> {
        let ProxyState::CheckingHash { mut plan, .. } =
            std::mem::replace(&mut self.state, ProxyState::Running)
        else {
            return Ok(());
        };
        plan.expected_sha256 = None;
        for req in std::mem::take(&mut plan.waiters) {
            if !req.force
                && req.expected_sha256.is_some()
                && req.matches(self.active.sha256.as_deref())
            {
                self.reply_unchanged(req);
            } else {
                plan.push(req);
            }
        }
        if !plan.waiters.is_empty() {
            self.initiate_reload(plan).await?;
        }
        Ok(())
    }

    pub(super) async fn recover_unexpected_worker_exit(&mut self) -> io::Result<()> {
        self.restart_worker(RecoveryBudget::new(Instant::now() + RECOVERY_TIMEOUT))
            .await
    }

    async fn restart_worker(&mut self, budget: RecoveryBudget) -> io::Result<()> {
        let crashed_pid = self.active.pid;
        self.fail_in_flight_requests_to_host()?;

        let prev_state = std::mem::replace(&mut self.state, ProxyState::Running);
        if let ProxyState::CheckingHash { plan, .. }
        | ProxyState::Draining { plan, .. }
        | ProxyState::ProbingDrain { plan, .. }
        | ProxyState::ProbingW1Tools { plan, .. } = prev_state
        {
            self.fail_reload(plan, "worker exited unexpectedly before reload completed");
        }
        self.fail_followup_reloads(
            crashed_pid,
            0,
            "worker exited unexpectedly before reload completed",
        );

        // Only a previously live worker counts against the sliding crash window.
        // Failed handoffs are consecutive attempts within the same recovery.
        if budget.attempts == 0 {
            let now = Instant::now();
            self.crash_times
                .retain(|t| now.saturating_duration_since(*t) <= CRASH_WINDOW);
            self.crash_times.push_back(now);
        }
        if self.crash_times.len() >= MAX_CRASHES_IN_WINDOW {
            self.fail_unforwarded_requests()?;
            return Err(io::Error::other(
                "agyrs worker crashed 3 times within 10s; aborting supervisor",
            ));
        }
        if let Some(reader) = self.active.reader_task.take() {
            reader.abort();
        }
        self.active.close_input(&mut self.teardown_tasks);
        self.spawn_swap_task(ReloadPlan::new(None, Vec::new()), Some(budget));
        Ok(())
    }

    pub(super) async fn maybe_advance_idle_reload(&mut self) -> io::Result<()> {
        if !self.in_flight_client_reqs.is_empty() {
            return Ok(());
        }
        match std::mem::replace(&mut self.state, ProxyState::Running) {
            ProxyState::Draining { plan, .. } => {
                self.start_drain_probe(plan).await?;
            }
            ProxyState::ReloadDeferred {
                expected_sha256, ..
            } => {
                self.start_drain_probe(ReloadPlan::new(expected_sha256, Vec::new()))
                    .await?;
            }
            other => self.state = other,
        }
        Ok(())
    }

    async fn process_followup_reloads(&mut self, latest: &ReloadOutcome) -> io::Result<()> {
        let followups = std::mem::take(&mut self.followup_reloads);
        if followups.is_empty() {
            return Ok(());
        }
        let mut remaining = ReloadPlan::new(None, Vec::new());
        for req in followups {
            if !req.force && req.matches(self.active.sha256.as_deref()) {
                req.complete(latest.clone(), self.active.sha256.as_deref());
            } else {
                remaining.push(req);
            }
        }
        if !remaining.waiters.is_empty() {
            self.initiate_reload(remaining).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_stalled_handoff_expires_the_original_recovery_deadline() {
        let mut budget = RecoveryBudget::new(Instant::now() + Duration::from_millis(100));
        recover_worker(|| std::future::ready(Ok(())), &mut budget)
            .await
            .unwrap();
        let stalled = budget.finish_handoff(std::future::pending());
        assert!(
            !tokio::time::timeout(Duration::from_secs(1), stalled)
                .await
                .expect("handoff deadline")
        );
        let error = recover_worker(|| std::future::ready(Ok(())), &mut budget)
            .await
            .unwrap_err();
        assert!(error.contains("deadline"), "{error}");
        assert_eq!(budget.attempts, 1);
    }

    #[tokio::test]
    async fn recovery_stops_at_the_consecutive_failure_limit_or_total_deadline() {
        let mut attempts = 0;
        let failures = recover_worker(
            || {
                attempts += 1;
                std::future::ready(Err::<(), _>("handshake refused".to_string()))
            },
            &mut RecoveryBudget::new(Instant::now() + Duration::from_secs(5)),
        )
        .await
        .unwrap_err();
        assert_eq!(attempts, 3);
        assert!(failures.contains("handshake refused"), "{failures}");

        // A handshaking child may never finish. The outer deadline must interrupt it
        // without waiting for either its own timeout or a new iteration of the loop.
        let mut budget = RecoveryBudget::new(Instant::now() + Duration::from_millis(30));
        let stalled = recover_worker(std::future::pending::<Result<(), String>>, &mut budget);
        let error = tokio::time::timeout(Duration::from_secs(1), stalled)
            .await
            .expect("total deadline")
            .unwrap_err();
        assert!(error.contains("deadline"), "{error}");
    }
}
