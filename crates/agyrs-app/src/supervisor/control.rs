//! Named Pipe control server for `agyrs reload` and discovery registration.

use agyrs_core::paths::canonicalize_best_effort;
use agyrs_mcp::ipc::{
    FrameReadError, IPC_PROTOCOL_VERSION, MAX_IPC_FRAME_BYTES, constant_time_eq,
    ensure_private_dir, generate_session_token, now_unix_ms, read_bounded_ndjson_line_buf,
    resolve_ipc_runtime_dir, write_ndjson_value,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs;
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{Duration, Instant, timeout};
use tokio_util::sync::CancellationToken;

pub(super) const SUPERVISOR_DISCOVERY_PREFIX: &str = "supervisor-";
const MAX_CONTROL_CONNS: usize = 8;
pub(super) const DEFAULT_RELOAD_TIMEOUT_MS: u64 = 20_000;
const DEFAULT_SERVER_RELOAD_TIMEOUT_MS: u64 = 22_000;
pub(super) const MIN_RELOAD_TIMEOUT_MS: u64 = 200;
pub(super) const MAX_RELOAD_TIMEOUT_MS: u64 = 60_000;
pub(super) const PIPE_CONNECT_BUDGET_MS: u64 = 300;
pub(super) const RELOAD_USAGE: &str = "\
Usage: agyrs reload [--plugin-dir DIR] [--timeout-ms N] [--json] [--status]
       agyrs reload [--plugin-dir DIR] [--timeout-ms N] [--json] [--force] [--expected-sha256 HEX]
       agyrs reload [--plugin-dir DIR] [--timeout-ms N] [--json] [--force] --codex-version VERSION --expected-sha256 HEX

Only sessions started with --hot-reload or AGYRS_HOT_RELOAD=1 can reload.
  --status             Read state only. Incompatible with --force, --codex-version and --expected-sha256.
  --plugin-dir DIR     Select the original supervisor directory or the active worker directory.
  --codex-version VER  Switch managed Codex workers to X.Y.Z-local.REVISION.h<12 hex digits>.
                       Defaults to all versions in the current agyrs-local/agyrs cache.
  --expected-sha256 HEX  Require 64 hex digits. Mandatory for --codex-version.
  --force              Reload even if the requested SHA matches the active worker.
  --timeout-ms N       Wait 200 to 60000 ms per supervisor (default 20000).
  --json               Emit per-supervisor results and counts.";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupervisorDiscoveryRecord {
    pub version: u32,
    pub pid: u32,
    pub endpoint: String,
    pub token: String,
    /// Original supervisor image, retained when the worker changes packages.
    pub exe_path: String,
    #[serde(default)]
    pub plugin_root: Option<String>,
    pub worker_pid: u32,
    #[serde(default)]
    pub worker_sha256: Option<String>,
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_creation_100ns: Option<u64>,
}

impl SupervisorDiscoveryRecord {
    pub(super) fn from_json_str(raw: &str) -> Option<Self> {
        let rec: Self = serde_json::from_str(raw).ok()?;
        if rec.version != IPC_PROTOCOL_VERSION
            || rec.endpoint.trim().is_empty()
            || rec.token.len() < 16
        {
            return None;
        }
        Some(rec)
    }
}

pub struct ReloadRequest {
    pub expected_sha256: Option<String>,
    pub force: bool,
    pub reply: oneshot::Sender<ReloadOutcome>,
}

impl ReloadRequest {
    pub(super) fn matches(&self, sha256: Option<&str>) -> bool {
        self.expected_sha256.as_deref().is_none_or(|expected| {
            sha256.is_some_and(|actual| actual.eq_ignore_ascii_case(expected))
        })
    }

    pub(super) fn complete(self, mut outcome: ReloadOutcome, active_sha: Option<&str>) {
        // Coalescing the operation must never coalesce distinct build requirements.
        if outcome.ok && outcome.status != "deferred" && !self.matches(active_sha) {
            outcome.ok = false;
            outcome.status = "failed";
            outcome.error = Some(format!(
                "requested SHA-256 {} does not match active worker {}",
                self.expected_sha256.as_deref().unwrap_or_default(),
                active_sha.unwrap_or("unknown"),
            ));
        }
        outcome.requested_sha = self.expected_sha256;
        outcome.active_sha = active_sha.map(str::to_owned);
        let _ = self.reply.send(outcome);
    }
}

pub struct StatusRequest {
    pub reply: oneshot::Sender<StatusOutcome>,
}

