//! Shared supervisor state, worker tracking, and low-level stdio framing helpers.

use super::control::{ReloadOutcome, ReloadRequest, SupervisorControl};
use super::protocol::{
    BootstrapState, QueuedHostFrame, RestoreRootsPayload, SwappedWorker, jsonrpc_error_frame,
    request_id_to_value, write_framed,
};
use super::worker::{BoxAsyncWrite, WorkerReadEvent, WorkerShutdown, WorkerSpawner};
use agyrs_core::mcp_proto::{MCP_OUTPUT_DRAIN_TIMEOUT, RequestIdKey, WireFormat};
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::sync::Arc;
use tokio::io::AsyncWrite;
use tokio::sync::{mpsc, oneshot};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

pub(super) enum ProxyState {
    Running,
    Draining {
        deadline: Instant,
        started_at: Instant,
        expected_sha256: Option<String>,
        force: bool,
        waiters: Vec<oneshot::Sender<ReloadOutcome>>,
    },
    ProbingDrain {
        probe_id: String,
        deadline: Instant,
        started_at: Instant,
        expected_sha256: Option<String>,
        force: bool,
        waiters: Vec<oneshot::Sender<ReloadOutcome>>,
    },
    ProbingW1Tools {
        probe_id: String,
        deadline: Instant,
        started_at: Instant,
        waiters: Vec<oneshot::Sender<ReloadOutcome>>,
    },
    ReloadDeferred {
        expected_sha256: Option<String>,
        force: bool,
        next_probe_at: Instant,
    },
    Swapping,
}

impl ProxyState {
    pub(super) fn as_str(&self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Draining { .. } => "draining",
            Self::ProbingDrain { .. } => "probing_drain",
            Self::ProbingW1Tools { .. } => "probing_tools",
            Self::ReloadDeferred { .. } => "deferred",
            Self::Swapping => "swapping",
        }
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        match self {
            Self::Draining { deadline, .. }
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
        )
    }
}

pub(super) struct SwapInFlight {
    pub(super) started_at: Instant,
    pub(super) old_worker_pid: u32,
    pub(super) had_checkpoints: bool,
    pub(super) waiters: Vec<oneshot::Sender<ReloadOutcome>>,
    pub(super) task: JoinHandle<Result<SwappedWorker, String>>,
}

pub(super) struct ActiveWorker {
    pub(super) generation: u64,
    pub(super) stdin: Option<BoxAsyncWrite>,
    pub(super) pid: u32,
    pub(super) sha256: Option<String>,
    pub(super) file_stamp: Option<(u64, u128)>,
    pub(super) shutdown: WorkerShutdown,
    pub(super) reader_task: JoinHandle<()>,
}

pub(super) struct ProxyCtx<W> {
    pub(super) host_writer: W,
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
    pub(super) active_exited_during_swap: bool,
    pub(super) teardown_tasks: JoinSet<()>,
    pub(super) last_active_jobs: Option<u64>,
    pub(super) last_has_checkpoints: bool,
    pub(super) last_workspace_roots: Vec<String>,
    pub(super) last_active_roots: Vec<String>,
    pub(super) last_session_default_root: Option<String>,
    pub(super) last_ambiguous_session_roots: Vec<String>,
    pub(super) last_checkpoint_sessions: crate::session_helpers::CheckpointSessions,
    pub(super) last_drift_check: Instant,
    pub(super) crash_times: VecDeque<Instant>,
}

impl<W: AsyncWrite + Unpin> ProxyCtx<W> {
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
                .unwrap_or(0),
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

