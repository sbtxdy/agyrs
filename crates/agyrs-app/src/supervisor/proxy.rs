//! Shared supervisor state, worker tracking, and low-level stdio framing helpers.

use super::control::{ReloadOutcome, ReloadRequest, SupervisorControl};
use super::output::{HostFrame, PendingOutput};
use super::protocol::{BootstrapState, QueuedHostFrame, RestoreRootsPayload, write_framed};
use super::worker::{
    BoxAsyncWrite, FileStamp, WorkerReadEvent, WorkerShutdown, WorkerSpawner, schedule_shutdown,
};
use agyrs_core::mcp_proto::{RequestIdKey, WireFormat};
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

pub(super) struct CodexTarget {
    pub(super) version: String,
    pub(super) spawner: Arc<dyn WorkerSpawner>,
    pub(super) handoff: super::protocol::CodexHandoff,
}

pub(super) struct ReloadPlan {
    pub(super) started_at: Instant,
    pub(super) expected_sha256: Option<String>,
    pub(super) waiters: Vec<ReloadRequest>,
    pub(super) codex_target: Option<CodexTarget>,
}

impl ReloadPlan {
    pub(super) fn new(expected_sha256: Option<String>, waiters: Vec<ReloadRequest>) -> Self {
        Self {
            started_at: Instant::now(),
            expected_sha256,
            waiters,
            codex_target: None,
        }
    }

    pub(super) fn elapsed_ms(&self) -> u64 {
        self.started_at.elapsed().as_millis() as u64
    }

    pub(super) fn push(&mut self, request: ReloadRequest) {
        if request.expected_sha256.is_some() {
            self.expected_sha256.clone_from(&request.expected_sha256);
        } else if request.force {
            self.expected_sha256 = None;
        }
        self.waiters.push(request);
    }

    pub(super) fn accepts(&self, sha: Option<&str>) -> bool {
        if self.waiters.is_empty() {
            // A deferred or passive reload has no remaining control pipe waiters.
            return self.expected_sha256.as_deref().is_none_or(|expected| {
                sha.is_some_and(|actual| actual.eq_ignore_ascii_case(expected))
            });
        }
        self.waiters.iter().any(|req| req.matches(sha))
    }
}

pub(super) enum ProxyState {
    Running,
    CheckingHash {
        deadline: Instant,
        plan: ReloadPlan,
    },
    Draining {
        deadline: Instant,
        plan: ReloadPlan,
    },
    ProbingDrain {
        probe_id: String,
        deadline: Instant,
        plan: ReloadPlan,
    },
    ProbingW1Tools {
        probe_id: String,
        deadline: Instant,
        plan: ReloadPlan,
    },
    ReloadDeferred {
        plan: ReloadPlan,
        next_probe_at: Instant,
    },
    Swapping,
    Recovering,
}

impl ProxyState {
    pub(super) fn as_str(&self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::CheckingHash { .. } => "checking_hash",
            Self::Draining { .. } => "draining",
            Self::ProbingDrain { .. } => "probing_drain",
            Self::ProbingW1Tools { .. } => "probing_tools",
            Self::ReloadDeferred { .. } => "deferred",
            Self::Swapping => "swapping",
            Self::Recovering => "recovering",
        }
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        match self {
            Self::CheckingHash { deadline, .. }
            | Self::Draining { deadline, .. }
            | Self::ProbingDrain { deadline, .. }
            | Self::ProbingW1Tools { deadline, .. }
            | Self::ReloadDeferred {
                next_probe_at: deadline,
                ..
            } => Some(*deadline),
            _ => None,
        }
    }

    pub(super) fn is_queuing(&self) -> bool {
        matches!(
            self,
            Self::Draining { .. }
                | Self::ProbingDrain { .. }
                | Self::ProbingW1Tools { .. }
                | Self::Swapping
                | Self::Recovering
        )
    }
}

pub(super) struct SwapInFlight {
    pub(super) plan: ReloadPlan,
    pub(super) old_worker_pid: u32,
    pub(super) had_checkpoints: bool,
    pub(super) task: JoinHandle<super::reload_flow::SwapResult>,
}

pub(super) struct ActiveWorker {
    pub(super) generation: u64,
    pub(super) stdin: Option<BoxAsyncWrite>,
    pub(super) pid: u32,
    pub(super) sha256: Option<String>,
    pub(super) file_stamp: Option<FileStamp>,
    pub(super) shutdown: Option<WorkerShutdown>,
    pub(super) reader_task: Option<JoinHandle<()>>,
}