pub enum ControlCommand {
    Reload(ReloadRequest),
    ReloadCodex {
        version: String,
        request: ReloadRequest,
    },
    Status(StatusRequest),
}

#[derive(Debug, Clone, Serialize)]
pub struct ReloadOutcome {
    pub ok: bool,
    pub status: &'static str,
    pub pid: u32,
    pub old_worker_pid: u32,
    pub new_worker_pid: Option<u32>,
    pub requested_sha: Option<String>,
    pub active_sha: Option<String>,
    pub active_jobs: u64,
    pub running_foreground: u64,
    pub checkpoints_reset: bool,
    pub elapsed_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl ReloadOutcome {
    pub fn failed(
        old_worker_pid: u32,
        running_foreground: u64,
        elapsed_ms: u64,
        error: impl Into<String>,
    ) -> Self {
        Self {
            ok: false,
            status: "failed",
            pid: std::process::id(),
            old_worker_pid,
            new_worker_pid: None,
            requested_sha: None,
            active_sha: None,
            active_jobs: 0,
            running_foreground,
            checkpoints_reset: false,
            elapsed_ms,
            error: Some(error.into()),
        }
    }

    pub fn deferred(
        old_worker_pid: u32,
        active_jobs: u64,
        running_foreground: u64,
        elapsed_ms: u64,
    ) -> Self {
        Self {
            ok: true,
            status: "deferred",
            pid: std::process::id(),
            old_worker_pid,
            new_worker_pid: None,
            requested_sha: None,
            active_sha: None,
            active_jobs,
            running_foreground,
            checkpoints_reset: false,
            elapsed_ms,
            error: None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct StatusOutcome {
    pub ok: bool,
    pub pid: u32,
    pub state: &'static str,
    pub worker_pid: u32,
    pub worker_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codex_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_jobs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub running_foreground: Option<u64>,
    pub reload_pending: bool,
    #[cfg(test)]
    #[serde(skip)]
    pub output_capacity: usize,
    #[cfg(test)]
    #[serde(skip)]
    pub queued_frames: usize,
}

/// Active supervisor Named Pipe control listener and `supervisor-<pid>.json` registration.
pub struct SupervisorControl {
    discovery_path: PathBuf,
    record: Arc<Mutex<SupervisorDiscoveryRecord>>,
    stop: CancellationToken,
    task: Option<JoinHandle<()>>,
}

impl SupervisorControl {
    pub async fn start(
        target_exe: &Path,
        plugin_root: Option<&Path>,
        worker_pid: u32,
        worker_sha256: Option<String>,
        cmd_tx: mpsc::Sender<ControlCommand>,
    ) -> io::Result<Self> {
        let runtime_dir = resolve_ipc_runtime_dir().ok_or_else(|| {
            io::Error::new(
                ErrorKind::NotFound,
                "unable to resolve private IPC runtime directory",
            )
        })?;
        ensure_private_dir(&runtime_dir)?;

        let pid = std::process::id();
        let _ = agyrs_mcp::ipc::sweep_stale_discovery_files_with(
            &runtime_dir,
            &[SUPERVISOR_DISCOVERY_PREFIX, "session-"],
            pid,
            now_unix_ms(),
            super::reload_cli::is_owned_process_record_alive,
        );
        let token = generate_session_token();
        let endpoint = format!(r"\\.\pipe\agyrs-sup-{pid}-{}", &token[..8]);
        let first_pipe = ServerOptions::new()
            .first_pipe_instance(true)
            .reject_remote_clients(true)
            .create(&endpoint)?;

        let discovery_path = runtime_dir.join(format!("{SUPERVISOR_DISCOVERY_PREFIX}{pid}.json"));
        let record = SupervisorDiscoveryRecord {
            version: IPC_PROTOCOL_VERSION,
            pid,
            endpoint: endpoint.clone(),
            token: token.clone(),
            exe_path: canonicalize_best_effort(target_exe)
                .to_string_lossy()
                .into_owned(),
            plugin_root: plugin_root
                .map(|p| canonicalize_best_effort(p).to_string_lossy().into_owned()),
            worker_pid,
            worker_sha256,
            created_at_ms: now_unix_ms(),
            process_creation_100ns: agyrs_win32::win32::process_creation_time_100ns(pid),
        };
        write_discovery_atomic(&discovery_path, &record).await?;

        let shared_record = Arc::new(Mutex::new(record));
        let stop = CancellationToken::new();
        let listener_stop = stop.clone();
        let sem = Arc::new(Semaphore::new(MAX_CONTROL_CONNS));
        let token_arc: Arc<str> = Arc::from(token);

        let task = tokio::spawn(async move {
            let mut current_pipe = first_pipe;
            let mut backoff = agyrs_core::background::PanicBackoff::default();
            while backoff
                .retry_after_panic(
                    "reload listener",
                    &listener_stop,
                    run_accept_loop(&endpoint, &mut current_pipe, &token_arc, &cmd_tx, &sem),
                )
                .await
            {}
        });

        Ok(Self {
            discovery_path,
            record: shared_record,
            stop,
            task: Some(task),
        })
    }

    pub async fn update_worker(
        &self,
        worker_pid: u32,
        worker_sha256: Option<String>,
        codex_root: Option<&Path>,
    ) {
        let root = codex_root.map(|p| canonicalize_best_effort(p).to_string_lossy().into_owned());
        let snapshot = {
            let mut guard = self.record.lock();
            guard.worker_pid = worker_pid;
            guard.worker_sha256 = worker_sha256;
            if root.is_some() {
                guard.plugin_root = root;
            }
            guard.clone()
        };
        if let Err(err) = write_discovery_atomic(&self.discovery_path, &snapshot).await {
            eprintln!("Warning: could not update supervisor discovery record: {err}");
        }
    }

    pub async fn shutdown(mut self) {
        self.stop.cancel();
        if let Some(task) = self.task.take() {
            let _ = timeout(Duration::from_secs(2), task).await;
        }
        let _ = fs::remove_file(&self.discovery_path);
    }
}

impl Drop for SupervisorControl {
    fn drop(&mut self) {
        self.stop.cancel();
        if let Some(task) = self.task.take() {
            task.abort();
        }
        let _ = fs::remove_file(&self.discovery_path);
    }
}

async fn write_discovery_atomic(path: &Path, record: &SupervisorDiscoveryRecord) -> io::Result<()> {
    let Some(parent) = path.parent() else {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "discovery file has no parent directory",
        ));
    };
    ensure_private_dir(parent)?;
    let bytes = serde_json::to_vec(record).map_err(io::Error::other)?;
    let tmp_name = format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("supervisor"),
        now_unix_ms()
    );
    let tmp_path = parent.join(tmp_name);
    let write_res = (|| -> io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp_path)?;
        file.write_all(&bytes)?;
        file.flush()
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    let mut delay_ms = 5;
    loop {
        match fs::rename(&tmp_path, path) {
            Ok(()) => return Ok(()),
            Err(err) if matches!(err.raw_os_error(), Some(5 | 32 | 33)) && delay_ms <= 40 => {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                delay_ms *= 2;
            }
            Err(err) => {
                let _ = fs::remove_file(&tmp_path);
                return Err(err);
            }
        }
    }
}

async fn next_pipe<T>(mut create: impl FnMut() -> io::Result<T>) -> T {
    let mut delay_ms = 10;
    loop {
        match create() {
            Ok(pipe) => return pipe,
            Err(err) => {
                if delay_ms == 10 {
                    eprintln!("Warning: retrying supervisor control pipe creation: {err}");
                }
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                delay_ms = (delay_ms * 2).min(1000);
            }
        }
    }
}

async fn run_accept_loop(
    endpoint: &str,
    current_pipe: &mut NamedPipeServer,
    token: &Arc<str>,
    cmd_tx: &mpsc::Sender<ControlCommand>,
    sem: &Arc<Semaphore>,
) {
    loop {
        let connected = current_pipe.connect().await.is_ok();
        // Keep an instance alive while retrying so the endpoint never disappears.
        // The listener's outer cancellation token interrupts both connect and sleep.
        let next = next_pipe(|| {
            ServerOptions::new()
                .reject_remote_clients(true)
                .create(endpoint)
        })
        .await;
        let stream = std::mem::replace(current_pipe, next);
        if connected && let Ok(permit) = Arc::clone(sem).try_acquire_owned() {
            let tok = Arc::clone(token);
            let tx = cmd_tx.clone();
            tokio::spawn(async move {
                let _permit = permit;
                handle_control_conn(stream, &tok, &tx).await;
            });
        }
    }
}

#[tokio::test]
async fn transient_pipe_creation_failure_keeps_the_listener_alive() {
    let mut attempts = 0;
    let result = next_pipe(|| {
        attempts += 1;
        if attempts == 1 {
            Err(io::Error::other("busy"))
        } else {
            Ok(attempts)
        }
    })
    .await;
    assert_eq!(result, 2);
}

pub(super) fn resolve_reload_wait_timeout(req: &Value) -> Duration {
    let ms = req
        .get("timeout_ms")
        .and_then(Value::as_u64)
        .map(|raw| raw.clamp(MIN_RELOAD_TIMEOUT_MS, MAX_RELOAD_TIMEOUT_MS))
        .unwrap_or(DEFAULT_SERVER_RELOAD_TIMEOUT_MS);
    Duration::from_millis(ms)
}

pub(super) async fn handle_control_conn<S>(
    stream: S,
    expected_token: &str,
    cmd_tx: &mpsc::Sender<ControlCommand>,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half);
    let line = match timeout(
        Duration::from_secs(5),
        read_bounded_ndjson_line_buf(&mut reader, MAX_IPC_FRAME_BYTES),
    )
    .await
    {
        Ok(Ok(Some(line))) => line,
        Ok(Err(FrameReadError::TooLarge)) => {
            let _ = write_ndjson_value(
                &mut write_half,
                &json!({"ok": false, "status": "failed", "error": "control request exceeds frame limit"}),
            )
            .await;
            return;
        }
        _ => return,
    };

