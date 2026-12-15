mod reap;

use crate::types::{LspDetectedServer, LspError, LspLanguage};
use agyrs_core::mcp_proto::{ContentLengthFrame, read_content_length_frame};
use agyrs_core::paths::{
    canonicalize_best_effort, file_uri_to_path, path_to_file_uri, strip_windows_verbatim,
    to_posix_path,
};
use agyrs_win32::win32::spawn_in_job;
use parking_lot::Mutex;
pub(crate) use reap::TransportRegistry;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader, BufWriter};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::{Notify, mpsc, oneshot, watch};

const MAX_LSP_FRAME_BYTES: usize = 16 * 1024 * 1024;
const STDERR_RING_LIMIT: usize = 64;
const WRITE_QUEUE_CAPACITY: usize = 128;
const NOTIFY_WRITE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Default)]
pub struct PublishedUriDiagnostics {
    pub version: Option<i64>,
    pub raw_items: Vec<Value>,
    pub sequence: u64,
}

struct WriteCommand {
    frame: Vec<u8>,
    deadline: tokio::time::Instant,
    ack: Option<oneshot::Sender<Result<(), LspError>>>,
}

type PendingRequests = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, LspError>>>>>;

struct PendingRequest<'a> {
    transport: &'a LspTransport,
    id: u64,
}

impl Drop for PendingRequest<'_> {
    fn drop(&mut self) {
        // A reply (including an RPC error) has already removed its sender. A
        // remaining sender means the timeout or the caller cancelled this future.
        if self.transport.pending.lock().remove(&self.id).is_some() && !self.transport.is_dead() {
            let msg = json!({
                "jsonrpc": "2.0", "method": "$/cancelRequest", "params": { "id": self.id }
            });
            if let Ok(frame) = encode_lsp_frame(&msg) {
                // Preserve request/cancel order on the one framed writer. Drop
                // cannot wait for a blocked server or create an unbounded task.
                let _ = self.transport.write_tx.try_send(WriteCommand {
                    frame,
                    deadline: tokio::time::Instant::now() + NOTIFY_WRITE_TIMEOUT,
                    ack: None,
                });
            }
        }
    }
}

#[derive(Default)]
struct WorkProgress {
    indexing: HashSet<String>,
    flycheck: HashSet<String>,
    flycheck_completed: bool,
    last_activity: Option<tokio::time::Instant>,
}

impl WorkProgress {
    fn update(&mut self, language: LspLanguage, token: String, value: &Value) {
        match value["kind"].as_str() {
            Some("begin") => {
                let title = value["title"].as_str().unwrap_or_default();
                if language == LspLanguage::Rust
                    && (token.contains("flycheck")
                        || title.starts_with("cargo check")
                        || title.starts_with("cargo clippy"))
                {
                    self.flycheck.insert(token);
                    return;
                }
                self.indexing.insert(token);
            }
            Some("report") if self.indexing.contains(&token) => {}
            Some("end") if self.flycheck.remove(&token) => {
                self.flycheck_completed = true;
                return;
            }
            Some("end") if self.indexing.remove(&token) => {}
            _ => return,
        }
        self.last_activity = Some(tokio::time::Instant::now());
    }
}

pub struct LspTransport {
    server_name: String,
    language: LspLanguage,
    pid: Option<u32>,
    is_shell_wrapper: bool,
    write_tx: mpsc::Sender<WriteCommand>,
    next_id: AtomicU64,
    pending: PendingRequests,
    diagnostics: Arc<Mutex<HashMap<String, PublishedUriDiagnostics>>>,
    superseded_uris: Mutex<HashMap<String, String>>,
    diag_seq: Arc<AtomicU64>,
    workspace_folders: Value,
    diag_notify: Arc<Notify>,
    progress: Mutex<WorkProgress>,
    saw_progress: Arc<AtomicBool>,
    progress_notify: Arc<Notify>,
    stderr_ring: Arc<Mutex<VecDeque<String>>>,
    died_at: OnceLock<Instant>,
    reap_result: watch::Sender<Option<bool>>,
    writer_handle: Mutex<Option<tokio::task::JoinHandle<()>>>,
    job: Mutex<Option<reap::JobTree>>,
}

