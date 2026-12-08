//! Local IPC listener (Windows Named Pipe) attached to a resident `McpServer` or `UnifiedSession` via `CodeTools`.

use super::{
    FrameReadError, IPC_PROTOCOL_VERSION, IPC_SERVER_READ_TIMEOUT_SECS, MAX_CONCURRENT_IPC_CONNS,
    MAX_IPC_FRAME_BYTES, SessionDiscoveryRecord, constant_time_eq, ensure_private_dir,
    generate_session_token, is_forwardable_tool, now_unix_ms, read_bounded_ndjson_line_buf,
    resolve_ipc_runtime_dir, write_discovery_file_atomic, write_ndjson_value,
};
#[cfg(test)]
use crate::protocol::McpServer;
use crate::protocol::{CodeTools, IpcDispatchRejection, ToolCallOverrides};
use agyrs_core::limits::MIN_INLINE_MAX_BYTES;
use agyrs_core::paths::{canonicalize_best_effort, detect_unsafe_fallback_cwd, rel_posix_under};
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, BufReader};
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinHandle;
use tokio::time::{Duration, timeout};
use tokio_util::sync::CancellationToken;

const MAX_IPC_CALL_MAX_BYTES: usize = 1_048_576;
const MAX_IPC_CALL_TIMEOUT_SECS: u64 = 600;
pub const IPC_SHUTDOWN_DRAIN_TIMEOUT_SECS: u64 = 15;

/// Options for configuring an IPC server instance (supports isolated directories in tests).
#[derive(Debug, Clone, Default)]
pub struct IpcServerOptions {
    pub runtime_dir: Option<PathBuf>,
    pub initial_roots: Option<Vec<PathBuf>>,
    pub plugin_root: Option<PathBuf>,
    pub process_creation_100ns: Option<u64>,
}

/// Active IPC listener handle. Call `shutdown().await` before `std::process::exit` to stop
/// accepting connections, remove the discovery file, cancel remaining IPC handlers, and wait
/// for active permits to release.
pub struct IpcServerHandle {
    #[cfg(test)]
    endpoint: String,
    #[cfg(test)]
    token: String,
    discovery_path: PathBuf,
    server: Arc<CodeTools>,
    roots_sync: Arc<SessionRootsSync>,
    sem: Arc<Semaphore>,
    in_flight: Arc<AtomicUsize>,
    accept_cancel: CancellationToken,
    shutdown_token: CancellationToken,
    task: Option<JoinHandle<()>>,
}

struct InFlightGuard {
    counter: Arc<AtomicUsize>,
}

impl InFlightGuard {
    fn enter(counter: &Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        Self {
            counter: Arc::clone(counter),
        }
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

impl IpcServerHandle {
    #[cfg(test)]
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    #[cfg(test)]
    pub fn token(&self) -> &str {
        &self.token
    }

    #[cfg(test)]
    pub fn discovery_path(&self) -> &Path {
        &self.discovery_path
    }

    /// Synchronizes additional tracked workspace roots into `session-<pid>.json`, writing to disk
    /// only when the deduplicated root set actually changes.
    pub fn sync_session_roots(&self, roots: &[PathBuf]) {
        self.roots_sync.sync_session_roots(roots);
    }

    /// Returns the number of active IPC connections/calls currently being handled.
    pub fn in_flight_count(&self) -> usize {
        self.in_flight.load(Ordering::Acquire)
    }

    /// Returns a shared handle to the active IPC call counter for drain status checks.
    pub fn in_flight_counter(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.in_flight)
    }

    pub async fn shutdown(mut self) {
        self.server.attach_ipc_roots_sync(None);
        self.roots_sync.mark_closed();
        self.accept_cancel.cancel();
        self.shutdown_token.cancel();
        if let Some(task) = self.task.take() {
            let _ = timeout(Duration::from_secs(2), task).await;
        }
        // Remove the discovery file immediately so no new clients discover this Named Pipe, then
        // wait (up to the drain cap) for cancelled/finishing IPC handlers to release their permits.
        // During graceful hot-reload, the supervisor waits for `drain_status` (including IPC
        // `in_flight_count()`) to reach 0 before closing the worker and calling `shutdown()`.
        self.cleanup_files();
        let _ = timeout(
            Duration::from_secs(IPC_SHUTDOWN_DRAIN_TIMEOUT_SECS),
            self.sem.acquire_many(MAX_CONCURRENT_IPC_CONNS as u32),
        )
        .await;
    }

    /// Graceful worker-swap shutdown: stop discovery and new IPC accepts immediately, allow any
    /// already-accepted IPC calls (such as calls that arrived during supervisor `Swapping`) to
    /// finish up to the drain cap without cancelling them, then cancel any stragglers.
    pub async fn drain_then_shutdown(mut self) {
        self.server.attach_ipc_roots_sync(None);
        self.roots_sync.mark_closed();
        self.cleanup_files();
        self.accept_cancel.cancel();
        if let Some(task) = self.task.take() {
            let _ = timeout(Duration::from_secs(2), task).await;
        }
        let drained = timeout(
            Duration::from_secs(IPC_SHUTDOWN_DRAIN_TIMEOUT_SECS),
            self.sem.acquire_many(MAX_CONCURRENT_IPC_CONNS as u32),
        )
        .await;
        self.shutdown_token.cancel();
        if drained.is_err() {
            let _ = timeout(
                Duration::from_secs(2),
                self.sem.acquire_many(MAX_CONCURRENT_IPC_CONNS as u32),
            )
            .await;
        }
    }

    fn cleanup_files(&self) {
        let _ = fs::remove_file(&self.discovery_path);
    }
}

impl Drop for IpcServerHandle {
    fn drop(&mut self) {
        self.server.attach_ipc_roots_sync(None);
        self.roots_sync.mark_closed();
        self.accept_cancel.cancel();
        self.shutdown_token.cancel();
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.cleanup_files();
    }
}

struct SessionRootsState {
    discovery_path: PathBuf,
    record: SessionDiscoveryRecord,
    explicit_initial_roots: Option<Vec<String>>,
    fallback_initial_roots: Vec<String>,
    plugin_root: Option<PathBuf>,
    server_roots: Vec<PathBuf>,
    active_roots: Vec<PathBuf>,
    tracked_roots: Vec<PathBuf>,
    extra_roots: Vec<PathBuf>,
    safe_root_cache: HashMap<PathBuf, Option<String>>,
    closed: bool,
}

impl SessionRootsState {
    fn format_safe_root(&mut self, path: &Path) -> Option<String> {
        if let Some(cached) = self.safe_root_cache.get(path) {
            return cached.clone();
        }
        let formatted = if is_safe_initial_root(path, self.plugin_root.as_deref()) {
            Some(
                canonicalize_best_effort(path)
                    .to_string_lossy()
                    .into_owned(),
            )
        } else {
            None
        };
        if self.safe_root_cache.len() >= 128 {
            self.safe_root_cache.clear();
        }
        self.safe_root_cache
            .insert(path.to_path_buf(), formatted.clone());
        formatted
    }

