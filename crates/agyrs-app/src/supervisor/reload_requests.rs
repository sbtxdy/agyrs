//! Handle supervisor control requests and coalesce pending reloads by build identity.

use super::control::{ControlCommand, ReloadOutcome, ReloadRequest, StatusOutcome};
use super::proxy::{ProxyCtx, ProxyState, ReloadPlan};
use super::reload_flow::DRAIN_PROBE_TIMEOUT;
use super::worker::WorkerSpawner;
use std::io;
use std::sync::Arc;
use tokio::time::Instant;

impl ProxyCtx {
    async fn start_requested_reload(
        &mut self,
        request: ReloadRequest,
        codex_target: Option<Arc<dyn WorkerSpawner>>,
        same_version: bool,
    ) -> io::Result<()> {
        // Matching hashes alone do not establish the requested version path.
        let check_sha = same_version && !request.force && request.expected_sha256.is_some();
        if check_sha && request.matches(self.active.sha256.as_deref()) {
            self.reply_unchanged(request);
            return Ok(());
        }
        let mut plan = ReloadPlan::new(request.expected_sha256.clone(), vec![request]);
        plan.codex_target = codex_target;
        if check_sha && self.active.sha256.is_none() && !self.fingerprints.is_empty() {
            // Continue serving stdio while only the reload caller waits for the startup hash.
            self.state = ProxyState::CheckingHash {
                plan,
                deadline: Instant::now() + DRAIN_PROBE_TIMEOUT,
            };
            return Ok(());
        }
        self.initiate_reload(plan).await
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
            ControlCommand::ReloadCodex { version, request } => {
                let target = if !matches!(self.state, ProxyState::Running) {
                    Err("another reload is pending".to_owned())
                } else {
                    self.spawner.codex_target(
                        &version,
                        request.expected_sha256.as_deref().unwrap_or_default(),
                    )
                };
                match target {
                    Ok(target) => {
                        let same_version = self.spawner.codex_version() == Some(&version);
                        self.start_requested_reload(request, Some(target), same_version)
                            .await?;
                    }
                    Err(error) => request.complete(
                        ReloadOutcome::failed(self.active.pid, 0, 0, error),
                        self.active.sha256.as_deref(),
                    ),
                }
            }
            ControlCommand::Reload(req) => match &mut self.state {
                ProxyState::CheckingHash { plan, .. }
                | ProxyState::ReloadDeferred { plan, .. }
                | ProxyState::Draining { plan, .. }
                | ProxyState::ProbingDrain { plan, .. }
                | ProxyState::ProbingW1Tools { plan, .. }
                    if plan.codex_target.is_some() =>
                {
                    req.complete(
                        ReloadOutcome::failed(
                            self.active.pid,
                            0,
                            0,
                            "Codex version change pending",
                        ),
                        self.active.sha256.as_deref(),
                    );
                }
                ProxyState::Running => self.start_requested_reload(req, None, true).await?,
                ProxyState::ReloadDeferred { plan, .. } => {
                    let check_sha = !req.force && req.expected_sha256.is_some();
                    if check_sha && req.matches(self.active.sha256.as_deref()) {
                        self.reply_unchanged(req);
                    } else {
                        let merged_sha = if req.force && req.expected_sha256.is_none() {
                            None
                        } else {
                            req.expected_sha256
                                .clone()
                                .or_else(|| plan.expected_sha256.clone())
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

    fn reply_unchanged(&self, req: ReloadRequest) {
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

    pub(super) async fn process_followup_reloads(
        &mut self,
        latest: &ReloadOutcome,
    ) -> io::Result<()> {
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
