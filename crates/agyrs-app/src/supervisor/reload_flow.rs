//! Blue-green reload transitions, worker crash recovery, and supervisor shutdown.

use super::control::{ControlCommand, ReloadOutcome, StatusOutcome};
use super::protocol::{SwappedWorker, compute_tools_digest, handshake_and_probe_worker};
use super::proxy::{ActiveWorker, ProxyCtx, ProxyState, SwapInFlight, reply_reload_waiters};
use super::worker::{WorkerIo, spawn_worker_reader};
use serde_json::{Map, Value, json};
use std::io;
use std::sync::Arc;
use tokio::io::AsyncWrite;
use tokio::sync::oneshot;
use tokio::time::{Duration, Instant};

pub(super) const DRAIN_QUEUE_TIMEOUT: Duration = Duration::from_secs(10);
const DRAIN_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const TOOLS_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
pub(super) const DEFER_RECHECK_INTERVAL: Duration = Duration::from_secs(2);
const CRASH_WINDOW: Duration = Duration::from_secs(10);
const MAX_CRASHES_IN_WINDOW: usize = 3;

impl<W: AsyncWrite + Unpin> ProxyCtx<W> {
    pub(super) async fn activate_worker(
        &mut self,
        worker: WorkerIo,
        new_tools_digest: Option<[u8; 32]>,
    ) -> io::Result<()> {
        let old_tools_digest = self.bootstrap.tools_digest;
        let new_pid = worker.pid;
        let new_sha = worker.sha256.clone();

        self.next_gen = self.next_gen.wrapping_add(1);
        let reader_task = spawn_worker_reader(self.next_gen, worker.stdout, self.worker_tx.clone());
        let old = std::mem::replace(
            &mut self.active,
            ActiveWorker {
                generation: self.next_gen,
                stdin: Some(worker.stdin),
                pid: new_pid,
                sha256: new_sha.clone(),
                file_stamp: worker.file_stamp,
                shutdown: worker.shutdown,
                reader_task,
            },
        );
        old.reader_task.abort();
        let old_shutdown = old.shutdown;
        let old_stdin = old.stdin;
        self.teardown_tasks.spawn(async move {
            (old_shutdown)(old_stdin).await;
        });

        if self.outbound_worker_reqs.len() > 256 {
            let cur_gen = self.active.generation;
            self.outbound_worker_reqs.retain(|_, (g, _)| *g == cur_gen);
        }
        self.active_exited_during_swap = false;
        self.last_active_jobs = Some(0);
        self.last_has_checkpoints = false;
        self.state = ProxyState::Running;
        if let Some(ref ctrl) = self.control {
            ctrl.update_worker(new_pid, new_sha).await;
        }

        if self.bootstrap.init_request.is_some()
            && let (Some(old_d), Some(new_d)) = (old_tools_digest, new_tools_digest)
            && old_d != new_d
        {
            let notif = json!({
                "jsonrpc": "2.0",
                "method": "notifications/tools/list_changed",
            });
            self.send_to_host(notif.to_string()).await?;
        }
        if new_tools_digest.is_some() {
            self.bootstrap.tools_digest = new_tools_digest;
        }
        Ok(())
    }

    pub(super) async fn start_drain_probe(
        &mut self,
        started_at: Instant,
        expected_sha256: Option<String>,
        force: bool,
        waiters: Vec<oneshot::Sender<ReloadOutcome>>,
    ) -> io::Result<()> {
        let probe_id = self.next_sup_id("drain");
        let req = json!({
            "jsonrpc": "2.0",
            "id": probe_id,
            "method": "agyrs/drainStatus",
            "params": {},
        });
        if let Err(err) = self.send_to_active_worker(req.to_string()).await {
            let out = ReloadOutcome::failed(
                self.active.pid,
                self.in_flight_client_reqs.len() as u64,
                started_at.elapsed().as_millis() as u64,
                format!("failed to send drain probe to worker: {err}"),
            );
            reply_reload_waiters(waiters, out);
            self.state = ProxyState::Running;
            return self.recover_unexpected_worker_exit().await;
        }
        self.state = ProxyState::ProbingDrain {
            probe_id,
            deadline: Instant::now() + DRAIN_PROBE_TIMEOUT,
            started_at,
            expected_sha256,
            force,
            waiters,
        };
        Ok(())
    }