impl LspTransport {
    pub fn spawn(detected: &LspDetectedServer) -> Result<Arc<Self>, LspError> {
        let is_shell_wrapper = detected.unwrapped_shim.is_none()
            && detected
                .program
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| {
                    n.eq_ignore_ascii_case("cmd.exe") || n.eq_ignore_ascii_case("cmd")
                });
        let mut cmd = Command::new(&detected.program);
        #[cfg(windows)]
        if is_shell_wrapper
            && let Some(c_pos) = detected
                .args
                .iter()
                .position(|a| a.eq_ignore_ascii_case("/c"))
            && c_pos + 2 == detected.args.len()
            && detected.args[c_pos + 1].starts_with('"')
            && detected.args[c_pos + 1].ends_with('"')
        {
            cmd.args(&detected.args[..=c_pos]);
            cmd.raw_arg(&detected.args[c_pos + 1]);
        } else {
            cmd.args(&detected.args);
        }
        #[cfg(not(windows))]
        cmd.args(&detected.args);
        cmd.current_dir(&detected.project_root)
            .env("NO_COLOR", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let (mut child, job) = spawn_in_job(&mut cmd).map_err(|err| LspError::SpawnFailed {
            server: detected.server_name.clone(),
            reason: err.to_string(),
        })?;
        let pid = child.id();
        let stdin = child.stdin.take().ok_or_else(|| LspError::SpawnFailed {
            server: detected.server_name.clone(),
            reason: "missing piped stdin".to_string(),
        })?;
        let stdout = child.stdout.take().ok_or_else(|| LspError::SpawnFailed {
            server: detected.server_name.clone(),
            reason: "missing piped stdout".to_string(),
        })?;
        let stderr = child.stderr.take().ok_or_else(|| LspError::SpawnFailed {
            server: detected.server_name.clone(),
            reason: "missing piped stderr".to_string(),
        })?;

        let (write_tx, write_rx) = mpsc::channel(WRITE_QUEUE_CAPACITY);
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let diagnostics = Arc::new(Mutex::new(HashMap::new()));
        let diag_seq = Arc::new(AtomicU64::new(0));
        let folder_name = detected
            .project_root
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("workspace");
        let workspace_folders = match path_to_file_uri(&detected.project_root) {
            Some(root_uri) => json!([{ "uri": root_uri, "name": folder_name }]),
            None => Value::Null,
        };
        let diag_notify = Arc::new(Notify::new());
        let saw_progress = Arc::new(AtomicBool::new(false));
        let progress_notify = Arc::new(Notify::new());
        let stderr_ring = Arc::new(Mutex::new(VecDeque::with_capacity(STDERR_RING_LIMIT)));

        let transport = Arc::new(Self {
            server_name: detected.server_name.clone(),
            language: detected.language,
            pid,
            is_shell_wrapper,
            write_tx,
            next_id: AtomicU64::new(1),
            pending,
            diagnostics,
            superseded_uris: Mutex::new(HashMap::new()),
            diag_seq,
            workspace_folders,
            diag_notify,
            progress: Mutex::default(),
            saw_progress,
            progress_notify,
            stderr_ring,
            died_at: OnceLock::new(),
            reap_result: watch::Sender::new(None),
            writer_handle: Mutex::new(None),
            job: Mutex::new(Some(reap::JobTree::new(job))),
        });

        let writer_h = spawn_stdin_writer(stdin, write_rx, Arc::clone(&transport));
        *transport.writer_handle.lock() = Some(writer_h);
        spawn_stdout_reader(stdout, child, Arc::clone(&transport));
        spawn_stderr_reader(stderr, Arc::clone(&transport));
        Ok(transport)
    }

    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    pub fn is_dead(&self) -> bool {
        self.died_at.get().is_some()
    }

    pub fn died_at(&self) -> Option<Instant> {
        self.died_at.get().copied()
    }

    pub fn is_reaped(&self) -> bool {
        *self.reap_result.borrow() == Some(true)
    }

    pub fn active_progress_count(&self) -> usize {
        self.progress.lock().indexing.len()
    }

    pub fn last_progress_at(&self) -> Option<tokio::time::Instant> {
        self.progress.lock().last_activity
    }

