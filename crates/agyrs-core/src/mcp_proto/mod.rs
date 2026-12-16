//! Bidirectional NDJSON / Content-Length stdio JSON-RPC 2.0 transport engine for MCP.
//!
//! Shared by `agyrs-mcp`, `agyrs-shell`, and `agyrs-app`. Supports arbitrary `AsyncBufRead` /
//! `AsyncWrite` streams, concurrent per-request execution with `notifications/cancelled` routing,
//! reverse Server → Client RPC (`roots/list`), and Server → Client notifications
//! (`notifications/progress`). Never writes logs to stdout.

mod dispatch;
mod framing;
mod inbound;
mod order;

pub use order::{CallQueue, CallTurn};

pub use dispatch::{META_PROTOCOL_VERSION_KEY, META_SERVER_INFO_KEY};
pub use framing::{
    BoundedLine, ContentLengthFrame, ReadFrame, WireFormat, read_bounded_line,
    read_content_length_frame, read_frame,
};
use inbound::Requests;
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use thiserror::Error;
use tokio::io::{AsyncBufRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

/// Checkpoint ownership by canonical root. An empty set records unresolved ownership.
pub type CheckpointSessions = BTreeMap<PathBuf, BTreeSet<String>>;
/// Callback emitting a single JSON-RPC notification frame (`method`, `params`).
pub type NotificationSink = Arc<dyn Fn(&str, Value) + Send + Sync>;

/// Modern MCP 2026-07-28 protocol revision supported via `server/discover` and request `_meta`.
pub const PROTOCOL_VERSION_2026: &str = "2026-07-28";
pub const SUPPORTED_PROTOCOL_VERSIONS: [&str; 4] =
    ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
pub const ALL_SUPPORTED_PROTOCOL_VERSIONS: [&str; 5] = [
    PROTOCOL_VERSION_2026,
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
];
pub const DEFAULT_PROTOCOL_VERSION: &str = "2025-03-26";
pub const DEFAULT_CACHE_TTL_MS: u64 = 3_600_000;

pub const JSONRPC_PARSE_ERROR: i64 = -32700;
pub const JSONRPC_INVALID_REQUEST: i64 = -32600;
pub const JSONRPC_METHOD_NOT_FOUND: i64 = -32601;
pub const JSONRPC_INVALID_PARAMS: i64 = -32602;
pub const JSONRPC_RESOURCE_NOT_FOUND: i64 = -32002;
pub const JSONRPC_UNSUPPORTED_PROTOCOL_VERSION: i64 = -32022;

/// Hard upper bound for a single incoming JSON-RPC frame (NDJSON line or `Content-Length` payload; 16 MiB, aligned with CLI stdin).
pub const MAX_MCP_FRAME_BYTES: usize = 16 * 1024 * 1024;
/// Time for cancelled handlers to finish, including the five-second rollback grace.
pub const MCP_REQUEST_DRAIN_TIMEOUT: Duration = Duration::from_secs(6);
/// Time for pending output to reach the reader after shutdown starts.
pub const MCP_OUTPUT_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
/// Internal supervisor notification. The next inline drainStatus acknowledges the gate.
pub const WORKER_IPC_PAUSE: &str = "notifications/agyrs/ipcPause";

/// Hashable key for JSON-RPC 2.0 request IDs distinguishing strings from integers.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RequestIdKey {
    String(String),
    Signed(i64),
    Unsigned(u64),
    Raw(String),
}

impl RequestIdKey {
    pub fn from_value(val: &Value) -> Option<Self> {
        match val {
            Value::String(s) => Some(Self::String(s.clone())),
            Value::Number(n) => Some(
                n.as_i64()
                    .map(Self::Signed)
                    .or_else(|| n.as_u64().map(Self::Unsigned))
                    .unwrap_or_else(|| Self::Raw(n.to_string())),
            ),
            _ => None,
        }
    }
}

/// JSON-RPC 2.0 protocol-level error returned by request handlers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Box<Value>>,
}

impl RpcError {
    fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn parse_error(msg: impl Into<String>) -> Self {
        Self::new(JSONRPC_PARSE_ERROR, msg)
    }
    pub fn invalid_request(msg: impl Into<String>) -> Self {
        Self::new(JSONRPC_INVALID_REQUEST, msg)
    }
    pub fn method_not_found(method: &str) -> Self {
        Self::new(
            JSONRPC_METHOD_NOT_FOUND,
            format!("Method not found: {method}"),
        )
    }
    pub fn invalid_params(msg: impl Into<String>) -> Self {
        Self::new(JSONRPC_INVALID_PARAMS, msg)
    }
    pub fn resource_not_found(msg: impl Into<String>) -> Self {
        Self::new(JSONRPC_RESOURCE_NOT_FOUND, msg)
    }
    pub fn unsupported_protocol_version(requested: &str) -> Self {
        Self {
            code: JSONRPC_UNSUPPORTED_PROTOCOL_VERSION,
            message: format!("Unsupported protocol version: {requested}"),
            data: Some(Box::new(json!({
                "supported": ALL_SUPPORTED_PROTOCOL_VERSIONS,
                "requested": requested,
            }))),
        }
    }

    pub fn to_json_error(&self) -> Value {
        match &self.data {
            Some(data) => json!({ "code": self.code, "message": self.message, "data": data }),
            None => json!({ "code": self.code, "message": self.message }),
        }
    }
}