    fn flush_if_changed(&mut self) {
        if self.closed {
            return;
        }
        let mut merged = Vec::new();
        let server_roots = self.server_roots.clone();
        let mut formatted_server = Vec::with_capacity(server_roots.len());
        for path in &server_roots {
            if let Some(root) = self.format_safe_root(path) {
                formatted_server.push(root);
            }
        }
        if let Some(explicit) = self.explicit_initial_roots.as_deref() {
            for root in explicit {
                push_unique_root(&mut merged, root.clone());
            }
        }
        for root in &formatted_server {
            push_unique_root(&mut merged, root.clone());
        }
        if self.explicit_initial_roots.is_none() && formatted_server.is_empty() {
            for root in &self.fallback_initial_roots {
                push_unique_root(&mut merged, root.clone());
            }
        }
        let dynamic_active = self.active_roots.clone();
        for path in &dynamic_active {
            if let Some(root) = self.format_safe_root(path) {
                push_unique_root(&mut merged, root);
            }
        }
        let dynamic_tracked = self.tracked_roots.clone();
        for path in &dynamic_tracked {
            if let Some(root) = self.format_safe_root(path) {
                push_unique_root(&mut merged, root);
            }
        }
        let dynamic_extra = self.extra_roots.clone();
        for path in &dynamic_extra {
            if let Some(root) = self.format_safe_root(path) {
                push_unique_root(&mut merged, root);
            }
        }
        if self.record.roots != merged {
            self.record.roots = merged;
            let _ = write_discovery_file_atomic(&self.discovery_path, &self.record);
        }
    }
}

/// Synchronized publisher for `session-<pid>.json` `"roots"`, shared between `CodeTools`
/// (immediate post-call sync) and the background accept loop (`roots/list` updates).
pub(crate) struct SessionRootsSync {
    state: Mutex<SessionRootsState>,
}

impl SessionRootsSync {
    pub(crate) fn sync_session_roots(&self, roots: &[PathBuf]) {
        let mut st = self.state.lock();
        if st.closed || st.extra_roots.as_slice() == roots {
            return;
        }
        st.extra_roots = roots.to_vec();
        st.flush_if_changed();
    }

    pub(crate) fn sync_active_and_tracked_roots(
        &self,
        active_roots: &[PathBuf],
        tracked_roots: &[PathBuf],
    ) {
        let mut st = self.state.lock();
        if st.closed
            || (st.active_roots.as_slice() == active_roots
                && st.tracked_roots.as_slice() == tracked_roots)
        {
            return;
        }
        if st.active_roots.as_slice() != active_roots {
            st.active_roots = active_roots.to_vec();
        }
        if st.tracked_roots.as_slice() != tracked_roots {
            st.tracked_roots = tracked_roots.to_vec();
        }
        st.flush_if_changed();
    }

    pub(crate) fn sync_server_roots(&self, server_roots: Vec<PathBuf>) {
        let mut st = self.state.lock();
        if st.closed || st.server_roots == server_roots {
            return;
        }
        st.server_roots = server_roots;
        st.flush_if_changed();
    }