    let Ok(req) = serde_json::from_str::<Value>(&line) else {
        let _ = write_ndjson_value(
            &mut write_half,
            &json!({"ok": false, "status": "failed", "error": "invalid JSON control frame"}),
        )
        .await;
        return;
    };
    if req.get("v").and_then(Value::as_u64) != Some(u64::from(IPC_PROTOCOL_VERSION)) {
        let _ = write_ndjson_value(
            &mut write_half,
            &json!({"ok": false, "status": "failed", "error": "unsupported control version"}),
        )
        .await;
        return;
    }
    let Some(token) = req.get("token").and_then(Value::as_str) else {
        let _ = write_ndjson_value(
            &mut write_half,
            &json!({"ok": false, "status": "failed", "error": "missing token"}),
        )
        .await;
        return;
    };
    if !constant_time_eq(token, expected_token) {
        let _ = write_ndjson_value(
            &mut write_half,
            &json!({"ok": false, "status": "failed", "error": "unauthorized"}),
        )
        .await;
        return;
    }

    let op = req.get("op").and_then(Value::as_str).unwrap_or("");
    let resp = match op {
        "reload" | "reload_codex" => {
            let expected_sha256 = req
                .get("expected_sha256")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let force = req.get("force").and_then(Value::as_bool).unwrap_or(false);
            let wait_timeout = resolve_reload_wait_timeout(&req);
            let started = Instant::now();
            let (tx, rx) = oneshot::channel();
            let request = ReloadRequest {
                expected_sha256,
                force,
                reply: tx,
            };
            let command = if op == "reload_codex" {
                let version = req
                    .get("codex_version")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if let Err(error) =
                    super::codex::validate(version, request.expected_sha256.as_deref())
                {
                    let _ = write_ndjson_value(
                        &mut write_half,
                        &json!({"ok": false, "status": "failed", "error": error}),
                    )
                    .await;
                    return;
                }
                ControlCommand::ReloadCodex {
                    version: version.to_owned(),
                    request,
                }
            } else {
                ControlCommand::Reload(request)
            };
            let send_res = cmd_tx
                .send_timeout(command, wait_timeout.min(Duration::from_secs(1)))
                .await;
            if send_res.is_err() {
                json!({"ok": false, "status": "failed", "error": "supervisor shutting down"})
            } else {
                let remaining = wait_timeout.saturating_sub(started.elapsed());
                match timeout(remaining, rx).await {
                    Ok(Ok(outcome)) => serde_json::to_value(&outcome)
                        .unwrap_or_else(|_| json!({"ok": false, "status": "failed"})),
                    _ => {
                        json!({"ok": false, "status": "failed", "error": "reload request timed out"})
                    }
                }
            }
        }
        "status" => {
            let (tx, rx) = oneshot::channel();
            if cmd_tx
                .send_timeout(
                    ControlCommand::Status(StatusRequest { reply: tx }),
                    Duration::from_secs(1),
                )
                .await
                .is_err()
            {
                json!({"ok": false, "error": "supervisor shutting down"})
            } else {
                match timeout(Duration::from_secs(5), rx).await {
                    Ok(Ok(outcome)) => {
                        serde_json::to_value(&outcome).unwrap_or_else(|_| json!({"ok": false}))
                    }
                    _ => json!({"ok": false, "error": "status request timed out"}),
                }
            }
        }
        other => json!({"ok": false, "status": "failed", "error": format!("unknown op: {other}")}),
    };
    let _ = write_ndjson_value(&mut write_half, &resp).await;
}