/// Errors returned by outbound Server → Client JSON-RPC requests (`PeerHandle::send_request`).
#[derive(Debug, Clone, Error)]
pub enum RpcClientError {
    #[error("client RPC timed out")]
    Timeout,
    #[error("client RPC cancelled")]
    Cancelled,
    #[error("MCP transport closed")]
    Closed,
    #[error("client returned JSON-RPC error: {0}")]
    RemoteError(Value),
}

/// Per-request context handed to [`McpHandler::call_tool`].
#[derive(Clone)]
pub struct RequestContext {
    pub cancel: CancellationToken,
    pub progress_token: Option<Value>,
    pub peer: PeerHandle,
    pub modern_2026: bool,
    pub entered_at: std::time::Instant,
    pub turn: Option<CallTurn>,
}

/// Application-level MCP session handler invoked by [`PeerDriver`].
pub trait McpHandler: Send + Sync + 'static {
    fn on_client_info(&self, _name: &str) {}
    fn on_initialize(&self, client_supports_roots: bool, client_roots_list_changed: bool);
    fn on_initialized(&self) {}
    fn on_roots_list_changed(&self);
    fn on_protocol_era(&self, _modern_2026: bool) {}
    fn is_modern_2026(&self) -> bool {
        false
    }
    fn require_initialize_object_params(&self) -> bool {
        true
    }
    fn supports_2026_on_initialize(&self) -> bool {
        true
    }
    fn initialize_capabilities(&self) -> Value {
        json!({
            "tools": { "listChanged": false },
            "prompts": { "listChanged": false },
            "resources": { "subscribe": false, "listChanged": false },
        })
    }
    fn discover_capabilities(&self) -> Value {
        self.initialize_capabilities()
    }
    fn list_resources_cache(&self) -> Option<(u64, &'static str)> {
        Some((0, "private"))
    }
    fn is_public_resource(&self, uri: &str) -> bool {
        uri.starts_with("skill://")
    }
    /// Internal supervisor-only drain probe (active only when running as a hot-reload worker).
    fn drain_status(&self) -> Option<Value> {
        None
    }
    fn set_worker_ipc_paused(&self, _paused: bool) {}
    /// Apply session metadata before publishing roots. Legacy handlers must not acknowledge
    /// state they cannot restore.
    fn restore_worker_session(
        &self,
        _default_root: Option<PathBuf>,
        _ambiguous_roots: Vec<PathBuf>,
        _checkpoint_sessions: CheckpointSessions,
    ) -> Result<(), RpcError> {
        Err(RpcError::method_not_found("agyrs/restoreRoots"))
    }
    /// Internal supervisor-only workspace roots seed (active only in hot-reload worker mode).
    fn restore_worker_roots(
        &self,
        _workspace_roots: Vec<std::path::PathBuf>,
        _active_roots: Vec<std::path::PathBuf>,
    ) -> bool {
        false
    }
    fn list_tools(&self) -> Vec<Value>;
    fn list_tools_raw_json(&self) -> Option<&str> {
        None
    }
    fn list_tools_raw_json_2026(&self) -> Option<&str> {
        None
    }
    /// Called on the reader before spawning a handler. Only reserve a position,
    /// with no waiting, I/O or argument cloning on this path.
    fn reserve_tool_call(&self, _name: &str, _arguments: &Value) -> Option<CallTurn> {
        None
    }
    /// An accepted operation can return its final effects after explicit cancellation.
    fn report_cancelled_tool(&self, _name: &str, _arguments: &Value) -> bool {
        false
    }
    fn server_name(&self) -> &'static str {
        "agyrs"
    }
    fn server_version(&self) -> &'static str {
        env!("CARGO_PKG_VERSION")
    }
    fn prepare_arguments(&self, _name: &str, arguments: Value) -> Result<Value, RpcError> {
        match arguments {
            Value::Null => Ok(json!({})),
            Value::Object(_) => Ok(arguments),
            _ => Err(RpcError::invalid_params(
                "tools/call params.arguments must be an object.",
            )),
        }
    }
    fn instructions(&self) -> Option<Cow<'_, str>> {
        None
    }
    fn list_prompts(&self) -> Value {
        json!({ "prompts": [] })
    }
    fn get_prompt(&self, name: &str) -> Result<Value, RpcError> {
        Err(RpcError::invalid_params(format!("Prompt {name} not found")))
    }
    fn list_resources(&self) -> Value {
        json!({ "resources": [] })
    }
    fn list_resource_templates(&self) -> Value {
        json!({ "resourceTemplates": [] })
    }
    fn read_resource(&self, uri: &str) -> Result<Value, RpcError> {
        Err(RpcError::resource_not_found(format!(
            "Resource not found: {uri}"
        )))
    }
    fn read_resource_async<'a>(
        &'a self,
        uri: &'a str,
        _ctx: RequestContext,
    ) -> Pin<Box<dyn Future<Output = Result<Value, RpcError>> + Send + 'a>> {
        Box::pin(async move { self.read_resource(uri) })
    }
    fn call_tool(
        &self,
        name: String,
        arguments: Value,
        ctx: RequestContext,
    ) -> Pin<Box<dyn Future<Output = Value> + Send + '_>>;
}

type PendingMap = Mutex<HashMap<RequestIdKey, oneshot::Sender<Result<Value, Value>>>>;