    pub(crate) fn mark_closed(&self) {
        let mut st = self.state.lock();
        st.closed = true;
    }
}

struct AcceptLoopContext {
    server: Arc<CodeTools>,
    token: Arc<str>,
    sem: Arc<Semaphore>,
    in_flight: Arc<AtomicUsize>,
    roots_rx: watch::Receiver<Vec<PathBuf>>,
    active_roots_rx: watch::Receiver<Vec<PathBuf>>,
    roots_sync: Arc<SessionRootsSync>,
    accept_cancel: CancellationToken,
    shutdown_token: CancellationToken,
}

fn unsafe_workspace_reason(dir: &Path, plugin_root: Option<&Path>) -> Option<String> {
    if let Some(reason) = detect_unsafe_fallback_cwd(dir, plugin_root) {
        return Some(reason);
    }
    let canon_dir = canonicalize_best_effort(dir);
    let canon_temp = canonicalize_best_effort(&std::env::temp_dir());
    if canon_dir == canon_temp {
        return Some(format!(
            "the directory ({}) is the system temp root",
            canon_dir.display()
        ));
    }
    if let Some(sys_root) = std::env::var_os("SystemRoot")
        .or_else(|| std::env::var_os("WINDIR"))
        .filter(|v| !v.is_empty())
    {
        let canon_sys = canonicalize_best_effort(Path::new(&sys_root));
        if rel_posix_under(&canon_sys, &canon_dir).is_some() {
            return Some(format!(
                "the directory ({}) is inside the OS system directory ({})",
                canon_dir.display(),
                canon_sys.display()
            ));
        }
    }
    if let Some(home) = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
    {
        let canon_home = canonicalize_best_effort(&home);
        for sensitive in [".ssh", ".gnupg", ".aws", ".kube"] {
            let sens_dir = canon_home.join(sensitive);
            if rel_posix_under(&sens_dir, &canon_dir).is_some() {
                return Some(format!(
                    "the directory ({}) is inside a sensitive credential directory ({})",
                    canon_dir.display(),
                    sens_dir.display()
                ));
            }
        }
    }
    if let Some(pr) = plugin_root {
        let canon_pr = canonicalize_best_effort(pr);
        if rel_posix_under(&canon_pr, &canon_dir).is_some() {
            return Some(format!(
                "the directory ({}) is inside the plugin directory ({})",
                canon_dir.display(),
                canon_pr.display()
            ));
        }
    }
    None
}

fn is_safe_initial_root(dir: &Path, plugin_root: Option<&Path>) -> bool {
    dir.is_dir() && unsafe_workspace_reason(dir, plugin_root).is_none()
}

fn format_safe_roots(roots: &[PathBuf], plugin_root: Option<&Path>) -> Vec<String> {
    roots
        .iter()
        .filter(|p| is_safe_initial_root(p, plugin_root))
        .map(|p| canonicalize_best_effort(p).to_string_lossy().into_owned())
        .collect()
}

fn push_unique_root(out: &mut Vec<String>, candidate: String) {
    let exists = out
        .iter()
        .any(|existing| existing.eq_ignore_ascii_case(&candidate));
    if !exists {
        out.push(candidate);
    }
}

fn format_safe_active_roots(roots: &[PathBuf], plugin_root: Option<&Path>) -> Vec<String> {
    roots
        .iter()
        .filter(|p| is_safe_initial_root(p, plugin_root))
        .map(|p| canonicalize_best_effort(p).to_string_lossy().into_owned())
        .collect()
}

fn merge_discovery_roots(
    explicit_initial_roots: Option<&[String]>,
    fallback_initial_roots: &[String],
    server_roots: &[PathBuf],
    active_roots: &[PathBuf],
    plugin_root: Option<&Path>,
) -> Vec<String> {
    let mut merged = Vec::new();
    let formatted_server = format_safe_roots(server_roots, plugin_root);
    if let Some(explicit) = explicit_initial_roots {
        for root in explicit {
            push_unique_root(&mut merged, root.clone());
        }
    }
    for root in &formatted_server {
        push_unique_root(&mut merged, root.clone());
    }
    if explicit_initial_roots.is_none() && formatted_server.is_empty() {
        for root in fallback_initial_roots {
            push_unique_root(&mut merged, root.clone());
        }
    }
    for root in format_safe_active_roots(active_roots, plugin_root) {
        push_unique_root(&mut merged, root);
    }
    merged
}

/// Starts the local IPC listener with explicit options (used by unit/integration tests).
#[cfg(test)]
pub async fn start_ipc_server_with_options(
    server: Arc<McpServer>,
    options: IpcServerOptions,
) -> std::io::Result<IpcServerHandle> {
    start_ipc_server_for_tools(server.code_tools(), server.subscribe_roots(), options).await
}

/// Bind the local IPC listener directly to the unified session's registry and workspace updates.
pub async fn start_ipc_server_for_tools(
    server: Arc<CodeTools>,
    roots_rx: watch::Receiver<Vec<PathBuf>>,
    options: IpcServerOptions,
) -> std::io::Result<IpcServerHandle> {
    let runtime_dir = options
        .runtime_dir
        .clone()
        .or_else(resolve_ipc_runtime_dir)
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "unable to resolve private IPC runtime directory",
            )
        })?;
    ensure_private_dir(&runtime_dir)?;

    let token = generate_session_token();
    let short_id = &token[..16];
    let pid = std::process::id();
    let discovery_path = runtime_dir.join(format!("session-{pid}.json"));
    let created_at_ms = now_unix_ms();
    if let Some(is_alive) = super::owned_process_alive_hook() {
        let _ = super::sweep_stale_discovery_files_with(
            &runtime_dir,
            &["session-", "supervisor-"],
            pid,
            created_at_ms,
            is_alive,
        );
    }
    let active_roots_rx = server.subscribe_active_roots();
    let explicit_initial_roots = options
        .initial_roots
        .as_deref()
        .map(|roots| format_safe_roots(roots, options.plugin_root.as_deref()));
    let fallback_initial_roots = if explicit_initial_roots.is_none() {
        std::env::current_dir()
            .ok()
            .filter(|cwd| is_safe_initial_root(cwd, options.plugin_root.as_deref()))
            .map(|cwd| {
                vec![
                    canonicalize_best_effort(&cwd)
                        .to_string_lossy()
                        .into_owned(),
                ]
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let initial_server_roots = roots_rx.borrow().clone();
    let initial_active_roots = active_roots_rx.borrow().clone();
    let initial_tracked_roots = server.tracked_workspace_roots();
    let mut initial_roots = merge_discovery_roots(
        explicit_initial_roots.as_deref(),
        &fallback_initial_roots,
        &initial_server_roots,
        &initial_active_roots,
        options.plugin_root.as_deref(),
    );
    for root in format_safe_active_roots(&initial_tracked_roots, options.plugin_root.as_deref()) {
        push_unique_root(&mut initial_roots, root);
    }

    let (endpoint, first_pipe) = {
        use tokio::net::windows::named_pipe::ServerOptions;
        let pipe_name = format!(r"\\.\pipe\agyrs-ipc-{pid}-{short_id}");
        let pipe = ServerOptions::new()
            .first_pipe_instance(true)
            .reject_remote_clients(true)
            .create(&pipe_name)?;
        (pipe_name, pipe)
    };

    let base_record = SessionDiscoveryRecord {
        version: IPC_PROTOCOL_VERSION,
        pid,
        endpoint: endpoint.clone(),
        token: token.clone(),
        roots: initial_roots,
        created_at_ms,
        process_creation_100ns: options.process_creation_100ns,
    };
    write_discovery_file_atomic(&discovery_path, &base_record)?;

    let roots_sync = Arc::new(SessionRootsSync {
        state: Mutex::new(SessionRootsState {
            discovery_path: discovery_path.clone(),
            record: base_record,
            explicit_initial_roots,
            fallback_initial_roots,
            plugin_root: options.plugin_root,
            server_roots: initial_server_roots,
            active_roots: initial_active_roots,
            tracked_roots: initial_tracked_roots,
            extra_roots: Vec::new(),
            safe_root_cache: HashMap::new(),
            closed: false,
        }),
    });
    let sync_for_hook = Arc::clone(&roots_sync);
    server.attach_ipc_roots_sync(Some(Arc::new(move |active, tracked| {
        sync_for_hook.sync_active_and_tracked_roots(active, tracked);
    })));

    let accept_cancel = CancellationToken::new();
    let shutdown_token = CancellationToken::new();
    let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_IPC_CONNS));
    let in_flight = Arc::new(AtomicUsize::new(0));
    let ctx = AcceptLoopContext {
        roots_rx,
        active_roots_rx,
        roots_sync: Arc::clone(&roots_sync),
        server: Arc::clone(&server),
        token: Arc::from(token.as_str()),
        sem: Arc::clone(&sem),
        in_flight: Arc::clone(&in_flight),
        accept_cancel: accept_cancel.clone(),
        shutdown_token: shutdown_token.clone(),
    };

    let source = IpcAcceptSource {
        pipe_name: endpoint.clone(),
        current_pipe: Some(first_pipe),
    };

    let task = tokio::spawn(run_accept_loop(source, ctx));

    Ok(IpcServerHandle {
        #[cfg(test)]
        endpoint,
        #[cfg(test)]
        token,
        discovery_path,
        server,
        roots_sync,
        sem,
        in_flight,
        accept_cancel,
        shutdown_token,
        task: Some(task),
    })
}