    pub fn flycheck_pending(&self) -> bool {
        let progress = self.progress.lock();
        self.language == LspLanguage::Rust
            && (!progress.flycheck_completed || !progress.flycheck.is_empty())
    }

    pub fn saw_progress(&self) -> bool {
        self.saw_progress.load(Ordering::Acquire)
    }

    pub fn progress_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.progress_notify)
    }

    pub fn diag_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.diag_notify)
    }

    pub fn get_published_diagnostics(&self, uri: &str) -> Option<PublishedUriDiagnostics> {
        let key = normalize_uri_key(uri);
        self.diagnostics.lock().get(&key).cloned()
    }

    pub fn clear_published_diagnostics(&self, uri: &str) {
        self.diagnostics.lock().remove(&normalize_uri_key(uri));
    }

    /// Returns cached `publishDiagnostics` if strictly newer than `max_stale_seq`; otherwise
    /// removes any stale entry (`sequence <= max_stale_seq`) so discarded errors cannot resurface.
    pub fn take_fresh_or_discard_stale_published_diagnostics(
        &self,
        uri: &str,
        max_stale_seq: u64,
    ) -> Option<PublishedUriDiagnostics> {
        let key = normalize_uri_key(uri);
        let mut map = self.diagnostics.lock();
        match map.get(&key) {
            Some(entry) if entry.sequence > max_stale_seq => Some(entry.clone()),
            Some(_) => {
                map.remove(&key);
                None
            }
            None => None,
        }
    }

    /// Records that `old_uri` was closed and replaced by `new_uri` under the same normalized key
    /// (e.g. a Windows case-only rename `Foo.ts` -> `foo.ts`), preventing unversioned empty
    /// clear notifications for `old_uri` from clobbering diagnostics for `new_uri`.
    pub(crate) fn mark_superseded_uri(&self, old_uri: &str, new_uri: &str) {
        let old_key = normalize_uri_key(old_uri);
        let new_key = normalize_uri_key(new_uri);
        let old_exact = exact_case_uri_key(old_uri);
        let new_exact = exact_case_uri_key(new_uri);
        if old_key == new_key && old_exact != new_exact {
            self.superseded_uris.lock().insert(new_key, old_exact);
        }
    }

    pub(crate) fn clear_superseded_uri(&self, uri: &str) {
        let key = normalize_uri_key(uri);
        self.superseded_uris.lock().remove(&key);
    }

    pub(crate) fn clear_superseded_uri_if_matches(&self, uri: &str) {
        let key = normalize_uri_key(uri);
        let exact = exact_case_uri_key(uri);
        let mut map = self.superseded_uris.lock();
        if map
            .get(&key)
            .is_some_and(|old_exact| old_exact.as_str() == exact.as_str())
        {
            map.remove(&key);
        }
    }

    pub fn diagnostic_sequence(&self) -> u64 {
        self.diag_seq.load(Ordering::Relaxed)
    }

    pub fn recent_stderr(&self) -> String {
        let guard = self.stderr_ring.lock();
        guard.iter().cloned().collect::<Vec<_>>().join("\n")
    }

    pub async fn notify(&self, method: &str, params: Value) -> Result<(), LspError> {
        if self.is_dead() {
            return Err(LspError::Protocol {
                method: method.to_string(),
                message: format!("LSP server {} has exited", self.server_name),
            });
        }
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        self.write_before(
            &payload,
            method,
            tokio::time::Instant::now() + NOTIFY_WRITE_TIMEOUT,
            NOTIFY_WRITE_TIMEOUT,
        )
        .await
    }

    pub async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, LspError> {
        let deadline = tokio::time::Instant::now() + timeout;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.pending.lock();
            if self.is_dead() {
                return Err(LspError::Protocol {
                    method: method.to_string(),
                    message: format!("LSP server {} has exited", self.server_name),
                });
            }
            pending.insert(id, tx);
        }
        let _pending = PendingRequest {
            transport: self,
            id,
        };

        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        self.write_before(&payload, method, deadline, timeout)
            .await?;

        match tokio::time::timeout_at(deadline, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(LspError::Protocol {
                method: method.to_string(),
                message: format!(
                    "LSP server {} closed response channel ({})",
                    self.server_name,
                    self.recent_stderr()
                ),
            }),
            Err(_) => Err(LspError::Timeout {
                method: method.to_string(),
                timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
            }),
        }
    }

    pub async fn shutdown(&self) {
        if !self.is_dead() {
            if let Some(tree) = self.job.lock().as_mut() {
                tree.remember_members();
            }
            let _ = self
                .request("shutdown", Value::Null, Duration::from_millis(1_500))
                .await;
            let _ =
                tokio::time::timeout(Duration::from_millis(300), self.notify("exit", Value::Null))
                    .await;
        }
        self.abort_writer();
        if !self.is_dead() {
            let wait_ms = if self.is_shell_wrapper { 150 } else { 500 };
            self.wait_for_reap(Duration::from_millis(wait_ms)).await;
        }
        if !self.is_reaped() {
            self.force_kill_now();
            self.wait_for_reap(reap::REAP_TIMEOUT).await;
        }
    }

    pub fn force_kill_now(&self) {
        self.mark_dead();
        self.abort_writer();
    }

    fn abort_writer(&self) {
        if let Some(handle) = self.writer_handle.lock().take() {
            handle.abort();
        }
    }

    async fn write_before(
        &self,
        msg: &Value,
        method: &str,
        deadline: tokio::time::Instant,
        timeout: Duration,
    ) -> Result<(), LspError> {
        let timed_out = || LspError::Timeout {
            method: method.to_owned(),
            timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
        };
        match tokio::time::timeout_at(deadline, self.write_json(msg, deadline)).await {
            Ok(Err(LspError::Io(e))) if e.kind() == std::io::ErrorKind::TimedOut => {
                Err(timed_out())
            }
            Ok(result) => result,
            Err(_) => {
                // The writer may have sent a partial frame. Retire this transport before reuse.
                self.mark_dead();
                self.abort_writer();
                Err(timed_out())
            }
        }
    }

    async fn write_json(
        &self,
        msg: &Value,
        deadline: tokio::time::Instant,
    ) -> Result<(), LspError> {
        let frame = encode_lsp_frame(msg)?;
        let (ack_tx, ack_rx) = oneshot::channel();
        self.write_tx
            .send(WriteCommand {
                frame,
                deadline,
                ack: Some(ack_tx),
            })
            .await
            .map_err(|_| LspError::Protocol {
                method: "write".to_string(),
                message: format!("LSP server {} stdin closed", self.server_name),
            })?;
        ack_rx.await.map_err(|_| LspError::Protocol {
            method: "write".to_string(),
            message: format!("LSP server {} writer terminated", self.server_name),
        })?
    }

    async fn enqueue_server_reply(&self, msg: &Value) {
        let Ok(frame) = encode_lsp_frame(msg) else {
            return;
        };
        let deadline = tokio::time::Instant::now() + NOTIFY_WRITE_TIMEOUT;
        let cmd = WriteCommand {
            frame,
            deadline,
            ack: None,
        };
        if tokio::time::timeout_at(deadline, self.write_tx.send(cmd))
            .await
            .is_err()
        {
            self.mark_dead();
            self.abort_writer();
        }
    }

    fn mark_dead(&self) {
        self.died_at.get_or_init(|| {
            let at = Instant::now();
            self.terminate_job();
            at
        });
        let waiters: Vec<_> = self.pending.lock().drain().map(|(_, tx)| tx).collect();
        for tx in waiters {
            let _ = tx.send(Err(LspError::Protocol {
                method: "transport".to_string(),
                message: format!("LSP server {} terminated", self.server_name),
            }));
        }
        *self.progress.lock() = WorkProgress::default();
        self.diag_notify.notify_waiters();
        self.progress_notify.notify_waiters();
    }

    async fn handle_message(&self, msg: Value) {
        let has_id = msg.get("id").is_some() && !msg["id"].is_null();
        let method = msg.get("method").and_then(|v| v.as_str());

        match (has_id, method) {
            (true, None) => {
                if let Some(id) = msg["id"].as_u64()
                    && let Some(tx) = self.pending.lock().remove(&id)
                {
                    if let Some(err) = msg.get("error") {
                        let code = err.get("code").and_then(|c| c.as_i64()).unwrap_or(-32603);
                        let message = err
                            .get("message")
                            .and_then(|m| m.as_str())
                            .unwrap_or("LSP error")
                            .to_string();
                        let _ = tx.send(Err(LspError::Rpc { code, message }));
                    } else {
                        let _ = tx.send(Ok(msg.get("result").cloned().unwrap_or(Value::Null)));
                    }
                }
            }
            (true, Some(req_method)) => {
                if req_method == "window/workDoneProgress/create" {
                    self.saw_progress.store(true, Ordering::Release);
                    self.progress_notify.notify_waiters();
                }
                let req_id = msg["id"].clone();
                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                let reply = build_server_request_reply(
                    req_id,
                    req_method,
                    &params,
                    &self.workspace_folders,
                    self.language,
                );
                self.enqueue_server_reply(&reply).await;
            }
            (false, Some(notif_method)) => {
                let params = msg.get("params").unwrap_or(&Value::Null);
                self.handle_notification(notif_method, params);
            }
            (false, None) => {}
        }
    }

    fn handle_notification(&self, method: &str, params: &Value) {
        match method {
            "textDocument/publishDiagnostics" => {
                let Some(uri) = params.get("uri").and_then(|v| v.as_str()) else {
                    return;
                };
                let version = params.get("version").and_then(|v| v.as_i64());
                let Some(raw_items) = params.get("diagnostics").and_then(Value::as_array) else {
                    return;
                };
                let key = normalize_uri_key(uri);
                if version.is_none() && raw_items.is_empty() {
                    let exact = exact_case_uri_key(uri);
                    if self
                        .superseded_uris
                        .lock()
                        .get(&key)
                        .is_some_and(|old_exact| old_exact.as_str() == exact.as_str())
                    {
                        return;
                    }
                }
                let seq = self.diag_seq.fetch_add(1, Ordering::Relaxed) + 1;
                self.diagnostics.lock().insert(
                    key,
                    PublishedUriDiagnostics {
                        version,
                        raw_items: raw_items.clone(),
                        sequence: seq,
                    },
                );
                self.diag_notify.notify_waiters();
            }
            "$/progress" => {
                let token = params.get("token").map(|t| match t {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                });
                let kind = params
                    .get("value")
                    .and_then(|v| v.get("kind"))
                    .and_then(|k| k.as_str());
                if let Some(token) = token {
                    self.progress
                        .lock()
                        .update(self.language, token, &params["value"]);
                }
                if matches!(kind, Some("begin" | "end")) {
                    self.saw_progress.store(true, Ordering::Release);
                    self.progress_notify.notify_waiters();
                }
                self.diag_notify.notify_waiters();
            }
            _ => {}
        }
    }
}