    pub(super) async fn initiate_reload(
        &mut self,
        expected_sha256: Option<String>,
        force: bool,
        waiters: Vec<oneshot::Sender<ReloadOutcome>>,
    ) -> io::Result<()> {
        let started_at = Instant::now();
        if !force
            && let (Some(exp), Some(cur)) = (&expected_sha256, &self.active.sha256)
            && exp.eq_ignore_ascii_case(cur)
        {
            reply_reload_waiters(
                waiters,
                ReloadOutcome {
                    ok: true,
                    status: "unchanged",
                    pid: std::process::id(),
                    old_worker_pid: self.active.pid,
                    new_worker_pid: Some(self.active.pid),
                    active_jobs: 0,
                    running_foreground: self.in_flight_client_reqs.len() as u64,
                    checkpoints_reset: false,
                    elapsed_ms: 0,
                    error: None,
                },
            );
            return Ok(());
        }

        if self.in_flight_client_reqs.is_empty() {
            self.start_drain_probe(started_at, expected_sha256, force, waiters)
                .await
        } else {
            self.state = ProxyState::Draining {
                deadline: started_at + DRAIN_QUEUE_TIMEOUT,
                started_at,
                expected_sha256,
                force,
                waiters,
            };
            Ok(())
        }
    }

    pub(super) fn spawn_swap_task(
        &mut self,
        started_at: Instant,
        waiters: Vec<oneshot::Sender<ReloadOutcome>>,
    ) {
        let spawner = Arc::clone(&self.spawner);
        let init = self.bootstrap.init_request.clone();
        let initialized_sent = self.bootstrap.initialized_sent;
        let restore_roots = self.cached_restore_roots();
        let old_worker_pid = self.active.pid;
        let had_checkpoints = self.last_has_checkpoints;
        self.state = ProxyState::Swapping;
        let task = tokio::spawn(async move {
            handshake_and_probe_worker(spawner, init, initialized_sent, restore_roots).await
        });
        self.swap_in_flight = Some(SwapInFlight {
            started_at,
            old_worker_pid,
            had_checkpoints,
            waiters,
            task,
        });
    }

