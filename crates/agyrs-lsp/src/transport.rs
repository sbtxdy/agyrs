use crate::types::{LspDetectedServer, LspError};
use agyrs_core::paths::{
    canonicalize_best_effort, file_uri_to_path, path_to_file_uri, to_posix_path,
};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader, BufWriter};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::{Mutex as AsyncMutex, Notify, oneshot};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const MAX_LSP_FRAME_BYTES: usize = 16 * 1024 * 1024;
const STDERR_RING_LIMIT: usize = 64;

#[derive(Debug, Clone, Default)]
pub struct PublishedUriDiagnostics {
    pub version: Option<i64>,
    pub raw_items: Vec<Value>,
    pub sequence: u64,
}

type PendingRequests = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, LspError>>>>>;

pub struct LspTransport {
    server_name: String,
    pid: Option<u32>,
    is_shell_wrapper: bool,
    stdin: Arc<AsyncMutex<BufWriter<ChildStdin>>>,
    next_id: AtomicU64,
    pending: PendingRequests,
    diagnostics: Arc<Mutex<HashMap<String, PublishedUriDiagnostics>>>,
    diag_seq: Arc<AtomicU64>,
    workspace_folders: Value,
    diag_notify: Arc<Notify>,
    progress_tokens: Arc<Mutex<HashSet<String>>>,
    saw_progress: Arc<AtomicBool>,
    progress_notify: Arc<Notify>,
    stderr_ring: Arc<Mutex<VecDeque<String>>>,
    dead: Arc<AtomicBool>,
    reader_handles: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    child: AsyncMutex<Child>,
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
        cmd.args(&detected.args)
            .current_dir(&detected.project_root)
            .env("NO_COLOR", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);

        let mut child = cmd.spawn().map_err(|err| LspError::SpawnFailed {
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

        let stdin_arc = Arc::new(AsyncMutex::new(BufWriter::new(stdin)));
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
        let progress_tokens = Arc::new(Mutex::new(HashSet::new()));
        let saw_progress = Arc::new(AtomicBool::new(false));
        let progress_notify = Arc::new(Notify::new());
        let stderr_ring = Arc::new(Mutex::new(VecDeque::with_capacity(STDERR_RING_LIMIT)));
        let dead = Arc::new(AtomicBool::new(false));

        let transport = Arc::new(Self {
            server_name: detected.server_name.clone(),
            pid,
            is_shell_wrapper,
            stdin: Arc::clone(&stdin_arc),
            next_id: AtomicU64::new(1),
            pending,
            diagnostics,
            diag_seq,
            workspace_folders,
            diag_notify,
            progress_tokens,
            saw_progress,
            progress_notify,
            stderr_ring,
            dead,
            reader_handles: Mutex::new(Vec::with_capacity(2)),
            child: AsyncMutex::new(child),
        });

        let stdout_h = spawn_stdout_reader(stdout, Arc::clone(&transport));
        let stderr_h = spawn_stderr_reader(stderr, Arc::clone(&transport));
        transport.reader_handles.lock().extend([stdout_h, stderr_h]);
        Ok(transport)
    }

    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    pub fn is_dead(&self) -> bool {
        self.dead.load(Ordering::Acquire)
    }

    pub fn active_progress_count(&self) -> usize {
        self.progress_tokens.lock().len()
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
        self.write_json(&payload).await
    }

    pub async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, LspError> {
        if self.is_dead() {
            return Err(LspError::Protocol {
                method: method.to_string(),
                message: format!("LSP server {} has exited", self.server_name),
            });
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().insert(id, tx);

        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        if let Err(err) = self.write_json(&payload).await {
            self.pending.lock().remove(&id);
            return Err(err);
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(LspError::Protocol {
                method: method.to_string(),
                message: format!(
                    "LSP server {} closed response channel ({})",
                    self.server_name,
                    self.recent_stderr()
                ),
            }),
            Err(_) => {
                self.pending.lock().remove(&id);
                Err(LspError::Timeout {
                    method: method.to_string(),
                    timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
                })
            }
        }
    }

    pub async fn shutdown(&self) {
        if !self.is_dead() {
            let _ = self
                .request("shutdown", Value::Null, Duration::from_millis(1_500))
                .await;
            let _ = self.notify("exit", Value::Null).await;
        }
        self.mark_dead();
        let mut child = self.child.lock().await;
        let wait_ms = if self.is_shell_wrapper { 150 } else { 500 };
        let waited = tokio::time::timeout(Duration::from_millis(wait_ms), child.wait()).await;
        let exited_cleanly = matches!(waited, Ok(Ok(_)));
        if !exited_cleanly {
            let _ = child.start_kill();
            #[cfg(windows)]
            kill_windows_process_tree(self.pid);
            let _ = tokio::time::timeout(Duration::from_millis(300), child.wait()).await;
        } else if self.is_shell_wrapper {
            #[cfg(windows)]
            kill_windows_process_tree(self.pid);
        }
        self.abort_readers();
    }

    pub fn force_kill_now(&self) {
        self.mark_dead();
        if let Ok(mut child) = self.child.try_lock() {
            let _ = child.start_kill();
        }
        #[cfg(windows)]
        kill_windows_process_tree(self.pid);
        self.abort_readers();
    }

    fn abort_readers(&self) {
        let handles: Vec<_> = self.reader_handles.lock().drain(..).collect();
        for h in handles {
            h.abort();
        }
    }

    async fn write_json(&self, msg: &Value) -> Result<(), LspError> {
        let body = serde_json::to_vec(msg).map_err(|err| LspError::Protocol {
            method: "serialize".to_string(),
            message: err.to_string(),
        })?;
        let header = format!("Content-Length: {}\r\n\r\n", body.len());
        let mut stdin = self.stdin.lock().await;
        stdin.write_all(header.as_bytes()).await?;
        stdin.write_all(&body).await?;
        stdin.flush().await?;
        Ok(())
    }

    fn mark_dead(&self) {
        self.dead.store(true, Ordering::Release);
        let waiters: Vec<_> = self.pending.lock().drain().map(|(_, tx)| tx).collect();
        for tx in waiters {
            let _ = tx.send(Err(LspError::Protocol {
                method: "transport".to_string(),
                message: format!("LSP server {} terminated", self.server_name),
            }));
        }
        self.progress_tokens.lock().clear();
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
                );
                let _ = self.write_json(&reply).await;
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
                let seq = self.diag_seq.fetch_add(1, Ordering::Relaxed) + 1;
                self.diagnostics.lock().insert(
                    normalize_uri_key(uri),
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
                    let mut tokens = self.progress_tokens.lock();
                    match kind {
                        Some("begin") => {
                            tokens.insert(token);
                        }
                        Some("end") => {
                            tokens.remove(&token);
                        }
                        _ => {}
                    }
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

fn normalize_uri_key(raw: &str) -> String {
    if let Some(path) = file_uri_to_path(raw) {
        let canon = canonicalize_best_effort(&path);
        return to_posix_path(&canon.to_string_lossy()).to_ascii_lowercase();
    }
    raw.to_ascii_lowercase()
}

fn build_server_request_reply(
    id: Value,
    method: &str,
    params: &Value,
    workspace_folders: &Value,
) -> Value {
    match method {
        "window/workDoneProgress/create"
        | "client/registerCapability"
        | "client/unregisterCapability" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": Value::Null,
        }),
        "workspace/configuration" => {
            let count = params
                .get("items")
                .and_then(|v| v.as_array())
                .map_or(0, Vec::len);
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": vec![Value::Null; count],
            })
        }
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

fn spawn_stdout_reader(
    stdout: ChildStdout,
    transport: Arc<LspTransport>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut reader = BufReader::new(stdout);
        loop {
            match read_lsp_frame(&mut reader).await {
                Ok(Some(msg)) => {
                    transport.handle_message(msg).await;
                }
                Ok(None) | Err(_) => {
                    transport.mark_dead();
                    break;
                }
            }
        }
    })
}