pub(crate) fn normalize_uri_key(raw: &str) -> String {
    normalize_uri_key_for_platform(raw, cfg!(windows))
}

fn normalize_uri_key_for_platform(raw: &str, case_insensitive: bool) -> String {
    if let Some(path) = file_uri_to_path(raw) {
        let normalized = if let (Some(parent), Some(leaf)) = (path.parent(), path.file_name()) {
            let canon_parent = strip_windows_verbatim(canonicalize_best_effort(parent));
            let parent_norm = to_posix_path(&canon_parent.to_string_lossy());
            let leaf_str = leaf.to_string_lossy();
            if parent_norm.ends_with('/') {
                format!("{parent_norm}{leaf_str}")
            } else {
                format!("{parent_norm}/{leaf_str}")
            }
        } else {
            let canon = strip_windows_verbatim(canonicalize_best_effort(&path));
            to_posix_path(&canon.to_string_lossy())
        };
        return if case_insensitive {
            normalized.to_ascii_lowercase()
        } else {
            normalized
        };
    }
    if case_insensitive {
        raw.to_ascii_lowercase()
    } else {
        raw.to_string()
    }
}

fn exact_case_uri_key(raw: &str) -> String {
    if let Some(path) = file_uri_to_path(raw) {
        let posix = to_posix_path(&path.to_string_lossy());
        let bytes = posix.as_bytes();
        if bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && bytes[2] == b'/'
        {
            let mut norm = String::with_capacity(posix.len());
            norm.push(bytes[0].to_ascii_lowercase() as char);
            norm.push_str(&posix[1..]);
            return norm;
        }
        return posix;
    }
    raw.to_string()
}