struct PendingOutboundGuard {
    key: RequestIdKey,
    pending: Arc<PendingMap>,
}

impl Drop for PendingOutboundGuard {
    fn drop(&mut self) {
        let mut map = self.pending.lock();
        map.remove(&self.key);
    }
}

/// Cloneable handle for sending outbound notifications and Server → Client JSON-RPC requests
/// through the single serialized writer task.
#[derive(Clone)]
pub struct PeerHandle {
    format: Option<WireFormat>,
    session_header_framing: Arc<AtomicBool>,
    tx: mpsc::UnboundedSender<String>,
    next_outbound_id: Arc<AtomicU64>,
    pending_outbound: Arc<PendingMap>,
    shutdown: CancellationToken,
}

impl PeerHandle {
    /// Returns `true` once transport shutdown has begun.
    pub fn is_closed(&self) -> bool {
        self.shutdown.is_cancelled() || self.tx.is_closed()
    }

    /// Trigger transport shutdown (unblocks reader loop and cancels in-flight RPCs).
    pub fn shutdown(&self) {
        self.shutdown.cancel();
    }

    /// Clone the transport shutdown cancellation token.
    pub fn shutdown_token(&self) -> CancellationToken {
        self.shutdown.clone()
    }

    /// Enqueue a raw JSON-RPC message object using dual framing (`Content-Length` or NDJSON).
    pub(super) fn enqueue_value(&self, val: &Value) -> bool {
        match serde_json::to_string(val) {
            Ok(line) => self.enqueue_raw_frame(line),
            Err(_) => false,
        }
    }

    /// Enqueue an already-serialized JSON-RPC payload using the peer's active framing (`Content-Length` or NDJSON).
    pub(super) fn enqueue_raw_frame(&self, line: String) -> bool {
        let format = self.format.unwrap_or_else(|| {
            if self.session_header_framing.load(Ordering::Relaxed) {
                WireFormat::ContentLength
            } else {
                WireFormat::Ndjson
            }
        });
        self.tx.send(format.encode(line)).is_ok()
    }

    fn with_format(&self, format: WireFormat) -> Self {
        Self {
            format: Some(format),
            ..self.clone()
        }
    }

    /// Emit a Server → Client JSON-RPC notification (`method`, `params`), ignoring transport closure.
    pub fn send_notification(&self, method: &str, params: Value) {
        if self.is_closed() {
            return;
        }
        let msg = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        let _ = self.enqueue_value(&msg);
    }

    /// Build a [`NotificationSink`] bound to this peer and a specific request's cancellation token.
    pub fn notification_sink(&self, req_cancel: CancellationToken) -> NotificationSink {
        let peer = self.clone();
        Arc::new(move |method, params| {
            if !req_cancel.is_cancelled() {
                peer.send_notification(method, params);
            }
        })
    }

    /// Issue a Server → Client JSON-RPC request (e.g. `roots/list`) and await its matching response
    /// with bounded timeout and cancellation cleanup.
    pub async fn send_request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<Value, RpcClientError> {
        if self.shutdown.is_cancelled() {
            return Err(RpcClientError::Closed);
        }
        if cancel.is_cancelled() {
            return Err(RpcClientError::Cancelled);
        }

        let id_num = self.next_outbound_id.fetch_add(1, Ordering::Relaxed);
        let id_val = json!(id_num);
        let key = RequestIdKey::from_value(&id_val).expect("u64 JSON number is valid RequestIdKey");
        let (resp_tx, resp_rx) = oneshot::channel();

        {
            let mut pending = self.pending_outbound.lock();
            if self.shutdown.is_cancelled() {
                return Err(RpcClientError::Closed);
            }
            pending.insert(key.clone(), resp_tx);
        }
        let _guard = PendingOutboundGuard {
            key,
            pending: Arc::clone(&self.pending_outbound),
        };

        let frame = json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "method": method,
            "params": params,
        });
        if !self.enqueue_value(&frame) {
            return Err(RpcClientError::Closed);
        }

        tokio::select! {
            biased;
            res = resp_rx => match res {
                Ok(Ok(val)) => Ok(val),
                Ok(Err(err_val)) => Err(RpcClientError::RemoteError(err_val)),
                Err(_) => Err(RpcClientError::Closed),
            },
            () = self.shutdown.cancelled() => Err(RpcClientError::Closed),
            () = cancel.cancelled() => Err(RpcClientError::Cancelled),
            () = tokio::time::sleep(timeout) => Err(RpcClientError::Timeout),
        }
    }
}

pub(super) struct InFlightEntry {
    pub(super) seq: u64,
    pub(super) token: CancellationToken,
}

struct InFlightGuard {
    key: RequestIdKey,
    seq: u64,
    map: Arc<Mutex<HashMap<RequestIdKey, InFlightEntry>>>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let mut map = self.map.lock();
        if map.get(&self.key).is_some_and(|e| e.seq == self.seq) {
            map.remove(&self.key);
        }
    }
}

/// Transport runner paired with a [`PeerHandle`].
pub struct PeerDriver {
    peer: PeerHandle,
    rx: mpsc::UnboundedReceiver<String>,
}