impl ActiveWorker {
    pub(super) fn close_input(&mut self, tasks: &mut JoinSet<()>) {
        self.stdin.take();
        if let Some(shutdown) = self.shutdown.take() {
            schedule_shutdown(tasks, self.pid, shutdown);
        }
    }

    pub(super) fn retire(mut self, tasks: &mut JoinSet<()>) {
        if let Some(reader) = self.reader_task.take() {
            reader.abort();
        }
        self.close_input(tasks);
    }
}

pub(super) struct ProxyCtx {
    pub(super) host_writer: mpsc::Sender<HostFrame>,
    pub(super) pending_output: PendingOutput,
    pub(super) host_input_closed: CancellationToken,
    pub(super) host_format: Option<WireFormat>,
    pub(super) spawner: Arc<dyn WorkerSpawner>,
    pub(super) control: Option<SupervisorControl>,
    pub(super) worker_tx: mpsc::Sender<WorkerReadEvent>,
    pub(super) active: ActiveWorker,
    pub(super) next_gen: u64,
    pub(super) sup_seq: u64,
    pub(super) outbound_seq: u64,
    pub(super) first_host_frame: bool,
    pub(super) bootstrap: BootstrapState,
    pub(super) in_flight_client_reqs: HashSet<RequestIdKey>,
    pub(super) pending_init_reqs: HashSet<RequestIdKey>,
    pub(super) pending_tools_list_reqs: HashSet<RequestIdKey>,
    pub(super) reply_on_cancel_reqs: HashSet<RequestIdKey>,
    pub(super) outbound_worker_reqs: HashMap<String, (u64, Value)>,
    pub(super) pending_host_queue: VecDeque<QueuedHostFrame>,
    pub(super) state: ProxyState,
    pub(super) swap_in_flight: Option<SwapInFlight>,
    pub(super) followup_reloads: Vec<ReloadRequest>,
    pub(super) pending_versions: VecDeque<(CodexTarget, ReloadRequest)>,
    pub(super) active_exited_during_swap: bool,
    pub(super) ipc_pause_requested: bool,
    pub(super) teardown_tasks: JoinSet<()>,
    pub(super) last_active_jobs: Option<u64>,
    pub(super) last_has_checkpoints: bool,
    pub(super) last_workspace_roots: Vec<String>,
    pub(super) last_active_roots: Vec<String>,
    pub(super) last_session_default_root: Option<String>,
    pub(super) last_ambiguous_session_roots: Vec<String>,
    pub(super) last_checkpoint_sessions: crate::session_helpers::CheckpointSessions,
    pub(super) last_drift_check: Instant,
    pub(super) fingerprints: JoinSet<(u64, FileStamp, Option<String>)>,
    pub(super) crash_times: VecDeque<Instant>,
}

impl ProxyCtx {
    pub(super) fn cached_restore_roots(&self) -> Option<RestoreRootsPayload> {
        let payload = RestoreRootsPayload {
            workspace_roots: self.last_workspace_roots.clone(),
            active_roots: self.last_active_roots.clone(),
            session_default_root: self.last_session_default_root.clone(),
            ambiguous_session_roots: self.last_ambiguous_session_roots.clone(),
            checkpoint_sessions: self.last_checkpoint_sessions.clone(),
        };
        if payload.is_empty() {
            None
        } else {
            Some(payload)
        }
    }

    pub(super) fn record_drain_status(
        &mut self,
        val: &Value,
    ) -> Result<(u64, u64, u64, bool), Value> {
        if let Some(snapshot) = val.get("checkpoint_sessions") {
            self.last_checkpoint_sessions = serde::Deserialize::deserialize(snapshot)
                .map_err(|err| Value::String(format!("invalid checkpoint_sessions: {err}")))?;
        }
        if let Some(ws) = extract_root_list(val.get("workspace_roots")) {
            self.last_workspace_roots = ws;
        }
        if let Some(active) = extract_root_list(val.get("active_roots")) {
            self.last_active_roots = active;
        }
        if let Some(ambiguous) = extract_root_list(val.get("ambiguous_session_roots")) {
            if !ambiguous.is_empty() {
                self.last_session_default_root = None;
            }
            self.last_ambiguous_session_roots = ambiguous;
        }
        if let Some(default_root) = val.get("session_default_root") {
            match default_root {
                Value::String(s) if !s.trim().is_empty() => {
                    self.last_session_default_root = Some(s.clone());
                    self.last_ambiguous_session_roots.clear();
                }
                Value::Null | Value::String(_) => {
                    self.last_session_default_root = None;
                }
                _ => {}
            }
        }
        Ok((
            val.get("active_jobs").and_then(Value::as_u64).unwrap_or(0),
            val.get("running_foreground")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                .max(val.get("running_ipc").and_then(Value::as_u64).unwrap_or(0)),
            val.get("in_flight_requests")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            val.get("has_checkpoints")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        ))
    }
    pub(super) fn host_wire_format(&self) -> WireFormat {
        self.host_format.unwrap_or(WireFormat::Ndjson)
    }