fn update_server_discovery_roots(ctx: &mut AcceptLoopContext) {
    let server_roots = ctx.roots_rx.borrow_and_update().clone();
    ctx.roots_sync.sync_server_roots(server_roots);
}

fn update_active_discovery_roots(ctx: &mut AcceptLoopContext) {
    let _ = ctx.active_roots_rx.borrow_and_update();
    ctx.server.sync_ipc_roots();
}

fn spawn_connection_handler<S>(
    stream: S,
    server: Arc<CodeTools>,
    roots_rx: watch::Receiver<Vec<PathBuf>>,
    token: Arc<str>,
    sem: Arc<Semaphore>,
    in_flight: Arc<AtomicUsize>,
    shutdown_token: CancellationToken,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    match sem.try_acquire_owned() {
        Ok(permit) => {
            // Increment before spawning so drain probes cannot observe 0 between accept and poll.
            let guard = InFlightGuard::enter(&in_flight);
            tokio::spawn(async move {
                let _permit = permit;
                let _guard = guard;
                handle_ipc_connection(stream, server, roots_rx, token, shutdown_token).await;
            });
        }
        Err(_) => {
            tokio::spawn(async move {
                let mut stream = stream;
                let _ = write_ndjson_value(
                    &mut stream,
                    &fallback_error("IPC server concurrency limit reached"),
                )
                .await;
            });
        }
    }
}

struct IpcAcceptSource {
    pipe_name: String,
    current_pipe: Option<tokio::net::windows::named_pipe::NamedPipeServer>,
}

impl IpcAcceptSource {
    async fn accept_one(
        &mut self,
        server: &Arc<CodeTools>,
        roots_rx: &watch::Receiver<Vec<PathBuf>>,
        token: &Arc<str>,
        sem: &Arc<Semaphore>,
        in_flight: &Arc<AtomicUsize>,
        shutdown_token: &CancellationToken,
    ) -> bool {
        use tokio::net::windows::named_pipe::ServerOptions;
        let Some(pipe) = self.current_pipe.as_mut() else {
            return false;
        };
        let connected = pipe.connect().await.is_ok();
        let prev = self.current_pipe.take();
        let keep_going = match ServerOptions::new()
            .reject_remote_clients(true)
            .create(self.pipe_name.as_str())
        {
            Ok(next_pipe) => {
                self.current_pipe = Some(next_pipe);
                true
            }
            Err(_) => false,
        };
        if connected && let Some(stream) = prev {
            spawn_connection_handler(
                stream,
                Arc::clone(server),
                roots_rx.clone(),
                Arc::clone(token),
                Arc::clone(sem),
                Arc::clone(in_flight),
                shutdown_token.clone(),
            );
        }
        keep_going
    }
}

async fn run_accept_loop(mut source: IpcAcceptSource, mut ctx: AcceptLoopContext) {
    let mut roots_open = true;
    let mut active_roots_open = true;
    let conn_roots_rx = ctx.roots_rx.clone();

    loop {
        tokio::select! {
            () = ctx.accept_cancel.cancelled() => break,
            changed = ctx.roots_rx.changed(), if roots_open => {
                if changed.is_ok() {
                    update_server_discovery_roots(&mut ctx);
                } else {
                    roots_open = false;
                }
            }
            changed = ctx.active_roots_rx.changed(), if active_roots_open => {
                if changed.is_ok() {
                    update_active_discovery_roots(&mut ctx);
                } else {
                    active_roots_open = false;
                }
            }
            keep_going = source.accept_one(&ctx.server, &conn_roots_rx, &ctx.token, &ctx.sem, &ctx.in_flight, &ctx.shutdown_token) => {
                if !keep_going {
                    break;
                }
            }
        }
    }
}

fn fallback_error(msg: &str) -> Value {
    json!({
        "v": IPC_PROTOCOL_VERSION,
        "ok": false,
        "fallback": true,
        "error": msg,
    })
}

fn unavailable_tool(name: &str) -> Value {
    if name == "apply_edits" {
        protocol_error("apply_edits is disabled on this host. [effects: none]")
    } else {
        fallback_error(&format!("Tool '{name}' is disabled on host server"))
    }
}

fn protocol_error(msg: &str) -> Value {
    json!({
        "v": IPC_PROTOCOL_VERSION,
        "ok": false,
        "fallback": false,
        "error": msg,
    })
}

fn validate_version_and_token(obj: &Map<String, Value>, expected_token: &str) -> Result<(), Value> {
    let version = obj.get("v").and_then(Value::as_u64).unwrap_or(0);
    if version != u64::from(IPC_PROTOCOL_VERSION) {
        return Err(fallback_error("IPC protocol version mismatch"));
    }
    let Some(token) = obj.get("token").and_then(Value::as_str) else {
        return Err(fallback_error("IPC authentication failed: missing token"));
    };
    if !constant_time_eq(token, expected_token) {
        return Err(fallback_error("IPC authentication failed: invalid token"));
    }
    Ok(())
}

async fn read_frame_with_timeout<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
) -> Result<Option<Value>, Value> {
    let read_res = timeout(
        Duration::from_secs(IPC_SERVER_READ_TIMEOUT_SECS),
        read_bounded_ndjson_line_buf(reader, MAX_IPC_FRAME_BYTES),
    )
    .await;

    let line = match read_res {
        Ok(Ok(Some(line))) => line,
        Ok(Ok(None)) => return Ok(None),
        Ok(Err(FrameReadError::TooLarge)) => {
            return Err(protocol_error("IPC frame exceeds 4 MiB limit"));
        }
        Ok(Err(FrameReadError::InvalidUtf8)) => {
            return Err(protocol_error("IPC frame is not valid UTF-8"));
        }
        Ok(Err(FrameReadError::Io)) => return Ok(None),
        Err(_) => return Err(fallback_error("IPC request read timed out")),
    };

    serde_json::from_str::<Value>(&line)
        .map(Some)
        .map_err(|_| protocol_error("IPC frame is not valid JSON"))
}