    pub(super) async fn complete_drain_probe(
        &mut self,
        outcome: Result<Value, Value>,
    ) -> io::Result<()> {
        let prev = std::mem::replace(&mut self.state, ProxyState::Running);
        let ProxyState::ProbingDrain {
            started_at,
            expected_sha256,
            force,
            waiters,
            ..
        } = prev
        else {
            self.state = prev;
            return Ok(());
        };

        let status = outcome.and_then(|val| self.record_drain_status(&val));
        let (active_jobs, running_foreground, worker_in_flight, has_checkpoints) = match status {
            Ok(status) => status,
            Err(err) if err.get("code").and_then(Value::as_i64) == Some(-32601) => (0, 0, 0, false),
            Err(err) => {
                reply_reload_waiters(
                    waiters,
                    ReloadOutcome::failed(
                        self.active.pid,
                        self.in_flight_client_reqs.len() as u64,
                        started_at.elapsed().as_millis() as u64,
                        format!("worker drain probe failed: {err}"),
                    ),
                );
                self.flush_queued_to_active().await?;
                return Ok(());
            }
        };

        self.last_active_jobs = Some(active_jobs);
        self.last_has_checkpoints = has_checkpoints;
        let fg = running_foreground
            .max(worker_in_flight)
            .max(self.in_flight_client_reqs.len() as u64);
        if active_jobs + fg > 0 {
            self.state = ProxyState::ReloadDeferred {
                expected_sha256,
                force,
                next_probe_at: Instant::now() + DEFER_RECHECK_INTERVAL,
            };
            let old_pid = self.active.pid;
            if self.try_flush_queued_to_active().await {
                reply_reload_waiters(
                    waiters,
                    ReloadOutcome::deferred(
                        old_pid,
                        active_jobs,
                        fg,
                        started_at.elapsed().as_millis() as u64,
                    ),
                );
            } else {
                reply_reload_waiters(
                    waiters,
                    ReloadOutcome::failed(
                        old_pid,
                        fg,
                        started_at.elapsed().as_millis() as u64,
                        "worker exited unexpectedly while flushing deferred requests",
                    ),
                );
                self.state = ProxyState::Running;
                self.recover_unexpected_worker_exit().await?;
            }
            return Ok(());
        }

        if self.bootstrap.init_request.is_some() && self.bootstrap.tools_digest.is_none() {
            let probe_id = self.next_sup_id("w1tools");
            let req = json!({
                "jsonrpc": "2.0",
                "id": probe_id,
                "method": "tools/list",
                "params": {},
            });
            if self.send_to_active_worker(req.to_string()).await.is_ok() {
                self.state = ProxyState::ProbingW1Tools {
                    probe_id,
                    deadline: Instant::now() + TOOLS_PROBE_TIMEOUT,
                    started_at,
                    waiters,
                };
                return Ok(());
            }
            self.active_exited_during_swap = true;
        }

        self.spawn_swap_task(started_at, waiters);
        Ok(())
    }

    pub(super) async fn handle_swap_finished(
        &mut self,
        res: Result<Result<SwappedWorker, String>, tokio::task::JoinError>,
    ) -> io::Result<()> {
        let Some(swap) = self.swap_in_flight.take() else {
            return Ok(());
        };
        let elapsed_ms = swap.started_at.elapsed().as_millis() as u64;
        match res {
            Ok(Ok(swapped)) => {
                let new_pid = swapped.worker.pid;
                self.activate_worker(swapped.worker, swapped.tools_digest)
                    .await?;
                let outcome = ReloadOutcome {
                    ok: true,
                    status: "reloaded",
                    pid: std::process::id(),
                    old_worker_pid: swap.old_worker_pid,
                    new_worker_pid: Some(new_pid),
                    active_jobs: 0,
                    running_foreground: 0,
                    checkpoints_reset: swap.had_checkpoints,
                    elapsed_ms,
                    error: None,
                };
                reply_reload_waiters(swap.waiters, outcome.clone());
                self.process_followup_reloads(&outcome).await?;
                if !self.state.is_queuing() {
                    self.flush_queued_to_active().await?;
                }
            }
            Ok(Err(err)) => {
                self.state = ProxyState::Running;
                reply_reload_waiters(
                    swap.waiters,
                    ReloadOutcome::failed(self.active.pid, 0, elapsed_ms, err.clone()),
                );
                self.fail_followup_reloads(self.active.pid, elapsed_ms, &err);
                if self.active_exited_during_swap {
                    self.recover_unexpected_worker_exit().await?;
                } else {
                    self.flush_queued_to_active().await?;
                }
            }
            Err(join_err) => {
                self.state = ProxyState::Running;
                let msg = format!("swap task failed: {join_err}");
                reply_reload_waiters(
                    swap.waiters,
                    ReloadOutcome::failed(self.active.pid, 0, elapsed_ms, msg.clone()),
                );
                self.fail_followup_reloads(self.active.pid, elapsed_ms, &msg);
                if self.active_exited_during_swap {
                    self.recover_unexpected_worker_exit().await?;
                } else {
                    self.flush_queued_to_active().await?;
                }
            }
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
            if let ProxyState::ProbingW1Tools {
                started_at,
                waiters,
                ..
            } = prev
            {
                if let Ok(res) = result_or_err
                    && let Some(digest) = compute_tools_digest(res.get("tools"))
                {
                    self.bootstrap.tools_digest = Some(digest);
                }
                self.spawn_swap_task(started_at, waiters);
            }
        }
        Ok(())
    }