fn spawn_stderr_reader(
    stderr: ChildStderr,
    transport: Arc<LspTransport>,
) -> tokio::task::JoinHandle<()> {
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
    })
}

#[cfg(windows)]
fn kill_windows_process_tree(pid: Option<u32>) {
    let Some(pid) = pid else {
        return;
    };
    use std::os::windows::process::CommandExt;
    let mut cmd = std::process::Command::new("taskkill");
    cmd.args(["/F", "/T", "/PID", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);
    let _ = cmd.status();
}

async fn read_lsp_frame<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
) -> Result<Option<Value>, LspError> {
    let mut content_length: Option<usize> = None;
    let mut header_line = String::new();
    let mut saw_any_header = false;

    loop {
        header_line.clear();
        let n = reader.read_line(&mut header_line).await?;
        if n == 0 {
            if !saw_any_header {
                return Ok(None);
            }
            return Err(LspError::Protocol {
                method: "read_frame".to_string(),
                message: "Unexpected EOF while reading LSP headers".to_string(),
            });
        }
        saw_any_header = true;
        let trimmed = header_line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((key, val)) = trimmed.split_once(':')
            && key.trim().eq_ignore_ascii_case("Content-Length")
        {
            let len = val
                .trim()
                .parse::<usize>()
                .map_err(|_| LspError::Protocol {
                    method: "read_frame".to_string(),
                    message: format!("Invalid Content-Length header: {val}"),
                })?;
            content_length = Some(len);
        }
    }

    let len = content_length.ok_or_else(|| LspError::Protocol {
        method: "read_frame".to_string(),
        message: "Missing Content-Length header in LSP frame".to_string(),
    })?;
    if len > MAX_LSP_FRAME_BYTES {
        return Err(LspError::Protocol {
            method: "read_frame".to_string(),
            message: format!("LSP frame size {len} exceeds 16 MiB limit"),
        });
    }
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).await?;
    let val = serde_json::from_slice::<Value>(&body).map_err(|err| LspError::Protocol {
        method: "read_frame".to_string(),
        message: format!("Invalid JSON in LSP frame: {err}"),
    })?;
    Ok(Some(val))
}