async fn read_frame_or_shutdown<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    shutdown: &CancellationToken,
) -> Result<Option<Value>, Value> {
    tokio::select! {
        biased;
        () = shutdown.cancelled() => Ok(None),
        res = read_frame_with_timeout(reader) => res,
    }
}

async fn dispatch_call_frame(
    obj: &Map<String, Value>,
    server: &CodeTools,
    roots_rx: &watch::Receiver<Vec<PathBuf>>,
    authenticated: bool,
    expected_token: &str,
    cancel: CancellationToken,
) -> Value {
    if !authenticated && let Err(err_val) = validate_version_and_token(obj, expected_token) {
        return err_val;
    }

    let Some(tool_name) = obj.get("tool").and_then(Value::as_str) else {
        return protocol_error("IPC call missing string field 'tool'");
    };
    if !is_forwardable_tool(tool_name) {
        return fallback_error(&format!("Tool '{tool_name}' is not eligible for IPC"));
    }
    if !server.has_ipc_tool(tool_name) {
        return unavailable_tool(tool_name);
    }

    let args = match obj.get("arguments") {
        Some(Value::Object(map)) => map.clone(),
        _ => return protocol_error("IPC call requires object field 'arguments'"),
    };
    let cwd = obj
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);
    let max_bytes = obj
        .get("max_bytes")
        .and_then(Value::as_u64)
        .map(|n| (n as usize).clamp(MIN_INLINE_MAX_BYTES, MAX_IPC_CALL_MAX_BYTES));
    let timeout_secs = obj
        .get("timeout_secs")
        .and_then(Value::as_u64)
        .map(|n| n.clamp(1, MAX_IPC_CALL_TIMEOUT_SECS));
    let client_workspace_roots = if matches!(tool_name, "apply_edits" | "checkpoint") {
        roots_rx.borrow().clone()
    } else {
        Vec::new()
    };

    match server
        .call_ipc(
            tool_name,
            args,
            cwd,
            ToolCallOverrides {
                inline_max_bytes: max_bytes,
                call_timeout_secs: timeout_secs,
                entered_at: Some(std::time::Instant::now()),
                client_workspace_roots,
                cancel: Some(cancel),
            },
        )
        .await
    {
        Ok(out) => {
            let mut reply = json!({
                "v": IPC_PROTOCOL_VERSION,
                "ok": true,
                "is_error": out.is_error,
                "text": out.text,
            });
            if let Some(data) = out.structured_content {
                reply["structuredContent"] = data;
            }
            reply
        }
        Err(IpcDispatchRejection::ToolNotEnabled) => unavailable_tool(tool_name),
    }
}

async fn invalidate_paths_frame(frame: &Map<String, Value>) -> Value {
    let Some(cwd) = frame
        .get("cwd")
        .and_then(Value::as_str)
        .map(Path::new)
        .filter(|p| p.is_absolute())
    else {
        return protocol_error("Expected absolute cwd");
    };
    let Some(raw) = frame
        .get("paths")
        .and_then(Value::as_array)
        .filter(|p| !p.is_empty())
    else {
        return protocol_error("Expected non-empty paths array");
    };
    let paths = match super::extract_validated_invalidate_paths(cwd, raw) {
        Ok(paths) => paths,
        Err(err) => return protocol_error(err),
    };
    match tokio::task::spawn_blocking(move || {
        agyrs_core::workspace::WorkspaceEngine::global().invalidate_paths(&paths);
    })
    .await
    {
        Ok(()) => json!({"v":IPC_PROTOCOL_VERSION,"ok":true}),
        Err(_) => protocol_error("Cache refresh failed"),
    }
}

async fn run_dispatch_with_cancel<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    obj: &Map<String, Value>,
    server: &CodeTools,
    roots_rx: &watch::Receiver<Vec<PathBuf>>,
    authenticated: bool,
    expected_token: &str,
    shutdown: &CancellationToken,
) -> Value {
    let cancel = shutdown.child_token();
    let dispatch = dispatch_call_frame(
        obj,
        server,
        roots_rx,
        authenticated,
        expected_token,
        cancel.clone(),
    );
    tokio::pin!(dispatch);

    let mut probe = [0u8; 1];
    let mut watch_disconnect = true;
    loop {
        tokio::select! {
            biased;
            resp = &mut dispatch => return resp,
            read_res = reader.read(&mut probe), if watch_disconnect => {
                match read_res {
                    Ok(0) | Err(_) => {
                        cancel.cancel();
                        watch_disconnect = false;
                    }
                    Ok(_) => {}
                }
            }
        }
    }
}