    pub(super) async fn handle_state_deadline(&mut self) -> io::Result<()> {
        let prev = std::mem::replace(&mut self.state, ProxyState::Running);
        match prev {
            ProxyState::Draining {
                started_at,
                expected_sha256,
                force,
                waiters,
                ..
            } => {
                self.state = ProxyState::ReloadDeferred {
                    expected_sha256,
                    force,
                    next_probe_at: Instant::now() + DEFER_RECHECK_INTERVAL,
                };
                let old_pid = self.active.pid;
                let fg = self.in_flight_client_reqs.len() as u64;
                if self.try_flush_queued_to_active().await {
                    reply_reload_waiters(
                        waiters,
                        ReloadOutcome::deferred(
                            old_pid,
                            self.last_active_jobs.unwrap_or(0),
                            fg,
                            started_at.elapsed().as_millis() as u64,
                        ),
                    );
                } else {
                    reply_reload_waiters(
                        waiters,
                        ReloadOutcome::failed(
                            old_pid,
                            fg,
                            started_at.elapsed().as_millis() as u64,
                            "worker exited unexpectedly while flushing deferred requests",
                        ),
                    );
                    self.state = ProxyState::Running;
                    self.recover_unexpected_worker_exit().await?;
                }
            }
            ProxyState::ProbingDrain {
                started_at,
                waiters,
                ..
            } => {
                let old_pid = self.active.pid;
                let fg = self.in_flight_client_reqs.len() as u64;
                reply_reload_waiters(
                    waiters,
                    ReloadOutcome::failed(
                        old_pid,
                        fg,
                        started_at.elapsed().as_millis() as u64,
                        "drainStatus probe timed out after 2s",
                    ),
                );
                self.state = ProxyState::Running;
                self.flush_queued_to_active().await?;
            }
            ProxyState::ProbingW1Tools {
                started_at,
                waiters,
                ..
            } => {
                self.spawn_swap_task(started_at, waiters);
            }
            ProxyState::ReloadDeferred {
                expected_sha256,
                force,
                ..
            } => {
                if self.in_flight_client_reqs.is_empty() {
                    self.start_drain_probe(Instant::now(), expected_sha256, force, Vec::new())
                        .await?;
                } else {
                    self.state = ProxyState::ReloadDeferred {
                        expected_sha256,
                        force,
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
                });
            }
            ControlCommand::Reload(req) => {
                if let Some(ref mut swap) = self.swap_in_flight {
                    if !req.force && req.expected_sha256.is_none() {
                        swap.waiters.push(req.reply);
                    } else {
                        self.followup_reloads.push(req);
                    }
                    return Ok(());
                }
                match &mut self.state {
                    ProxyState::Running | ProxyState::ReloadDeferred { .. } => {
                        self.initiate_reload(req.expected_sha256, req.force, vec![req.reply])
                            .await?;
                    }
                    ProxyState::Draining {
                        expected_sha256,
                        force,
                        waiters,
                        ..
                    }
                    | ProxyState::ProbingDrain {
                        expected_sha256,
                        force,
                        waiters,
                        ..
                    } => {
                        *force |= req.force;
                        if req.expected_sha256.is_some() {
                            *expected_sha256 = req.expected_sha256;
                        }
                        waiters.push(req.reply);
                    }
                    ProxyState::ProbingW1Tools { waiters, .. } => {
                        if !req.force && req.expected_sha256.is_none() {
                            waiters.push(req.reply);
                        } else {
                            self.followup_reloads.push(req);
                        }
                    }
                    ProxyState::Swapping => {}
                }
            }
        }
        Ok(())
    }