fn build_server_request_reply(
    id: Value,
    method: &str,
    params: &Value,
    workspace_folders: &Value,
    language: LspLanguage,
) -> Value {
    match method {
        "window/workDoneProgress/create"
        | "client/registerCapability"
        | "client/unregisterCapability" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": Value::Null,
        }),
        "workspace/configuration" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": crate::configuration::workspace_configuration(language, params),
        }),
        "workspace/workspaceFolders" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": workspace_folders,
        }),
        "workspace/applyEdit" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "applied": false,
                "failureReason": "managed by agyrs CAS apply_edits",
            },
        }),
        _ => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32601,
                "message": format!("Unsupported server request: {method}"),
            },
        }),
    }
}

fn encode_lsp_frame(msg: &Value) -> Result<Vec<u8>, LspError> {
    let body = serde_json::to_vec(msg).map_err(|err| LspError::Protocol {
        method: "serialize".to_string(),
        message: err.to_string(),
    })?;
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    let mut frame = Vec::with_capacity(header.len() + body.len());
    frame.extend_from_slice(header.as_bytes());
    frame.extend_from_slice(&body);
    Ok(frame)
}

fn spawn_stdin_writer(
    stdin: ChildStdin,
    mut rx: mpsc::Receiver<WriteCommand>,
    transport: Arc<LspTransport>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut writer = BufWriter::new(stdin);
        while let Some(cmd) = rx.recv().await {
            // Keep this deadline with the frame even when its requester drops the ACK.
            let write_res = tokio::time::timeout_at(cmd.deadline, async {
                if tokio::time::Instant::now() >= cmd.deadline {
                    return Err(std::io::ErrorKind::TimedOut.into());
                }
                writer.write_all(&cmd.frame).await?;
                writer.flush().await
            })
            .await
            .unwrap_or_else(|_| Err(std::io::ErrorKind::TimedOut.into()));
            match write_res {
                Ok(()) => {
                    if let Some(ack) = cmd.ack {
                        let _ = ack.send(Ok(()));
                    }
                }
                Err(err) => {
                    transport.mark_dead();
                    if let Some(ack) = cmd.ack {
                        let _ = ack.send(Err(LspError::Io(err)));
                    }
                    while let Ok(pending) = rx.try_recv() {
                        if let Some(ack) = pending.ack {
                            let _ = ack.send(Err(LspError::Protocol {
                                method: "write".to_string(),
                                message: format!(
                                    "LSP server {} stdin closed",
                                    transport.server_name
                                ),
                            }));
                        }
                    }
                    break;
                }
            }
        }
    })
}

