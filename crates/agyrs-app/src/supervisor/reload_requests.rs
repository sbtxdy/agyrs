//! Handle supervisor control requests and coalesce pending reloads by build identity.

use super::control::{ControlCommand, ReloadOutcome, ReloadRequest, StatusOutcome};
use super::protocol::CodexHandoff;
use super::proxy::{CodexTarget, ProxyCtx, ProxyState, ReloadPlan};
use super::reload_flow::DRAIN_PROBE_TIMEOUT;
use std::io;
use tokio::time::Instant;

impl ProxyCtx {
    async fn start_requested_reload(
        &mut self,
        request: ReloadRequest,
        codex_target: Option<CodexTarget>,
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

    // Keep each version bound to its own SHA. Only identical managed launches
    // may share a plan. A later version waits for the current attempt to finish.
    fn enqueue_version(&mut self, version: String, request: ReloadRequest) {
        if request.reply.is_closed() {
            return;
        }
        self.pending_versions
            .retain(|(_, req)| !req.reply.is_closed());
        let expected_sha256 = request.expected_sha256.clone().unwrap_or_default();
        let target = self.spawner.codex_target(&version, &expected_sha256);
        let spawner = match target {
            Ok(spawner) => spawner,
            Err(error) => {
                request.complete(
                    ReloadOutcome::failed(self.active.pid, 0, 0, error),
                    self.active.sha256.as_deref(),
                );
                return;
            }
        };
        let active = match &mut self.state {
            ProxyState::CheckingHash { plan, .. }
            | ProxyState::Draining { plan, .. }
            | ProxyState::ProbingDrain { plan, .. }
            | ProxyState::ProbingW1Tools { plan, .. } => Some(plan),
            ProxyState::Swapping => self.swap_in_flight.as_mut().map(|s| &mut s.plan),
            _ => None,
        };
        if self.pending_versions.is_empty()
            && let Some(plan) = active
            && let Some(target) = &plan.codex_target
            && target.version == version
            && target
                .handoff
                .expected_sha256
                .eq_ignore_ascii_case(&expected_sha256)
        {
            plan.waiters.push(request);
            return;
        }
        if self.pending_versions.len() >= 32 {
            request.complete(
                ReloadOutcome::failed(self.active.pid, 0, 0, "Codex reload queue is full"),
                self.active.sha256.as_deref(),
            );
            return;
        }
        self.pending_versions.push_back((
            CodexTarget {
                version,
                spawner,
                handoff: CodexHandoff {
                    expected_sha256,
                    tree_sitter: serde_json::Value::Null,
                },
            },
            request,
        ));
    }

    pub(super) async fn advance_pending_versions(&mut self) -> io::Result<()> {
        while matches!(
            self.state,
            ProxyState::Running | ProxyState::ReloadDeferred { .. }
        ) && let Some((target, request)) = self.pending_versions.pop_front()
        {
            // A control timeout drops the reply receiver. Never let an
            // unstarted, expired request replace an acknowledged deferred plan.
            if request.reply.is_closed() {
                continue;
            }
            // Deferred callers have already been notified. A newer explicit
            // version supersedes that unlaunched plan, including on unchanged.
            self.state = ProxyState::Running;
            let same_version = self.spawner.codex_version() == Some(&target.version);
            self.start_requested_reload(request, Some(target), same_version)
                .await?;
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
                    codex_version: self.spawner.codex_version().map(str::to_owned),
                    active_jobs: self.last_active_jobs,
                    running_foreground: Some(self.in_flight_client_reqs.len() as u64),
                    reload_pending: !matches!(self.state, ProxyState::Running)
                        || !self.pending_versions.is_empty(),
                    #[cfg(test)]
                    output_capacity: self.host_writer.capacity(),
                    #[cfg(test)]
                    queued_frames: self.pending_host_queue.len(),
                });
            }
            ControlCommand::ReloadCodex { version, request } => {
                self.enqueue_version(version, request);
                self.advance_pending_versions().await?;
            }
            ControlCommand::Reload(req) if self.version_change_pending() => {
                req.complete(
                    ReloadOutcome::failed(self.active.pid, 0, 0, "Codex version change pending"),
                    self.active.sha256.as_deref(),
                );
            }
            ControlCommand::Reload(req) => match &mut self.state {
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

    fn version_change_pending(&self) -> bool {
        !self.pending_versions.is_empty()
            || match &self.state {
                ProxyState::CheckingHash { plan, .. }
                | ProxyState::ReloadDeferred { plan, .. }
                | ProxyState::Draining { plan, .. }
                | ProxyState::ProbingDrain { plan, .. }
                | ProxyState::ProbingW1Tools { plan, .. } => plan.codex_target.is_some(),
                ProxyState::Swapping => self
                    .swap_in_flight
                    .as_ref()
                    .is_some_and(|s| s.plan.codex_target.is_some()),
                _ => false,
            }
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
            // Even --force has observed a replacement since it arrived.
            if req.matches(self.active.sha256.as_deref()) {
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