    pub(super) async fn recover_unexpected_worker_exit(&mut self) -> io::Result<()> {
        let crashed_pid = self.active.pid;
        self.fail_in_flight_requests_to_host().await?;

        let prev_state = std::mem::replace(&mut self.state, ProxyState::Running);
        if let ProxyState::Draining {
            started_at,
            waiters,
            ..
        }
        | ProxyState::ProbingDrain {
            started_at,
            waiters,
            ..
        }
        | ProxyState::ProbingW1Tools {
            started_at,
            waiters,
            ..
        } = prev_state
        {
            reply_reload_waiters(
                waiters,
                ReloadOutcome::failed(
                    crashed_pid,
                    0,
                    started_at.elapsed().as_millis() as u64,
                    "worker exited unexpectedly before reload completed",
                ),
            );
        }
        self.fail_followup_reloads(
            crashed_pid,
            0,
            "worker exited unexpectedly before reload completed",
        );

        loop {
            let now = Instant::now();
            self.crash_times
                .retain(|t| now.saturating_duration_since(*t) <= CRASH_WINDOW);
            self.crash_times.push_back(now);
            if self.crash_times.len() >= MAX_CRASHES_IN_WINDOW {
                return Err(io::Error::other(
                    "agyrs worker crashed 3 times within 10s; aborting supervisor",
                ));
            }
            match handshake_and_probe_worker(
                Arc::clone(&self.spawner),
                self.bootstrap.init_request.clone(),
                self.bootstrap.initialized_sent,
                self.cached_restore_roots(),
            )
            .await
            {
                Ok(swapped) => {
                    self.activate_worker(swapped.worker, swapped.tools_digest)
                        .await?;
                    if self.try_flush_queued_to_active().await {
                        return Ok(());
                    }
                    self.fail_in_flight_requests_to_host().await?;
                }
                Err(_) => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        }
    }

    pub(super) async fn maybe_advance_idle_reload(&mut self) -> io::Result<()> {
        if !self.in_flight_client_reqs.is_empty() {
            return Ok(());
        }
        match &self.state {
            ProxyState::Draining { .. } => {
                let prev = std::mem::replace(&mut self.state, ProxyState::Running);
                if let ProxyState::Draining {
                    started_at,
                    expected_sha256,
                    force,
                    waiters,
                    ..
                } = prev
                {
                    self.start_drain_probe(started_at, expected_sha256, force, waiters)
                        .await?;
                }
            }
            ProxyState::ReloadDeferred { .. } => {
                let prev = std::mem::replace(&mut self.state, ProxyState::Running);
                if let ProxyState::ReloadDeferred {
                    expected_sha256,
                    force,
                    ..
                } = prev
                {
                    self.start_drain_probe(Instant::now(), expected_sha256, force, Vec::new())
                        .await?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    async fn process_followup_reloads(&mut self, latest: &ReloadOutcome) -> io::Result<()> {
        let followups = std::mem::take(&mut self.followup_reloads);
        if followups.is_empty() {
            return Ok(());
        }
        let mut next_sha = None;
        let mut next_force = false;
        let mut remaining_replies = Vec::new();
        for req in followups {
            let matches_sha = !req.force
                && req.expected_sha256.as_deref().is_some_and(|exp| {
                    self.active
                        .sha256
                        .as_deref()
                        .is_some_and(|cur| cur.eq_ignore_ascii_case(exp))
                });
            if matches_sha {
                let _ = req.reply.send(latest.clone());
            } else {
                next_force |= req.force;
                if req.expected_sha256.is_some() {
                    next_sha = req.expected_sha256;
                }
                remaining_replies.push(req.reply);
            }
        }
        if !remaining_replies.is_empty() {
            self.initiate_reload(next_sha, next_force, remaining_replies)
                .await?;
        }
        Ok(())
    }
}