/// Create a coupled `(PeerHandle, PeerDriver)` pair so session objects can hold [`PeerHandle`]
/// before the transport I/O loop begins.
pub fn create_peer() -> (PeerHandle, PeerDriver) {
    let (tx, rx) = mpsc::unbounded_channel();
    let peer = PeerHandle {
        format: None,
        session_header_framing: Arc::new(AtomicBool::new(false)),
        tx,
        next_outbound_id: Arc::new(AtomicU64::new(1)),
        pending_outbound: Arc::new(Mutex::new(HashMap::new())),
        shutdown: CancellationToken::new(),
    };
    let driver = PeerDriver {
        peer: peer.clone(),
        rx,
    };
    (peer, driver)
}

impl PeerDriver {
    /// Run the bidirectional dual-framing (`Content-Length` + NDJSON) JSON-RPC 2.0 loop until EOF, transport error, or shutdown.
    pub async fn run<R, W, H>(self, reader: R, writer: W, handler: Arc<H>) -> io::Result<()>
    where
        R: AsyncBufRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
        H: McpHandler,
    {
        self.run_with_output_shutdown(reader, writer, handler, CancellationToken::new())
            .await
    }

    /// If the owner process has exited, a surviving pipe reader may keep a write blocked
    /// indefinitely. Stop just the writer and let in-flight requests drain normally.
    pub async fn run_with_output_shutdown<R, W, H>(
        self,
        mut reader: R,
        writer: W,
        handler: Arc<H>,
        output_shutdown: CancellationToken,
    ) -> io::Result<()>
    where
        R: AsyncBufRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
        H: McpHandler,
    {
        let Self { peer, mut rx } = self;

        let writer_stop = CancellationToken::new();
        let writer_stop_clone = writer_stop.clone();
        let writer_shutdown = peer.shutdown.clone();
        let mut writer_task = tokio::spawn(async move {
            let mut writer = tokio::io::BufWriter::with_capacity(64 * 1024, writer);
            loop {
                let maybe_line = tokio::select! {
                    biased;
                    () = writer_stop_clone.cancelled() => {
                        rx.close();
                        rx.recv().await
                    }
                    line = rx.recv() => line,
                };
                let Some(first) = maybe_line else {
                    break;
                };
                // Coalesce immediately queued frames inside BufWriter and flush once.
                let mut write_res = writer.write_all(first.as_bytes()).await;
                if write_res.is_ok() {
                    while let Ok(extra) = rx.try_recv() {
                        write_res = writer.write_all(extra.as_bytes()).await;
                        if write_res.is_err() {
                            break;
                        }
                    }
                }
                if write_res.is_ok() {
                    write_res = writer.flush().await;
                }
                if let Err(err) = write_res {
                    writer_shutdown.cancel();
                    return Err(err);
                }
            }
            Ok::<(), io::Error>(())
        });

        let (active_tx, mut active_rx) = mpsc::channel::<()>(1);
        let mut requests = Requests::new(handler, peer.clone(), active_tx);
        let mut buf = Vec::new();
        let mut read_error = None;
        loop {
            buf.clear();
            let frame = tokio::select! {
                biased;
                () = peer.shutdown.cancelled() => break,
                result = read_frame(&mut reader, &mut buf, MAX_MCP_FRAME_BYTES) => result,
            };
            match frame {
                Ok(ReadFrame::Eof) => break,
                Ok(ReadFrame::Message(format)) => requests.receive(&buf, format).await,
                Ok(ReadFrame::Invalid(format, err)) => {
                    let _ = peer.with_format(format).enqueue_value(&json!({
                        "jsonrpc":"2.0", "id":Value::Null, "error":err.to_json_error(),
                    }));
                }
                Err(err) => {
                    read_error = Some(err);
                    break;
                }
            }
        }

        // Transport ended: cancelling `shutdown` automatically cancels every child `req_cancel` token.
        peer.shutdown.cancel();
        {
            let mut pending = peer.pending_outbound.lock();
            pending.clear();
        }

        drop(requests);
        // Keep the five-second rollback grace available to cancelled writes. A blocked
        // handler must not indefinitely hold the last already queued replies hostage.
        if tokio::time::timeout(MCP_REQUEST_DRAIN_TIMEOUT, active_rx.recv())
            .await
            .is_err()
        {
            read_error.get_or_insert_with(|| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "MCP request drain timed out after cancellation [effects: unknown]",
                )
            });
        }

        writer_stop.cancel();
        tokio::select! {
            biased;
            () = output_shutdown.cancelled() => writer_task.abort(),
            result = tokio::time::timeout(MCP_OUTPUT_DRAIN_TIMEOUT, &mut writer_task) => {
                match result {
                    Ok(Ok(Ok(()))) => {}
                    Ok(Ok(Err(err))) => { read_error.get_or_insert(err); }
                    Ok(Err(err)) => { read_error.get_or_insert_with(|| io::Error::other(err)); }
                    Err(_) => {
                        writer_task.abort();
                        read_error.get_or_insert_with(|| io::Error::new(io::ErrorKind::TimedOut, "MCP output drain timed out"));
                    }
                }
            }
        }

        match read_error {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}