fn spawn_stdout_reader(stdout: ChildStdout, mut child: Child, transport: Arc<LspTransport>) {
    tokio::spawn(async move {
        let mut reader = BufReader::new(stdout);
        let read = async {
            while let Ok(Some(msg)) = read_lsp_frame(&mut reader).await {
                transport.handle_message(msg).await;
            }
        };
        // Descendants may inherit stdout. Conversely, EOF can precede process
        // exit. In both cases keep the same OS wait alive through forced cleanup.
        let wait = child.wait();
        tokio::pin!(wait);
        let status = tokio::select! {
            biased;
            () = read => {
                transport.force_kill_now();
                wait.await
            }
            status = &mut wait => status,
        };
        transport.finish_reap(status).await;
    });
}

fn spawn_stderr_reader(stderr: ChildStderr, transport: Arc<LspTransport>) {
    tokio::spawn(async move {
        let mut reader = BufReader::new(stderr);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
                    if !trimmed.is_empty() {
                        let mut ring = transport.stderr_ring.lock();
                        if ring.len() >= STDERR_RING_LIMIT {
                            ring.pop_front();
                        }
                        ring.push_back(trimmed);
                    }
                }
            }
        }
    });
}

async fn read_lsp_frame<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
) -> Result<Option<Value>, LspError> {
    let body = match read_content_length_frame(reader, MAX_LSP_FRAME_BYTES, 8192).await? {
        ContentLengthFrame::Eof => return Ok(None),
        ContentLengthFrame::Message(body) => body,
        ContentLengthFrame::UnexpectedEof => {
            return Err(LspError::Protocol {
                method: "read_frame".to_string(),
                message: "Unexpected EOF while reading LSP headers".to_string(),
            });
        }
        ContentLengthFrame::InvalidHeader(message) => {
            return Err(LspError::Protocol {
                method: "read_frame".to_string(),
                message,
            });
        }
        ContentLengthFrame::TooLarge(len) => {
            return Err(LspError::Protocol {
                method: "read_frame".to_string(),
                message: format!("LSP frame size {len} exceeds 16 MiB limit"),
            });
        }
    };
    let val = serde_json::from_slice::<Value>(&body).map_err(|err| LspError::Protocol {
        method: "read_frame".to_string(),
        message: format!("Invalid JSON in LSP frame: {err}"),
    })?;
    Ok(Some(val))
}