    pub(super) async fn send_to_host(&mut self, json: String) -> io::Result<()> {
        let fmt = self.host_wire_format();
        // A write may already be blocked when the reader observes EOF.
        tokio::select! {
            biased;
            result = write_framed(&mut self.host_writer, fmt, json) => result,
            () = async {
                self.host_input_closed.cancelled().await;
                tokio::time::sleep(MCP_OUTPUT_DRAIN_TIMEOUT).await;
            } => Err(io::Error::new(io::ErrorKind::TimedOut, "Supervisor output drain timed out [effects: unknown]")),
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
        while let Some(frame) = self.pending_host_queue.pop_front() {
            if let Err(failed_frame) = self.try_send_queued_frame(frame).await {
                self.pending_host_queue.push_front(failed_frame);
                return false;
            }
        }
        true
    }

    pub(super) async fn flush_queued_to_active(&mut self) -> io::Result<()> {
        if self.try_flush_queued_to_active().await {
            return Ok(());
        }
        self.recover_unexpected_worker_exit().await
    }

    pub(super) async fn try_send_queued_frame(
        &mut self,
        frame: QueuedHostFrame,
    ) -> Result<(), QueuedHostFrame> {
        if self
            .send_to_active_worker(frame.raw_json.clone())
            .await
            .is_err()
        {
            return Err(frame);
        }
        for k in frame.req_keys {
            self.in_flight_client_reqs.insert(k);
        }
        for k in frame.init_keys {
            self.pending_init_reqs.insert(k);
        }
        for k in frame.tools_list_keys {
            self.pending_tools_list_reqs.insert(k);
        }
        for k in frame.reply_on_cancel_keys {
            self.reply_on_cancel_reqs.insert(k);
        }
        Ok(())
    }

    pub(super) async fn send_queued_frame(&mut self, frame: QueuedHostFrame) -> io::Result<()> {
        if let Err(failed_frame) = self.try_send_queued_frame(frame).await {
            self.pending_host_queue.push_front(failed_frame);
            return self.recover_unexpected_worker_exit().await;
        }
        Ok(())
    }

    pub(super) async fn defer_reload_at_eof(&mut self) -> io::Result<()> {
        for request in self.followup_reloads.drain(..) {
            let _ = request.reply.send(ReloadOutcome::deferred(
                self.active.pid,
                self.last_active_jobs.unwrap_or(0),
                self.in_flight_client_reqs.len() as u64,
                0,
            ));
        }
        match std::mem::replace(&mut self.state, ProxyState::Running) {
            ProxyState::Draining {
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
            } => {
                reply_reload_waiters(
                    waiters,
                    ReloadOutcome::deferred(
                        self.active.pid,
                        self.last_active_jobs.unwrap_or(0),
                        self.in_flight_client_reqs.len() as u64,
                        started_at.elapsed().as_millis() as u64,
                    ),
                );
                self.flush_queued_to_active().await?;
            }
            ProxyState::Swapping => self.state = ProxyState::Swapping,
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
        let replies: Vec<_> = followups.into_iter().map(|r| r.reply).collect();
        reply_reload_waiters(
            replies,
            ReloadOutcome::failed(old_worker_pid, 0, elapsed_ms, error),
        );
    }

    pub(super) async fn fail_in_flight_requests_to_host(&mut self) -> io::Result<()> {
        let failed_ids: Vec<_> = self.in_flight_client_reqs.drain().collect();
        for key in failed_ids {
            let msg = jsonrpc_error_frame(
                &request_id_to_value(&key),
                -32603,
                "Internal error: agyrs worker exited unexpectedly; restarting",
            );
            self.send_to_host(msg).await?;
        }
        self.pending_init_reqs.clear();
        self.pending_tools_list_reqs.clear();
        self.reply_on_cancel_reqs.clear();
        if self.outbound_worker_reqs.len() > 256 {
            let cur_gen = self.active.generation;
            self.outbound_worker_reqs.retain(|_, (g, _)| *g == cur_gen);
        }
        Ok(())
    }

    pub(super) async fn shutdown(mut self) {
        if let Some(swap) = self.swap_in_flight.take() {
            swap.task.abort();
            reply_reload_waiters(
                swap.waiters,
                ReloadOutcome::failed(
                    swap.old_worker_pid,
                    0,
                    swap.started_at.elapsed().as_millis() as u64,
                    "supervisor shutting down",
                ),
            );
        }
        self.fail_followup_reloads(self.active.pid, 0, "supervisor shutting down");
        self.active.reader_task.abort();
        (self.active.shutdown)(self.active.stdin).await;
        let _ = tokio::time::timeout(Duration::from_secs(3), async {
            while self.teardown_tasks.join_next().await.is_some() {}
        })
        .await;
        if let Some(ctrl) = self.control.take() {
            ctrl.shutdown().await;
        }
    }
}

pub(super) fn reply_reload_waiters(
    waiters: Vec<oneshot::Sender<ReloadOutcome>>,
    outcome: ReloadOutcome,
) {
    for waiter in waiters {
        let _ = waiter.send(outcome.clone());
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
            host_writer: tokio::io::sink(),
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
                shutdown: Box::new(|_| Box::pin(async {})),
                reader_task: tokio::spawn(async {}),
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
            active_exited_during_swap: false,
            teardown_tasks: JoinSet::new(),
            last_active_jobs: None,
            last_has_checkpoints: false,
            last_workspace_roots: Vec::new(),
            last_active_roots: Vec::new(),
            last_session_default_root: None,
            last_ambiguous_session_roots: Vec::new(),
            last_checkpoint_sessions: Default::default(),
            last_drift_check: Instant::now(),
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

        ctx.active.reader_task.abort();
    }
}