fn route_client_response(pending_outbound: &PendingMap, obj: &Map<String, Value>) {
    let Some(key) = obj.get("id").and_then(RequestIdKey::from_value) else {
        return;
    };
    let sender = {
        let mut pending = pending_outbound.lock();
        pending.remove(&key)
    };
    let Some(tx) = sender else {
        return;
    };
    if let Some(err_val) = obj.get("error") {
        let _ = tx.send(Err(err_val.clone()));
    } else {
        let res_val = obj.get("result").cloned().unwrap_or(Value::Null);
        let _ = tx.send(Ok(res_val));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
    use tokio::sync::Notify;

    #[derive(Default)]
    struct StubHandler {
        first_entered: Notify,
        release_first: Notify,
        second_entered: Notify,
        second_cancelled: AtomicBool,
        second_done: Notify,
        worker_mode: AtomicBool,
        restored_roots: Mutex<Option<(Vec<std::path::PathBuf>, Vec<std::path::PathBuf>)>>,
    }

    impl McpHandler for StubHandler {
        fn on_initialize(&self, _client_supports_roots: bool, _client_roots_list_changed: bool) {}
        fn on_roots_list_changed(&self) {}
        fn restore_worker_roots(
            &self,
            workspace_roots: Vec<std::path::PathBuf>,
            active_roots: Vec<std::path::PathBuf>,
        ) -> bool {
            if !self.worker_mode.load(Ordering::Acquire) {
                return false;
            }
            *self.restored_roots.lock() = Some((workspace_roots, active_roots));
            true
        }
        fn list_tools(&self) -> Vec<Value> {
            Vec::new()
        }
        fn list_prompts(&self) -> Value {
            json!({ "prompts": [] })
        }
        fn get_prompt(&self, name: &str) -> Result<Value, RpcError> {
            Err(RpcError::invalid_params(format!("Prompt {name} not found")))
        }
        fn call_tool(
            &self,
            _name: String,
            arguments: Value,
            ctx: RequestContext,
        ) -> Pin<Box<dyn Future<Output = Value> + Send + '_>> {
            Box::pin(async move {
                match arguments.get("action").and_then(Value::as_str) {
                    Some("panic") => panic!("test dispatch panic"),
                    Some("hold_first") => {
                        self.first_entered.notify_one();
                        self.release_first.notified().await;
                        json!({ "content": [{ "type": "text", "text": "first-done" }] })
                    }
                    Some("wait_cancel") => {
                        self.second_entered.notify_one();
                        ctx.cancel.cancelled().await;
                        self.second_cancelled.store(true, Ordering::Release);
                        self.second_done.notify_one();
                        json!({ "content": [{ "type": "text", "text": "cancelled" }] })
                    }
                    _ => json!({ "content": [{ "type": "text", "text": "ok" }] }),
                }
            })
        }
    }

    async fn read_json_line<R: AsyncBufRead + Unpin>(reader: &mut R) -> Value {
        let mut line = String::new();
        let n = tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
            .await
            .expect("timed out reading JSON-RPC response")
            .expect("read error");
        assert!(n > 0, "unexpected EOF on peer transport");
        serde_json::from_str(line.trim()).expect("valid JSON-RPC frame")
    }

    #[tokio::test]
    async fn invalid_length_drain_reports_truncation_and_bounds_an_open_pipe() {
        let wire = b"Content-Length: 999999999\r\n\r\npartial";
        let mut buf = Vec::new();
        let truncated = read_frame(&mut &wire[..], &mut buf, 1024).await;
        assert!(matches!(truncated, Err(err) if err.kind() == io::ErrorKind::UnexpectedEof));

        let (mut tx, rx) = tokio::io::duplex(512);
        tx.write_all(wire).await.unwrap();
        let stalled = tokio::time::timeout(
            Duration::from_secs(4),
            read_frame(&mut BufReader::new(rx), &mut buf, 1024),
        )
        .await
        .expect("oversized payload drain must end even if the writer stays open");
        assert!(matches!(stalled, Err(err) if err.kind() == io::ErrorKind::TimedOut));
    }

    #[tokio::test]
    async fn eof_flushes_the_last_response_and_reports_a_stalled_writer() {
        let input = b"{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"ping\"}\n";
        let (rx, writer) = tokio::io::duplex(1024);
        let (_, driver) = create_peer();
        driver
            .run(&input[..], writer, Arc::new(StubHandler::default()))
            .await
            .unwrap();
        assert_eq!(read_json_line(&mut BufReader::new(rx)).await["id"], 7);
        let (_unread, writer) = tokio::io::duplex(1);
        let (_, driver) = create_peer();
        let result = tokio::time::timeout(
            Duration::from_secs(4),
            driver.run(&input[..], writer, Arc::new(StubHandler::default())),
        )
        .await
        .expect("bounded output shutdown");
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
    }

    #[tokio::test]
    async fn dual_framing_batch_and_tool_panic_preserve_connection() {
        let (client, server) = tokio::io::duplex(32 * 1024);
        let (read, write) = tokio::io::split(server);
        let (client_read, mut client_write) = tokio::io::split(client);
        let mut input = BufReader::new(client_read);
        let (_, driver) = create_peer();
        let serving = tokio::spawn(driver.run(
            BufReader::new(read),
            write,
            Arc::new(StubHandler::default()),
        ));
        let batch = json!([
            {"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"stub","arguments":{"action":"panic"}}},
            {"jsonrpc":"2.0","method":"notifications/initialized"},
            {"jsonrpc":"2.0","id":2,"method":"ping"}
        ]);
        client_write
            .write_all(
                WireFormat::ContentLength
                    .encode(batch.to_string())
                    .as_bytes(),
            )
            .await
            .expect("send batch");
        let mut header = String::new();
        input.read_line(&mut header).await.expect("reply header");
        let length: usize = header
            .trim()
            .strip_prefix("Content-Length: ")
            .expect("same reply framing")
            .parse()
            .expect("length");
        header.clear();
        input.read_line(&mut header).await.expect("separator");
        assert_eq!(header, "\r\n");
        let mut bytes = vec![0; length];
        input.read_exact(&mut bytes).await.expect("body");
        let replies: Value = serde_json::from_slice(&bytes).expect("valid batch response");
        assert_eq!(replies.as_array().expect("batch").len(), 2);
        assert_eq!(replies[0]["error"]["code"], -32603);
        assert_eq!(replies[1]["id"], 2);
        client_write
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"ping\"}\n")
            .await
            .expect("send NDJSON");
        assert_eq!(read_json_line(&mut input).await["id"], 3);
        drop(client_write);
        drop(input);
        serving.await.expect("server task").expect("clean close");
    }

    #[tokio::test]
    async fn read_bounded_line_rejects_oversized_frame_and_recovers_on_next_line() {
        let input = b"{\"too\":\"big_payload\"}\n{\"ok\":true}\n";
        let mut reader = BufReader::new(&input[..]);
        let mut buf = Vec::new();
        assert!(matches!(
            read_bounded_line(&mut reader, &mut buf, 16).await.unwrap(),
            BoundedLine::TooLarge
        ));
        buf.clear();
        assert!(matches!(
            read_bounded_line(&mut reader, &mut buf, 16).await.unwrap(),
            BoundedLine::Line
        ));
        assert_eq!(std::str::from_utf8(&buf).unwrap(), "{\"ok\":true}\n");
        buf.clear();
        assert!(matches!(
            read_bounded_line(&mut reader, &mut buf, 16).await.unwrap(),
            BoundedLine::Eof
        ));
    }

    #[tokio::test]
    async fn peer_driver_recovers_after_oversized_frame_with_32600_and_serves_next_request() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        let (client_read, mut client_write) = tokio::io::split(client_io);
        let mut client_reader = BufReader::new(client_read);

        let (_peer, driver) = create_peer();
        let handler = Arc::new(StubHandler::default());
        let driver_task = tokio::spawn(async move {
            driver
                .run(BufReader::new(server_read), server_write, handler)
                .await
        });

        // Stream a >16 MiB single NDJSON line in 64 KiB chunks to exceed MAX_MCP_FRAME_BYTES.
        client_write.write_all(b"{\"pad\":\"").await.unwrap();
        let chunk = vec![b'x'; 64 * 1024];
        for _ in 0..257 {
            client_write.write_all(&chunk).await.unwrap();
        }
        client_write.write_all(b"\"}\n").await.unwrap();

        // Immediately follow with a normal JSON-RPC request on the next line.
        client_write
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":42,\"method\":\"ping\",\"params\":{}}\n")
            .await
            .unwrap();
        client_write.flush().await.unwrap();

        let err_resp = read_json_line(&mut client_reader).await;
        assert_eq!(err_resp["id"], Value::Null);
        assert_eq!(err_resp["error"]["code"], json!(JSONRPC_INVALID_REQUEST));
        assert!(
            err_resp["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("16 MiB")),
            "unexpected oversized frame error: {err_resp}"
        );

        let ok_resp = read_json_line(&mut client_reader).await;
        assert_eq!(ok_resp["id"], json!(42));
        assert_eq!(ok_resp["result"], json!({}));
        assert!(ok_resp.get("error").is_none());

        client_write.shutdown().await.unwrap();
        drop(client_write);
        drop(client_reader);
        driver_task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn in_flight_guard_reusing_same_id_does_not_evict_newer_request() {
        // 1. Direct guard invariant: dropping an older seq guard must not remove a newer seq entry.
        let map: Arc<Mutex<HashMap<RequestIdKey, InFlightEntry>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let key = RequestIdKey::String("dup-id".to_string());
        {
            let mut m = map.lock();
            m.insert(
                key.clone(),
                InFlightEntry {
                    seq: 1,
                    token: CancellationToken::new(),
                },
            );
        }
        let guard_old = InFlightGuard {
            key: key.clone(),
            seq: 1,
            map: Arc::clone(&map),
        };
        {
            let mut m = map.lock();
            m.insert(
                key.clone(),
                InFlightEntry {
                    seq: 2,
                    token: CancellationToken::new(),
                },
            );
        }
        let guard_new = InFlightGuard {
            key: key.clone(),
            seq: 2,
            map: Arc::clone(&map),
        };

        drop(guard_old);
        assert_eq!(map.lock().get(&key).map(|e| e.seq), Some(2));
        drop(guard_new);
        assert!(map.lock().is_empty());

        // 2. End-to-end PeerDriver verification: completing an older request with reused id
        //    leaves the newer request cancellable via `notifications/cancelled`.
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        let (client_read, mut client_write) = tokio::io::split(client_io);
        let mut client_reader = BufReader::new(client_read);

        let (_peer, driver) = create_peer();
        let handler = Arc::new(StubHandler::default());
        let handler_run = Arc::clone(&handler);
        let driver_task = tokio::spawn(async move {
            driver
                .run(BufReader::new(server_read), server_write, handler_run)
                .await
        });

        let req1 = json!({
            "jsonrpc": "2.0",
            "id": "same-id",
            "method": "tools/call",
            "params": { "name": "exec", "arguments": { "action": "hold_first" } }
        });
        client_write
            .write_all(format!("{req1}\n").as_bytes())
            .await
            .unwrap();
        client_write.flush().await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), handler.first_entered.notified())
            .await
            .expect("first request must enter handler");

        let req2 = json!({
            "jsonrpc": "2.0",
            "id": "same-id",
            "method": "tools/call",
            "params": { "name": "exec", "arguments": { "action": "wait_cancel" } }
        });
        client_write
            .write_all(format!("{req2}\n").as_bytes())
            .await
            .unwrap();
        client_write.flush().await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), handler.second_entered.notified())
            .await
            .expect("second request must overwrite in_flight entry and enter handler");

        // Complete the older request and let its `InFlightGuard` drop.
        handler.release_first.notify_one();
        let first_resp = read_json_line(&mut client_reader).await;
        assert_eq!(first_resp["id"], json!("same-id"));
        assert_eq!(
            first_resp["result"]["content"][0]["text"],
            json!("first-done")
        );
        tokio::time::sleep(Duration::from_millis(20)).await;

        // Cancelling "same-id" must still reach the newer request.
        let cancel_note = json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": { "requestId": "same-id" }
        });
        client_write
            .write_all(format!("{cancel_note}\n").as_bytes())
            .await
            .unwrap();
        client_write.flush().await.unwrap();

        tokio::time::timeout(Duration::from_secs(5), handler.second_done.notified())
            .await
            .expect("newer request with reused id must receive cancellation");
        assert!(handler.second_cancelled.load(Ordering::Acquire));

        client_write.shutdown().await.unwrap();
        drop(client_write);
        drop(client_reader);
        driver_task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn pending_outbound_guard_clears_map_on_timeout_and_cancellation() {
        let (peer, _driver) = create_peer();

        // 1. Timeout cleans up pending_outbound.
        let err_timeout = peer
            .send_request(
                "roots/list",
                json!({}),
                Duration::from_millis(20),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(matches!(err_timeout, RpcClientError::Timeout));
        assert!(peer.pending_outbound.lock().is_empty());

        // 2. CancellationToken cancellation cleans up pending_outbound.
        let cancel = CancellationToken::new();
        let peer_req = peer.clone();
        let cancel_req = cancel.clone();
        let peer_watch = peer.clone();
        let cancel_watch = cancel.clone();
        let (cancel_res, ()) = tokio::join!(
            peer_req.send_request("roots/list", json!({}), Duration::from_secs(5), cancel_req),
            async move {
                for _ in 0..100 {
                    if !peer_watch.pending_outbound.lock().is_empty() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                assert_eq!(peer_watch.pending_outbound.lock().len(), 1);
                cancel_watch.cancel();
            }
        );
        assert!(matches!(cancel_res, Err(RpcClientError::Cancelled)));
        assert!(peer.pending_outbound.lock().is_empty());

        // 3. Dropping the in-flight future externally also triggers PendingOutboundGuard::drop.
        let dropped = tokio::time::timeout(
            Duration::from_millis(15),
            peer.send_request(
                "roots/list",
                json!({}),
                Duration::from_secs(5),
                CancellationToken::new(),
            ),
        )
        .await;
        assert!(dropped.is_err());
        assert!(peer.pending_outbound.lock().is_empty());
    }

    #[tokio::test]
    async fn restore_roots_accepts_worker_roots_and_validates_params() {
        let (client_io, server_io) = tokio::io::duplex(32 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        let (client_read, mut client_write) = tokio::io::split(client_io);
        let mut client_reader = BufReader::new(client_read);

        let (_peer, driver) = create_peer();
        let handler = Arc::new(StubHandler {
            worker_mode: AtomicBool::new(true),
            ..Default::default()
        });
        let handler_run = Arc::clone(&handler);
        let driver_task = tokio::spawn(async move {
            driver
                .run(BufReader::new(server_read), server_write, handler_run)
                .await
        });

        let req_valid = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "agyrs/restoreRoots",
            "params": {
                "workspace_roots": ["/ws/a", "/ws/b"],
                "active_roots": ["/ws/a"]
            }
        });
        client_write
            .write_all(format!("{req_valid}\n").as_bytes())
            .await
            .expect("send valid restoreRoots");
        client_write.flush().await.expect("flush");
        let resp1 = read_json_line(&mut client_reader).await;
        assert_eq!(resp1["id"], json!(1));
        assert_eq!(resp1["result"], json!({ "ok": true }));
        assert!(resp1.get("error").is_none());
        assert_eq!(
            *handler.restored_roots.lock(),
            Some((
                vec![
                    std::path::PathBuf::from("/ws/a"),
                    std::path::PathBuf::from("/ws/b"),
                ],
                vec![std::path::PathBuf::from("/ws/a")],
            ))
        );

        let req_nulls = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "agyrs/restoreRoots",
            "params": { "active_roots": null }
        });
        client_write
            .write_all(format!("{req_nulls}\n").as_bytes())
            .await
            .expect("send null restoreRoots");
        client_write.flush().await.expect("flush");
        let resp2 = read_json_line(&mut client_reader).await;
        assert_eq!(resp2["id"], json!(2));
        assert_eq!(resp2["result"], json!({ "ok": true }));
        assert_eq!(
            *handler.restored_roots.lock(),
            Some((Vec::new(), Vec::new()))
        );

        let req_omitted = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "agyrs/restoreRoots"
        });
        client_write
            .write_all(format!("{req_omitted}\n").as_bytes())
            .await
            .expect("send omitted params restoreRoots");
        client_write.flush().await.expect("flush");
        let resp3 = read_json_line(&mut client_reader).await;
        assert_eq!(resp3["id"], json!(3));
        assert_eq!(resp3["result"], json!({ "ok": true }));

        for (id, bad_params) in [
            (4, json!("not-an-object")),
            (5, json!({ "workspace_roots": "not-an-array" })),
            (6, json!({ "active_roots": [123] })),
            (7, json!({ "checkpoint_sessions": {"/ws/a": "invalid"} })),
            (8, json!({ "session_default_root": 42 })),
            (9, json!({ "ambiguous_session_roots": [null] })),
            (10, json!({ "checkpoint_sessions": null })),
        ] {
            let bad_req = json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "agyrs/restoreRoots",
                "params": bad_params
            });
            client_write
                .write_all(format!("{bad_req}\n").as_bytes())
                .await
                .expect("send invalid restoreRoots");
            client_write.flush().await.expect("flush");
            let err_resp = read_json_line(&mut client_reader).await;
            assert_eq!(err_resp["id"], json!(id));
            assert_eq!(err_resp["error"]["code"], json!(JSONRPC_INVALID_PARAMS));
        }

        client_write.shutdown().await.expect("shutdown");
        drop(client_write);
        drop(client_reader);
        driver_task.await.expect("driver join").expect("driver ok");
    }

    #[tokio::test]
    async fn restore_roots_rejects_non_worker_with_method_not_found() {
        let (client_io, server_io) = tokio::io::duplex(32 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        let (client_read, mut client_write) = tokio::io::split(client_io);
        let mut client_reader = BufReader::new(client_read);

        let (_peer, driver) = create_peer();
        let handler = Arc::new(StubHandler::default());
        let handler_run = Arc::clone(&handler);
        let driver_task = tokio::spawn(async move {
            driver
                .run(BufReader::new(server_read), server_write, handler_run)
                .await
        });

        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "agyrs/restoreRoots",
            "params": {
                "workspace_roots": ["/ws/a"],
                "active_roots": []
            }
        });
        client_write
            .write_all(format!("{req}\n").as_bytes())
            .await
            .expect("send restoreRoots");
        client_write.flush().await.expect("flush");
        let resp = read_json_line(&mut client_reader).await;
        assert_eq!(resp["id"], json!(1));
        assert!(resp.get("result").is_none());
        assert_eq!(resp["error"]["code"], json!(JSONRPC_METHOD_NOT_FOUND));
        assert!(handler.restored_roots.lock().is_none());

        client_write.shutdown().await.expect("shutdown");
        drop(client_write);
        drop(client_reader);
        driver_task.await.expect("driver join").expect("driver ok");
    }

    #[tokio::test]
    async fn duplicate_content_length_headers_are_rejected_by_framing_readers() {
        // 1. `read_content_length_frame` accepts a valid single header and rejects duplicate headers.
        let valid_input = b"Content-Length: 2\r\n\r\n{}";
        let mut valid_reader = BufReader::new(&valid_input[..]);
        match read_content_length_frame(&mut valid_reader, 1024, 4096)
            .await
            .expect("read valid frame")
        {
            ContentLengthFrame::Message(body) => assert_eq!(body, b"{}"),
            _ => panic!("expected valid ContentLengthFrame::Message"),
        }

        for raw in [
            b"Content-Length: 2\r\nContent-Length: 2\r\n\r\n{}".as_slice(),
            b"Content-Length: 2\r\ncontent-length: 99\r\n\r\n{}".as_slice(),
        ] {
            let mut reader = BufReader::new(raw);
            match read_content_length_frame(&mut reader, 1024, 4096)
                .await
                .expect("read duplicate frame")
            {
                ContentLengthFrame::InvalidHeader(msg) => {
                    assert!(
                        msg.contains("Duplicate Content-Length"),
                        "unexpected invalid header message: {msg}"
                    );
                }
                _ => panic!("expected InvalidHeader for duplicate Content-Length"),
            }
        }

        // 2. `read_frame` rejects duplicate Content-Length headers and drains the body so
        //    subsequent frames on the stream still parse cleanly.
        let next = "{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"ping\"}\n";
        for duplicate in ["2", "invalid", "+99", "18446744073709551616"] {
            let stream =
                format!("Content-Length: 2\r\ncontent-length: {duplicate}\r\n\r\n{{}}{next}");
            let mut frame_reader = BufReader::new(stream.as_bytes());
            let mut buf = Vec::new();
            match read_frame(&mut frame_reader, &mut buf, 1024)
                .await
                .expect("read duplicate via read_frame")
            {
                ReadFrame::Invalid(WireFormat::ContentLength, err) => {
                    assert_eq!(err.code, JSONRPC_PARSE_ERROR);
                    assert!(
                        err.message.contains("Invalid Content-Length"),
                        "unexpected error message: {}",
                        err.message
                    );
                }
                _ => panic!("expected ReadFrame::Invalid for duplicate Content-Length"),
            }

            buf.clear();
            assert!(matches!(
                read_frame(&mut frame_reader, &mut buf, 1024)
                    .await
                    .expect("read following NDJSON frame"),
                ReadFrame::Message(WireFormat::Ndjson)
            ));
            assert_eq!(buf, next.as_bytes(), "duplicate length {duplicate}");
        }
    }
}