#[cfg(test)]
mod uri_key_tests {
    use super::{exact_case_uri_key, normalize_uri_key, normalize_uri_key_for_platform};

    #[test]
    fn normalize_uri_key_folds_full_path_case_on_windows_and_preserves_case_otherwise() {
        let upper = "file:///D:/Repo/src/MyComponent.ts";
        let lower = "file:///d:/repo/src/mycomponent.ts";

        // Windows semantics: full path (drive, parent dirs, and leaf filename) is lowercased.
        let win_upper = normalize_uri_key_for_platform(upper, true);
        let win_lower = normalize_uri_key_for_platform(lower, true);
        assert_eq!(win_upper, win_lower);
        assert!(
            win_upper.ends_with("/repo/src/mycomponent.ts"),
            "expected full lowercased path, got {win_upper}"
        );

        // Non-Windows semantics: parent and leaf preserve original casing.
        let posix_upper = normalize_uri_key_for_platform(upper, false);
        let posix_lower = normalize_uri_key_for_platform(lower, false);
        assert_ne!(posix_upper, posix_lower);
        assert!(
            posix_upper.ends_with("/MyComponent.ts"),
            "expected preserved leaf case, got {posix_upper}"
        );
        assert!(
            posix_lower.ends_with("/mycomponent.ts"),
            "expected preserved leaf case, got {posix_lower}"
        );

        // Fallback non-file / non-drive URI branch follows the same platform case rule.
        let raw_upper = "file:///home/User/Repo/src/MyComponent.ts";
        let raw_lower = "file:///home/user/repo/src/mycomponent.ts";
        assert_eq!(
            normalize_uri_key_for_platform(raw_upper, true),
            normalize_uri_key_for_platform(raw_lower, true)
        );
        assert_eq!(normalize_uri_key_for_platform(raw_upper, false), raw_upper);
        assert_ne!(
            normalize_uri_key_for_platform(raw_upper, false),
            normalize_uri_key_for_platform(raw_lower, false)
        );

        // Active platform behavior through normalize_uri_key directly.
        if cfg!(windows) {
            assert_eq!(normalize_uri_key(upper), normalize_uri_key(lower));
            assert_eq!(normalize_uri_key(raw_upper), normalize_uri_key(raw_lower));
        } else {
            assert_ne!(normalize_uri_key(upper), normalize_uri_key(lower));
            assert_ne!(normalize_uri_key(raw_upper), normalize_uri_key(raw_lower));
        }

        // Exact-case helper distinguishes leaf casing while folding only drive-letter case.
        assert_eq!(
            exact_case_uri_key("file:///D:/Repo/src/Foo.ts"),
            exact_case_uri_key("file:///d:/Repo/src/Foo.ts")
        );
        assert_ne!(
            exact_case_uri_key("file:///D:/Repo/src/Foo.ts"),
            exact_case_uri_key("file:///D:/Repo/src/foo.ts")
        );
    }
}

#[cfg(all(test, windows))]
mod write_timeout_tests {
    use super::LspTransport;
    use crate::types::{LspDetectedServer, LspError, LspLanguage};
    use agyrs_win32::win32::{is_same_process_alive, process_creation_time_100ns};
    use serde_json::{Value, json};
    use std::{sync::Arc, time::Duration};
    fn spawn_blocked_peer() -> Arc<LspTransport> {
        // Keep both pipes open without writing headers or consuming stdin.
        // ping.exe starts stdout with CRLF, which is an invalid empty LSP header.
        let server = LspDetectedServer {
            language: LspLanguage::Rust,
            server_name: "blocked-stdin".into(),
            program: "node.exe".into(),
            args: vec!["-e".into(), "setTimeout(() => {}, 30000)".into()],
            project_root: std::env::temp_dir(),
            unwrapped_shim: None,
            tsserver_path: None,
        };
        LspTransport::spawn(&server).expect("spawn peer that never reads stdin")
    }