/// Handles a single IPC client connection.
/// Supports both:
/// 1. Two-phase handshake (`{"v":1,"op":"hello","token":...,"tool":...}` -> ack -> `{"v":1,"op":"call",...}`),
///    used by CLI clients so connect+auth+availability check fits inside the 50 ms budget without
///    risking non-idempotent replay of `apply_edits`.
/// 2. Single-frame direct call (`{"v":1,"token":...,"tool":...,"arguments":...,"cwd":...}`),
///    for simple direct protocol callers and tests.
pub(crate) async fn handle_ipc_connection<S>(
    stream: S,
    server: Arc<CodeTools>,
    roots_rx: watch::Receiver<Vec<PathBuf>>,
    token: Arc<str>,
    shutdown: CancellationToken,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half);

    let first_val = match read_frame_or_shutdown(&mut reader, &shutdown).await {
        Ok(Some(v)) => v,
        Ok(None) => return,
        Err(err_val) => {
            let _ = write_ndjson_value(&mut write_half, &err_val).await;
            return;
        }
    };

    let Some(first_obj) = first_val.as_object() else {
        let _ =
            write_ndjson_value(&mut write_half, &protocol_error("IPC frame must be object")).await;
        return;
    };

    let op = first_obj.get("op").and_then(Value::as_str);
    if op == Some(super::INVALIDATE_PATHS_OP) {
        let response = match validate_version_and_token(first_obj, &token) {
            Err(err) => err,
            Ok(()) => invalidate_paths_frame(first_obj).await,
        };
        let _ = write_ndjson_value(&mut write_half, &response).await;
        return;
    }
    if op == Some("hello") {
        if let Err(err_val) = validate_version_and_token(first_obj, &token) {
            let _ = write_ndjson_value(&mut write_half, &err_val).await;
            return;
        }
        // Legacy v1 clients retry locally after *any* unsuccessful hello. A policy denial for a
        // write must reach the call response, where those clients honor fallback=false.
        if let Some(tool_name) = first_obj.get("tool").and_then(Value::as_str)
            && tool_name != "apply_edits"
            && (!is_forwardable_tool(tool_name) || !server.has_ipc_tool(tool_name))
        {
            let _ = write_ndjson_value(&mut write_half, &unavailable_tool(tool_name)).await;
            return;
        }
        if write_ndjson_value(
            &mut write_half,
            &json!({
                "v": IPC_PROTOCOL_VERSION, "ok": true,
                "can_apply": server.has_tool("apply_edits"),
                "can_verify": server.command_execution_allowed(),
            }),
        )
        .await
        .is_err()
        {
            return;
        }

        let call_val = match read_frame_or_shutdown(&mut reader, &shutdown).await {
            Ok(Some(v)) => v,
            Ok(None) => return,
            Err(err_val) => {
                let _ = write_ndjson_value(&mut write_half, &err_val).await;
                return;
            }
        };
        let Some(call_obj) = call_val.as_object() else {
            let _ = write_ndjson_value(&mut write_half, &protocol_error("IPC call must be object"))
                .await;
            return;
        };
        let resp = run_dispatch_with_cancel(
            &mut reader,
            call_obj,
            &server,
            &roots_rx,
            true,
            &token,
            &shutdown,
        )
        .await;
        let _ = write_ndjson_value(&mut write_half, &resp).await;
        return;
    }

    let resp = run_dispatch_with_cancel(
        &mut reader,
        first_obj,
        &server,
        &roots_rx,
        false,
        &token,
        &shutdown,
    )
    .await;
    let _ = write_ndjson_value(&mut write_half, &resp).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::client::try_forward_tool_in_dir;
    use crate::tools::register_tools_with_mode;

    #[tokio::test]
    async fn ipc_forwards_client_workspace_roots_for_sibling_apply_and_checkpoint() {
        let base = std::env::temp_dir().join(format!("agy-ipc-sib-{}", std::process::id()));
        let ipc_dir = base.join("rt");
        let root_a = base.join("repo-a");
        let root_b = base.join("repo-b");
        let unrelated = base.join("unrelated");
        let _ = fs::remove_dir_all(&base);
        for dir in [&ipc_dir, &root_a, &root_b, &unrelated] {
            fs::create_dir_all(dir).expect("mkdir");
        }
        let a_file = root_a.join("a.txt");
        let b_file = root_b.join("b.txt");
        let u_file = unrelated.join("u.txt");
        fs::write(&a_file, "a1\n").expect("seed a");
        fs::write(&b_file, "b1\n").expect("seed b");
        fs::write(&u_file, "u1\n").expect("seed u");

        let tools = Arc::new(CodeTools::new(
            register_tools_with_mode(None, false, None),
            true,
        ));
        let (roots_tx, roots_rx) = watch::channel(vec![root_a.clone(), root_b.clone()]);
        let handle = start_ipc_server_for_tools(
            Arc::clone(&tools),
            roots_rx,
            IpcServerOptions {
                runtime_dir: Some(ipc_dir.clone()),
                initial_roots: None,
                plugin_root: None,
                process_creation_100ns: None,
            },
        )
        .await
        .expect("start ipc server");

        let to_map = |val: Value| val.as_object().expect("json object").clone();

        // 1. Mark checkpoint baseline in root_a via IPC.
        let mark_args = to_map(json!({ "action": "mark", "label": "before" }));
        let mark_out =
            try_forward_tool_in_dir("checkpoint", &mark_args, &root_a, 9_800, 30, Some(&ipc_dir))
                .await
                .expect("ipc mark hit");
        assert!(!mark_out.is_error, "{}", mark_out.text);

        // 2. apply_edits via IPC from root_a authorizes sibling root_b.
        let apply_args = to_map(json!({
            "edits": [
                { "path": "a.txt", "target": "a1", "replacement": "a2" },
                { "path": b_file, "target": "b1", "replacement": "b2" }
            ]
        }));
        let apply_out = try_forward_tool_in_dir(
            "apply_edits",
            &apply_args,
            &root_a,
            9_800,
            30,
            Some(&ipc_dir),
        )
        .await
        .expect("ipc apply hit");
        assert!(!apply_out.is_error, "{}", apply_out.text);
        assert_eq!(fs::read_to_string(&a_file).expect("read a"), "a2\n");
        assert_eq!(fs::read_to_string(&b_file).expect("read b"), "b2\n");

        // 3. Unrelated directory outside client_workspace_roots remains rejected.
        let denied_args = to_map(json!({
            "edits": [{ "path": u_file, "target": "u1", "replacement": "u2" }]
        }));
        let denied_out = try_forward_tool_in_dir(
            "apply_edits",
            &denied_args,
            &root_a,
            9_800,
            30,
            Some(&ipc_dir),
        )
        .await
        .expect("ipc denied hit");
        assert!(denied_out.is_error, "{}", denied_out.text);
        assert_eq!(fs::read_to_string(&u_file).expect("read u"), "u1\n");

        // 4. checkpoint rollback via IPC restores both root_a and sibling root_b.
        let rb_args = to_map(json!({ "action": "rollback", "target": "before" }));
        let rb_out =
            try_forward_tool_in_dir("checkpoint", &rb_args, &root_a, 9_800, 30, Some(&ipc_dir))
                .await
                .expect("ipc rollback hit");
        assert!(!rb_out.is_error, "{}", rb_out.text);
        assert_eq!(fs::read_to_string(&a_file).expect("restored a"), "a1\n");
        assert_eq!(fs::read_to_string(&b_file).expect("restored b"), "b1\n");

        // 5. Removing root_b from session roots immediately revokes sibling access via IPC.
        let _ = roots_tx.send_replace(vec![root_a.clone()]);
        let revoked_args = to_map(json!({
            "edits": [{ "path": b_file, "target": "b1", "replacement": "b3" }]
        }));
        let revoked_out = try_forward_tool_in_dir(
            "apply_edits",
            &revoked_args,
            &root_a,
            9_800,
            30,
            Some(&ipc_dir),
        )
        .await
        .expect("ipc revoked hit");
        assert!(revoked_out.is_error, "{}", revoked_out.text);
        assert_eq!(fs::read_to_string(&b_file).expect("b intact"), "b1\n");

        handle.shutdown().await;
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn ipc_client_disconnect_cancels_in_flight_tool_call() {
        use crate::protocol::RegisteredTool;
        use agyrs_core::ToolOutput;
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::io::AsyncWriteExt;
        use tokio::sync::Notify;

        let make_cancellable_tools = || {
            let started = Arc::new(Notify::new());
            let cancelled = Arc::new(AtomicBool::new(false));
            let started_c = Arc::clone(&started);
            let cancelled_c = Arc::clone(&cancelled);
            let tool = RegisteredTool {
                name: "batch_search".to_string(),
                definition: json!({ "name": "batch_search", "inputSchema": { "type": "object" } }),
                handler: Arc::new(move |args, _root, overrides| {
                    let started = Arc::clone(&started_c);
                    let cancelled = Arc::clone(&cancelled_c);
                    Box::pin(async move {
                        let token = overrides
                            .cancel
                            .expect("IPC dispatch must provide CancellationToken");
                        started.notify_one();
                        if args.get("finish_quickly") == Some(&json!(true)) {
                            tokio::time::sleep(Duration::from_millis(30)).await;
                            if token.is_cancelled() {
                                cancelled.store(true, Ordering::Release);
                                return ToolOutput::err("spurious-cancel");
                            }
                            return ToolOutput::ok("completed-ok");
                        }
                        tokio::select! {
                            () = token.cancelled() => {
                                cancelled.store(true, Ordering::Release);
                                ToolOutput::err("cancelled")
                            }
                            () = tokio::time::sleep(Duration::from_secs(30)) => {
                                ToolOutput::ok("timed-out-waiting-for-cancel")
                            }
                        }
                    })
                }),
            };
            (
                Arc::new(CodeTools::new(vec![tool], true)),
                started,
                cancelled,
            )
        };

        let token: Arc<str> = Arc::from("0123456789abcdef0123456789abcdef");

        // 1. Client dropping the connection mid-call cancels the in-flight tool immediately.
        let (tools, started, cancelled) = make_cancellable_tools();
        let (_roots_tx, roots_rx) = watch::channel(Vec::new());
        let (mut client, host) = tokio::io::duplex(4096);
        let handler_task = tokio::spawn(handle_ipc_connection(
            host,
            tools,
            roots_rx,
            Arc::clone(&token),
            CancellationToken::new(),
        ));
        write_ndjson_value(
            &mut client,
            &json!({
                "v": IPC_PROTOCOL_VERSION,
                "token": token.as_ref(),
                "tool": "batch_search",
                "arguments": {}
            }),
        )
        .await
        .expect("write direct call frame");
        timeout(Duration::from_secs(2), started.notified())
            .await
            .expect("in-flight tool started");
        drop(client);
        timeout(Duration::from_secs(2), handler_task)
            .await
            .expect("handler must exit promptly after client disconnect")
            .expect("handler join");
        assert!(
            cancelled.load(Ordering::Acquire),
            "dropping IPC client must cancel in-flight tool call"
        );

        // 2. Live client sending extra bytes without disconnecting does NOT spuriously cancel.
        let (tools_ok, started_ok, cancelled_ok) = make_cancellable_tools();
        let (_roots_tx_ok, roots_rx_ok) = watch::channel(Vec::new());
        let (mut client_ok, host_ok) = tokio::io::duplex(4096);
        let handler_ok = tokio::spawn(handle_ipc_connection(
            host_ok,
            tools_ok,
            roots_rx_ok,
            Arc::clone(&token),
            CancellationToken::new(),
        ));
        write_ndjson_value(
            &mut client_ok,
            &json!({
                "v": IPC_PROTOCOL_VERSION,
                "token": token.as_ref(),
                "tool": "batch_search",
                "arguments": { "finish_quickly": true }
            }),
        )
        .await
        .expect("write normal call frame");
        timeout(Duration::from_secs(2), started_ok.notified())
            .await
            .expect("normal tool started");
        client_ok
            .write_all(b"\n")
            .await
            .expect("write trailing newline");
        client_ok.flush().await.expect("flush trailing newline");
        let mut ok_reader = BufReader::new(client_ok);
        let ok_line = timeout(
            Duration::from_secs(2),
            read_bounded_ndjson_line_buf(&mut ok_reader, 4096),
        )
        .await
        .expect("normal reply timeout")
        .expect("read normal reply")
        .expect("normal reply line");
        let ok_val: Value = serde_json::from_str(&ok_line).expect("normal reply json");
        assert_eq!(ok_val["ok"], json!(true));
        assert_eq!(ok_val["is_error"], json!(false));
        assert_eq!(ok_val["text"], json!("completed-ok"));
        timeout(Duration::from_secs(2), handler_ok)
            .await
            .expect("normal handler exited")
            .expect("normal handler join");
        assert!(
            !cancelled_ok.load(Ordering::Acquire),
            "live client with unread/extra bytes must not trigger false cancellation"
        );

        // 3. Server shutdown token also cancels an in-flight tool call while client stays open.
        let (tools2, started2, cancelled2) = make_cancellable_tools();
        let (_roots_tx2, roots_rx2) = watch::channel(Vec::new());
        let shutdown = CancellationToken::new();
        let (mut client2, host2) = tokio::io::duplex(4096);
        let handler_task2 = tokio::spawn(handle_ipc_connection(
            host2,
            tools2,
            roots_rx2,
            Arc::clone(&token),
            shutdown.clone(),
        ));
        write_ndjson_value(
            &mut client2,
            &json!({
                "v": IPC_PROTOCOL_VERSION,
                "token": token.as_ref(),
                "tool": "batch_search",
                "arguments": {}
            }),
        )
        .await
        .expect("write second call frame");
        timeout(Duration::from_secs(2), started2.notified())
            .await
            .expect("second in-flight tool started");
        shutdown.cancel();
        let mut reply_reader = BufReader::new(client2);
        let reply = timeout(
            Duration::from_secs(2),
            read_bounded_ndjson_line_buf(&mut reply_reader, 4096),
        )
        .await
        .expect("reply prompt after shutdown cancel")
        .expect("read reply")
        .expect("reply line");
        let reply_val: Value = serde_json::from_str(&reply).expect("json reply");
        assert_eq!(reply_val["ok"], json!(true));
        assert_eq!(reply_val["is_error"], json!(true));
        assert_eq!(reply_val["text"], json!("cancelled"));
        timeout(Duration::from_secs(2), handler_task2)
            .await
            .expect("second handler exited promptly")
            .expect("second handler join");
        assert!(
            cancelled2.load(Ordering::Acquire),
            "server shutdown must cancel in-flight IPC tool call"
        );
    }

    #[tokio::test]
    async fn ipc_server_handle_tracks_in_flight_calls_across_request_lifecycle() {
        use crate::protocol::RegisteredTool;
        use agyrs_core::ToolOutput;
        use tokio::sync::Notify;

        let base = std::env::temp_dir().join(format!("agy-ipc-inflight-{}", std::process::id()));
        let ipc_dir = base.join("rt");
        let root = base.join("ws");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&ipc_dir).expect("mkdir ipc_dir");
        fs::create_dir_all(&root).expect("mkdir root");

        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let started_c = Arc::clone(&started);
        let release_c = Arc::clone(&release);
        let tool = RegisteredTool {
            name: "batch_search".to_string(),
            definition: json!({ "name": "batch_search", "inputSchema": { "type": "object" } }),
            handler: Arc::new(move |_args, _root, _overrides| {
                let started = Arc::clone(&started_c);
                let release = Arc::clone(&release_c);
                Box::pin(async move {
                    started.notify_one();
                    release.notified().await;
                    ToolOutput::ok("ipc-tracked-ok")
                })
            }),
        };

        let tools = Arc::new(CodeTools::new(vec![tool], true));
        let (_roots_tx, roots_rx) = watch::channel(vec![root.clone()]);
        let handle = start_ipc_server_for_tools(
            tools,
            roots_rx,
            IpcServerOptions {
                runtime_dir: Some(ipc_dir.clone()),
                initial_roots: Some(vec![root.clone()]),
                plugin_root: None,
                process_creation_100ns: None,
            },
        )
        .await
        .expect("start ipc server");

        let counter = handle.in_flight_counter();
        assert_eq!(handle.in_flight_count(), 0);
        assert_eq!(counter.load(Ordering::Acquire), 0);

        let call_dir = ipc_dir.clone();
        let call_root = root.clone();
        let client_task = tokio::spawn(async move {
            let args = Map::new();
            try_forward_tool_in_dir(
                "batch_search",
                &args,
                &call_root,
                9_800,
                30,
                Some(&call_dir),
            )
            .await
        });

        timeout(Duration::from_secs(2), started.notified())
            .await
            .expect("ipc call entered handler");
        assert_eq!(handle.in_flight_count(), 1);
        assert_eq!(counter.load(Ordering::Acquire), 1);

        release.notify_one();
        let out = timeout(Duration::from_secs(2), client_task)
            .await
            .expect("ipc client completed")
            .expect("client task join")
            .expect("ipc call forwarded");
        assert!(!out.is_error, "{}", out.text);
        assert_eq!(out.text, "ipc-tracked-ok");

        let drained = timeout(Duration::from_secs(2), async {
            while handle.in_flight_count() > 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(
            drained.is_ok(),
            "in_flight_count must return to 0 after IPC response write"
        );
        assert_eq!(handle.in_flight_count(), 0);
        assert_eq!(counter.load(Ordering::Acquire), 0);

        handle.shutdown().await;
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn ipc_server_drain_then_shutdown_completes_in_flight_call_without_cancelling() {
        use crate::protocol::RegisteredTool;
        use agyrs_core::ToolOutput;
        use tokio::sync::Notify;

        let base = std::env::temp_dir().join(format!(
            "agyrs_ipc_drain_shutdown_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("ws");
        let ipc_dir = base.join("ipc");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&ipc_dir).unwrap();

        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let started_tool = Arc::clone(&started);
        let release_tool = Arc::clone(&release);
        let tool = RegisteredTool {
            name: "batch_search".to_string(),
            definition: json!({ "name": "batch_search", "inputSchema": { "type": "object" } }),
            handler: Arc::new(move |_args, _root, _overrides| {
                let started_tool = Arc::clone(&started_tool);
                let release_tool = Arc::clone(&release_tool);
                Box::pin(async move {
                    started_tool.notify_one();
                    release_tool.notified().await;
                    ToolOutput::ok("ipc-drained-ok")
                })
            }),
        };

        let tools = Arc::new(CodeTools::new(vec![tool], true));
        let (_roots_tx, roots_rx) = watch::channel(vec![root.clone()]);
        let handle = start_ipc_server_for_tools(
            tools,
            roots_rx,
            IpcServerOptions {
                runtime_dir: Some(ipc_dir.clone()),
                initial_roots: Some(vec![root.clone()]),
                plugin_root: None,
                process_creation_100ns: None,
            },
        )
        .await
        .expect("start ipc server");
        let discovery_path = handle.discovery_path().to_path_buf();

        let call_dir = ipc_dir.clone();
        let call_root = root.clone();
        let client_task = tokio::spawn(async move {
            let args = Map::new();
            try_forward_tool_in_dir(
                "batch_search",
                &args,
                &call_root,
                9_800,
                30,
                Some(&call_dir),
            )
            .await
        });

        timeout(Duration::from_secs(2), started.notified())
            .await
            .expect("ipc call entered handler");

        let shutdown_task = tokio::spawn(async move {
            handle.drain_then_shutdown().await;
        });

        // Discovery file must disappear immediately so no new clients connect during drain.
        let unlinked = timeout(Duration::from_secs(2), async {
            while discovery_path.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(unlinked.is_ok(), "discovery file must be unlinked upfront");

        // Let the in-flight handler finish normally; it must NOT have been cancelled.
        tokio::time::sleep(Duration::from_millis(30)).await;
        release.notify_one();

        let out = timeout(Duration::from_secs(2), client_task)
            .await
            .expect("ipc client completed")
            .expect("client task join")
            .expect("ipc call forwarded");
        assert!(!out.is_error, "{}", out.text);
        assert_eq!(out.text, "ipc-drained-ok");

        timeout(Duration::from_secs(2), shutdown_task)
            .await
            .expect("drain_then_shutdown returned")
            .expect("shutdown join");
        let _ = fs::remove_dir_all(&base);
    }
}