    pub(super) fn send_to_host(&mut self, json: String) -> io::Result<()> {
        self.pending_output.frame((self.host_wire_format(), json))
    }

    pub(super) fn pump_host_output(&mut self) {
        while !self.pending_output.is_empty() {
            let Ok(permit) = self.host_writer.try_reserve() else {
                break;
            };
            self.pending_output.send_next(permit);
        }
    }

    pub(super) async fn send_to_active_worker(&mut self, json: String) -> io::Result<()> {
        let stdin = self.active.stdin.as_mut().ok_or_else(|| {
            io::Error::new(io::ErrorKind::BrokenPipe, "Worker input already closed")
        })?;
        write_framed(stdin, WireFormat::Ndjson, json).await
    }

    pub(super) fn next_sup_id(&mut self, tag: &str) -> String {
        self.sup_seq = self.sup_seq.wrapping_add(1);
        format!("__agyrs_sup_{tag}_{}", self.sup_seq)
    }

    pub(super) async fn try_flush_queued_to_active(&mut self) -> bool {
        // Keep the frame and its request IDs in the queue until the write commits.
        // The recovery deadline can cancel a pending write at any await point.
        while let Some(frame) = self.pending_host_queue.front() {
            if self
                .send_to_active_worker(frame.raw_json.clone())
                .await
                .is_err()
            {
                return false;
            }
            let frame = self.pending_host_queue.pop_front().expect("queued frame");
            self.in_flight_client_reqs.extend(frame.req_keys);
            self.pending_init_reqs.extend(frame.init_keys);
            self.pending_tools_list_reqs.extend(frame.tools_list_keys);
            self.reply_on_cancel_reqs.extend(frame.reply_on_cancel_keys);
        }
        true
    }

    pub(super) async fn flush_queued_to_active(&mut self) -> io::Result<()> {
        if self.try_flush_queued_to_active().await {
            return Ok(());
        }
        self.recover_unexpected_worker_exit().await
    }

    pub(super) async fn send_queued_frame(&mut self, frame: QueuedHostFrame) -> io::Result<()> {
        self.pending_host_queue.push_back(frame);
        self.flush_queued_to_active().await
    }

    pub(super) async fn defer_reload_at_eof(&mut self) -> io::Result<()> {
        for request in self
            .followup_reloads
            .drain(..)
            .chain(self.pending_versions.drain(..).map(|(_, req)| req))
        {
            request.complete(
                ReloadOutcome::deferred(
                    self.active.pid,
                    self.last_active_jobs.unwrap_or(0),
                    self.in_flight_client_reqs.len() as u64,
                    0,
                ),
                self.active.sha256.as_deref(),
            );
        }
        match std::mem::replace(&mut self.state, ProxyState::Running) {
            ProxyState::CheckingHash { plan, .. }
            | ProxyState::Draining { plan, .. }
            | ProxyState::ProbingDrain { plan, .. }
            | ProxyState::ProbingW1Tools { plan, .. } => {
                let outcome = ReloadOutcome::deferred(
                    self.active.pid,
                    self.last_active_jobs.unwrap_or(0),
                    self.in_flight_client_reqs.len() as u64,
                    plan.elapsed_ms(),
                );
                self.reply_reload_waiters(plan.waiters, outcome);
                self.flush_queued_to_active().await?;
            }
            ProxyState::Recovering if self.pending_host_queue.is_empty() => {
                // The crashed worker's outstanding calls already received errors. There
                // is no handoff left to perform for a disconnected client.
                if let Some(recovery) = self.swap_in_flight.take() {
                    recovery.task.abort();
                }
            }
            state @ (ProxyState::Swapping | ProxyState::Recovering) => self.state = state,
            ProxyState::Running | ProxyState::ReloadDeferred { .. } => {}
        }
        Ok(())
    }