    #[tokio::test(flavor = "current_thread")]
    async fn force_kill_waits_for_os_exit_and_job_accounting_before_marking_reaped() {
        let transport = spawn_blocked_peer();
        let pid = transport.pid().expect("blocked peer PID");
        let created = process_creation_time_100ns(pid).expect("blocked peer creation time");
        assert_eq!(
            transport
                .job
                .lock()
                .as_ref()
                .expect("live peer job")
                .job
                .active_processes()
                .expect("query live job members"),
            1
        );
        transport.force_kill_now();
        assert!(transport.is_dead());
        // No yield yet: even if Windows has already exited the process, the
        // OS waiter has not been polled by this single-threaded runtime.
        assert!(!transport.is_reaped());
        transport.shutdown().await;
        assert!(transport.is_reaped());
        assert!(!is_same_process_alive(pid, created));
    }

    #[tokio::test]
    async fn failed_termination_closes_job_without_claiming_verified_reap() {
        let transport = spawn_blocked_peer();
        let pid = transport.pid().expect("blocked peer PID");
        let created = process_creation_time_100ns(pid).expect("blocked peer creation time");
        transport.handle_termination_failure(std::io::Error::other("injected termination failure"));
        assert!(transport.job.lock().is_none());
        transport.wait_for_reap(Duration::from_secs(3)).await;
        assert_eq!(*transport.reap_result.borrow(), Some(false));
        assert!(!transport.is_reaped());
        assert!(!is_same_process_alive(pid, created));
    }

    #[tokio::test]
    async fn cancelled_request_releases_pending_id_and_stalled_frame_still_expires() {
        let transport = spawn_blocked_peer();
        {
            let request = transport.request(
                "test/cancelled",
                Value::String("x".repeat(1024 * 1024)),
                Duration::from_millis(350),
            );
            tokio::pin!(request);
            // Poll through enqueue to the ACK wait, then drop the request.
            tokio::select! {
                biased;
                reply = &mut request => panic!("expected blocked stdin: {reply:?}"),
                () = std::future::ready(()) => {}
            }
            assert_eq!(transport.pending.lock().len(), 1);
        }
        let pending_after_drop = transport.pending.lock().len();
        let closed =
            tokio::time::timeout(Duration::from_secs(3), transport.write_tx.closed()).await;
        let dead = transport.is_dead();
        transport.force_kill_now();
        assert_eq!(pending_after_drop, 0);
        assert!(
            closed.is_ok() && dead,
            "writer must retire after caller cancellation"
        );
    }

    #[tokio::test]
    async fn stalled_server_reply_retires_writer_without_ack_waiter() {
        let transport = spawn_blocked_peer();
        transport
            .enqueue_server_reply(&json!({"result": "x".repeat(1024 * 1024)}))
            .await;
        let closed =
            tokio::time::timeout(Duration::from_secs(4), transport.write_tx.closed()).await;
        let dead = transport.is_dead();
        transport.force_kill_now();
        assert!(
            closed.is_ok() && dead,
            "server-initiated replies must obey a deadline"
        );
    }

    #[tokio::test]
    async fn request_deadline_includes_blocked_stdin_and_retires_writer() {
        let transport = spawn_blocked_peer();
        let budget = Duration::from_millis(150);
        let started = tokio::time::Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(3),
            transport.request("test", Value::String("x".repeat(1024 * 1024)), budget),
        )
        .await;
        let elapsed = started.elapsed();
        let dead = transport.is_dead();
        let pending = transport.pending.lock().len();
        transport.shutdown().await;
        assert!(
            matches!(result, Ok(Err(LspError::Timeout { .. }))),
            "{result:?}"
        );
        assert!(
            elapsed >= budget,
            "write stopped before the deadline: {elapsed:?}"
        );
        assert!(dead);
        assert_eq!(pending, 0);
    }
}