    pub(super) fn fail_followup_reloads(
        &mut self,
        old_worker_pid: u32,
        elapsed_ms: u64,
        error: &str,
    ) {
        let followups = std::mem::take(&mut self.followup_reloads);
        if followups.is_empty() {
            return;
        }
        self.reply_reload_waiters(
            followups,
            ReloadOutcome::failed(old_worker_pid, 0, elapsed_ms, error),
        );
    }

    pub(super) fn reply_reload_waiters(&self, waiters: Vec<ReloadRequest>, outcome: ReloadOutcome) {
        for waiter in waiters {
            waiter.complete(outcome.clone(), self.active.sha256.as_deref());
        }
    }

    pub(super) fn fail_in_flight_requests_to_host(&mut self) -> io::Result<()> {
        self.pending_output.errors(
            self.host_wire_format(),
            self.in_flight_client_reqs.drain().collect(),
            -32603,
            "Internal error: agyrs worker exited unexpectedly; restarting",
        )?;
        self.pending_init_reqs.clear();
        self.pending_tools_list_reqs.clear();
        self.reply_on_cancel_reqs.clear();
        if self.outbound_worker_reqs.len() > 256 {
            let cur_gen = self.active.generation;
            self.outbound_worker_reqs.retain(|_, (g, _)| *g == cur_gen);
        }
        Ok(())
    }

    pub(super) fn fail_unforwarded_requests(&mut self) -> io::Result<()> {
        // A terminal recovery failure closes the transport. Bound writes even when
        // the host is still holding its input end open.
        self.host_input_closed.cancel();
        let ids = self
            .pending_host_queue
            .drain(..)
            .flat_map(|frame| frame.req_keys)
            .collect();
        self.pending_output.errors(
            self.host_wire_format(),
            ids,
            -32603,
            "Worker recovery failed before queued request could be forwarded",
        )
    }

    pub(super) async fn shutdown(mut self) -> io::Result<()> {
        if let ProxyState::CheckingHash { plan, .. }
        | ProxyState::Draining { plan, .. }
        | ProxyState::ProbingDrain { plan, .. }
        | ProxyState::ProbingW1Tools { plan, .. } =
            std::mem::replace(&mut self.state, ProxyState::Running)
        {
            let elapsed_ms = plan.elapsed_ms();
            self.reply_reload_waiters(
                plan.waiters,
                ReloadOutcome::failed(self.active.pid, 0, elapsed_ms, "supervisor shutting down"),
            );
        }
        if let Some(swap) = self.swap_in_flight.take() {
            swap.task.abort();
            let elapsed_ms = swap.plan.elapsed_ms();
            self.reply_reload_waiters(
                swap.plan.waiters,
                ReloadOutcome::failed(
                    swap.old_worker_pid,
                    0,
                    elapsed_ms,
                    "supervisor shutting down",
                ),
            );
        }
        self.followup_reloads
            .extend(self.pending_versions.drain(..).map(|(_, req)| req));
        self.fail_followup_reloads(self.active.pid, 0, "supervisor shutting down");
        drop(self.host_writer);
        self.active.retire(&mut self.teardown_tasks);
        // Each retired worker already owns its shutdown deadline. Dropping the JoinSet
        // early kills children that may still be draining IPC cancellation and rollback.
        let mut shutdown_result = Ok(());
        while let Some(result) = self.teardown_tasks.join_next().await {
            shutdown_result = shutdown_result.and(result.map_err(io::Error::other));
        }
        if let Some(ctrl) = self.control.take() {
            ctrl.shutdown().await;
        }
        shutdown_result
    }
}

fn extract_root_list(val: Option<&Value>) -> Option<Vec<String>> {
    let arr = val?.as_array()?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty())
            && !out
                .iter()
                .any(|existing: &String| existing.eq_ignore_ascii_case(s))
        {
            out.push(s.to_string());
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervisor::worker::WorkerIo;
    use serde_json::json;
    use std::pin::Pin;

    struct NoopSpawner;
    impl WorkerSpawner for NoopSpawner {
        fn spawn_worker(
            &self,
        ) -> Pin<Box<dyn std::future::Future<Output = io::Result<WorkerIo>> + Send + '_>> {
            Box::pin(async { Err(io::Error::other("noop")) })
        }
    }

    #[tokio::test]
    async fn record_drain_status_preserves_and_clears_ambiguous_session_roots() {
        let (worker_tx, _worker_rx) = mpsc::channel(4);
        let mut ctx = ProxyCtx {
            host_writer: mpsc::channel(1).0,
            pending_output: PendingOutput::default(),
            host_input_closed: CancellationToken::new(),
            host_format: Some(WireFormat::Ndjson),
            spawner: Arc::new(NoopSpawner),
            control: None,
            worker_tx,
            active: ActiveWorker {
                generation: 1,
                stdin: Some(Box::pin(tokio::io::sink())),
                pid: 1,
                sha256: None,
                file_stamp: None,
                shutdown: Some(Box::pin(async {})),
                reader_task: Some(tokio::spawn(async {})),
            },
            next_gen: 1,
            sup_seq: 0,
            outbound_seq: 0,
            first_host_frame: false,
            bootstrap: BootstrapState::default(),
            in_flight_client_reqs: HashSet::new(),
            pending_init_reqs: HashSet::new(),
            pending_tools_list_reqs: HashSet::new(),
            reply_on_cancel_reqs: HashSet::new(),
            outbound_worker_reqs: HashMap::new(),
            pending_host_queue: VecDeque::new(),
            state: ProxyState::Running,
            swap_in_flight: None,
            followup_reloads: Vec::new(),
            pending_versions: VecDeque::new(),
            active_exited_during_swap: false,
            ipc_pause_requested: false,
            teardown_tasks: JoinSet::new(),
            last_active_jobs: None,
            last_has_checkpoints: false,
            last_workspace_roots: Vec::new(),
            last_active_roots: Vec::new(),
            last_session_default_root: None,
            last_ambiguous_session_roots: Vec::new(),
            last_checkpoint_sessions: Default::default(),
            last_drift_check: Instant::now(),
            fingerprints: JoinSet::new(),
            crash_times: VecDeque::new(),
        };

        // 1. Ambiguous drainStatus populates last_ambiguous_session_roots and clears single default.
        ctx.last_session_default_root = Some("d:/old".to_string());
        ctx.record_drain_status(&json!({
            "workspace_roots": [],
            "active_roots": ["d:/a", "d:/b"],
            "session_default_root": null,
            "ambiguous_session_roots": ["d:/a", "D:/A", "d:/b"],
            "checkpoint_sessions": {"d:/a": ["first", "second"]}
        }))
        .unwrap();
        assert!(
            ctx.record_drain_status(&json!({
                "active_roots": [], "checkpoint_sessions": {"d:/a": false}
            }))
            .is_err()
        );
        assert_eq!(
            ctx.cached_restore_roots(),
            Some(RestoreRootsPayload {
                workspace_roots: Vec::new(),
                active_roots: vec!["d:/a".to_string(), "d:/b".to_string()],
                session_default_root: None,
                ambiguous_session_roots: vec!["d:/a".to_string(), "d:/b".to_string()],
                checkpoint_sessions: [("d:/a".into(), ["first".into(), "second".into()].into())]
                    .into(),
            })
        );

        // 2. Non-empty session_default_root clears last_ambiguous_session_roots.
        ctx.record_drain_status(&json!({
            "workspace_roots": [],
            "active_roots": ["d:/single"],
            "session_default_root": "d:/single",
            "checkpoint_sessions": {}
        }))
        .unwrap();
        assert_eq!(
            ctx.cached_restore_roots(),
            Some(RestoreRootsPayload {
                workspace_roots: Vec::new(),
                active_roots: vec!["d:/single".to_string()],
                session_default_root: Some("d:/single".to_string()),
                ambiguous_session_roots: Vec::new(),
                checkpoint_sessions: Default::default(),
            })
        );

        // 3. Re-entering ambiguous then receiving notifications/roots/list_changed clears all cached roots.
        ctx.record_drain_status(&json!({
            "ambiguous_session_roots": ["d:/a", "d:/b"]
        }))
        .unwrap();
        assert_eq!(ctx.last_ambiguous_session_roots.len(), 2);
        let notif =
            json!({"jsonrpc": "2.0", "method": "notifications/roots/list_changed"}).to_string();
        ctx.handle_host_bytes(notif.as_bytes())
            .await
            .expect("handle roots/list_changed");
        assert!(ctx.last_ambiguous_session_roots.is_empty());
        assert!(ctx.last_session_default_root.is_none());
        assert!(ctx.cached_restore_roots().is_none());

        ctx.active.reader_task.unwrap().abort();
    }

    #[tokio::test]
    async fn reload_plan_force_clears_sha_and_shutdown_fails_checking_hash_waiters() {
        let (tx1, _rx1) = tokio::sync::oneshot::channel();
        let (tx2, _rx2) = tokio::sync::oneshot::channel();
        let mut plan = ReloadPlan::new(
            Some("aaa".to_string()),
            vec![ReloadRequest {
                force: false,
                expected_sha256: Some("aaa".to_string()),
                reply: tx1,
            }],
        );
        plan.push(ReloadRequest {
            force: true,
            expected_sha256: None,
            reply: tx2,
        });
        assert_eq!(plan.expected_sha256, None);

        let (worker_tx, _worker_rx) = mpsc::channel(4);
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let (wait_tx, wait_rx) = tokio::sync::oneshot::channel();
        let mut fingerprints = JoinSet::new();
        fingerprints.spawn(async move {
            let _ = wait_rx.await;
            (1u64, [1u64, 2, 3], Some("same-sha".to_string()))
        });
        let mut ctx = ProxyCtx {
            host_writer: mpsc::channel(1).0,
            pending_output: PendingOutput::default(),
            host_input_closed: CancellationToken::new(),
            host_format: Some(WireFormat::Ndjson),
            spawner: Arc::new(NoopSpawner),
            control: None,
            worker_tx,
            active: ActiveWorker {
                generation: 1,
                stdin: Some(Box::pin(tokio::io::sink())),
                pid: 42,
                sha256: None,
                file_stamp: None,
                shutdown: Some(Box::pin(async {})),
                reader_task: Some(tokio::spawn(async {})),
            },
            next_gen: 1,
            sup_seq: 0,
            outbound_seq: 0,
            first_host_frame: false,
            bootstrap: BootstrapState::default(),
            in_flight_client_reqs: HashSet::new(),
            pending_init_reqs: HashSet::new(),
            pending_tools_list_reqs: HashSet::new(),
            reply_on_cancel_reqs: HashSet::new(),
            outbound_worker_reqs: HashMap::new(),
            pending_host_queue: VecDeque::new(),
            state: ProxyState::ReloadDeferred {
                plan: ReloadPlan::new(Some("target-sha".to_string()), Vec::new()),
                next_probe_at: Instant::now() + std::time::Duration::from_secs(30),
            },
            swap_in_flight: None,
            followup_reloads: Vec::new(),
            pending_versions: VecDeque::new(),
            active_exited_during_swap: false,
            ipc_pause_requested: false,
            teardown_tasks: JoinSet::new(),
            last_active_jobs: None,
            last_has_checkpoints: false,
            last_workspace_roots: Vec::new(),
            last_active_roots: Vec::new(),
            last_session_default_root: None,
            last_ambiguous_session_roots: Vec::new(),
            last_checkpoint_sessions: Default::default(),
            last_drift_check: Instant::now(),
            fingerprints,
            crash_times: VecDeque::new(),
        };

        // Reload with SHA while ReloadDeferred + pending fingerprint must NOT enter CheckingHash.
        let (def_tx, def_rx) = tokio::sync::oneshot::channel();
        ctx.handle_control_command(super::super::control::ControlCommand::Reload(
            ReloadRequest {
                force: false,
                expected_sha256: Some("same-sha".to_string()),
                reply: def_tx,
            },
        ))
        .await
        .expect("handle deferred reload");
        assert!(
            !matches!(ctx.state, ProxyState::CheckingHash { .. }),
            "ReloadDeferred must not be overwritten by CheckingHash"
        );
        // Shutdown must reply to any in-state waiters instead of dropping them.
        ctx.state = ProxyState::CheckingHash {
            plan: ReloadPlan::new(
                Some("sha".to_string()),
                vec![ReloadRequest {
                    force: false,
                    expected_sha256: Some("sha".to_string()),
                    reply: reply_tx,
                }],
            ),
            deadline: Instant::now() + std::time::Duration::from_secs(5),
        };
        let _ = wait_tx.send(());
        ctx.shutdown().await.expect("shutdown");
        let outcome = reply_rx.await.expect("shutdown must reply to waiter");
        assert_eq!(outcome.error.as_deref(), Some("supervisor shutting down"));
        drop(def_rx);
    }
}
