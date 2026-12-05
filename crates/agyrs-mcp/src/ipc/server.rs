//! Local IPC listener (Windows Named Pipe / Unix Domain Socket) attached to a resident `McpServer` or `UnifiedSession` via `CodeTools`.

use super::{
    FrameReadError, IPC_PROTOCOL_VERSION, IPC_SERVER_READ_TIMEOUT_SECS, MAX_CONCURRENT_IPC_CONNS,
    MAX_IPC_FRAME_BYTES, SessionDiscoveryRecord, constant_time_eq, ensure_private_dir,
    generate_session_token, is_forwardable_tool, now_unix_ms, read_bounded_ndjson_line_buf,
    resolve_ipc_runtime_dir, write_discovery_file_atomic, write_ndjson_value,
};
use crate::protocol::{CodeTools, IpcDispatchRejection, McpServer, ToolCallOverrides};
use agyrs_core::limits::MIN_INLINE_MAX_BYTES;
use agyrs_core::paths::{canonicalize_best_effort, detect_unsafe_fallback_cwd, rel_posix_under};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::sync::{Semaphore, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{Duration, timeout};

const MAX_IPC_CALL_MAX_BYTES: usize = 1_048_576;
const MAX_IPC_CALL_TIMEOUT_SECS: u64 = 600;
const IPC_SHUTDOWN_DRAIN_TIMEOUT_SECS: u64 = 15;

/// Options for configuring an IPC server instance (supports isolated directories in tests).
#[derive(Debug, Clone, Default)]
pub struct IpcServerOptions {
    pub runtime_dir: Option<PathBuf>,
    pub initial_roots: Option<Vec<PathBuf>>,
    pub plugin_root: Option<PathBuf>,
}

/// Active IPC listener handle. Call `shutdown().await` before `std::process::exit` to stop
/// accepting connections, clean up discovery/socket files, and drain in-flight IPC calls.
pub struct IpcServerHandle {
    #[cfg(test)]
    endpoint: String,
    #[cfg(test)]
    token: String,
    discovery_path: PathBuf,
    #[cfg(unix)]
    unix_socket_path: PathBuf,
    #[cfg(unix)]
    unix_fallback_dir: Option<PathBuf>,
    server: Arc<CodeTools>,
    roots_sync: Arc<SessionRootsSync>,
    sem: Arc<Semaphore>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<()>>,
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

    pub async fn shutdown(mut self) {
        self.server.attach_ipc_roots_sync(None);
        self.roots_sync.mark_closed();
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(task) = self.task.take() {
            let _ = timeout(Duration::from_secs(2), task).await;
        }
        // Remove discovery and listener files immediately so no new clients can connect, then
        // wait (up to the drain cap) for all in-flight IPC tool calls to release their permits.
        self.cleanup_files();
        let _ = timeout(
            Duration::from_secs(IPC_SHUTDOWN_DRAIN_TIMEOUT_SECS),
            self.sem.acquire_many(MAX_CONCURRENT_IPC_CONNS as u32),
        )
        .await;
    }

    fn cleanup_files(&self) {
        let _ = fs::remove_file(&self.discovery_path);
        #[cfg(unix)]
        {
            let _ = fs::remove_file(&self.unix_socket_path);
            if let Some(ref dir) = self.unix_fallback_dir {
                let _ = fs::remove_dir(dir);
            }
        }
    }
}

impl Drop for IpcServerHandle {
    fn drop(&mut self) {
        self.server.attach_ipc_roots_sync(None);
        self.roots_sync.mark_closed();
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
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
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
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
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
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
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if st.closed || st.server_roots == server_roots {
            return;
        }
        st.server_roots = server_roots;
        st.flush_if_changed();
    }

    pub(crate) fn mark_closed(&self) {
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.closed = true;
    }
}

struct AcceptLoopContext {
    server: Arc<CodeTools>,
    token: Arc<str>,
    sem: Arc<Semaphore>,
    roots_rx: watch::Receiver<Vec<PathBuf>>,
    active_roots_rx: watch::Receiver<Vec<PathBuf>>,
    roots_sync: Arc<SessionRootsSync>,
    shutdown_rx: oneshot::Receiver<()>,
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
    #[cfg(windows)]
    {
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
    }
    #[cfg(not(windows))]
    {
        for sys in ["/etc", "/proc", "/sys", "/dev", "/usr", "/bin", "/sbin"] {
            let sys_path = Path::new(sys);
            if rel_posix_under(sys_path, &canon_dir).is_some() {
                return Some(format!(
                    "the directory ({}) is inside a system directory ({sys})",
                    canon_dir.display()
                ));
            }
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
    let exists = out.iter().any(|existing| {
        if cfg!(any(windows, target_os = "macos")) {
            existing.eq_ignore_ascii_case(&candidate)
        } else {
            existing == &candidate
        }
    });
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

/// Starts the opt-in local IPC listener backed by `server` using default runtime discovery dir.
pub async fn start_ipc_server(
    server: Arc<McpServer>,
    plugin_root: Option<&Path>,
) -> std::io::Result<IpcServerHandle> {
    start_ipc_server_with_options(
        server,
        IpcServerOptions {
            runtime_dir: None,
            initial_roots: None,
            plugin_root: plugin_root.map(Path::to_path_buf),
        },
    )
    .await
}

/// Starts the local IPC listener with explicit options (used by production and integration tests).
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

    #[cfg(windows)]
    let (endpoint, first_pipe) = {
        use tokio::net::windows::named_pipe::ServerOptions;
        let pipe_name = format!(r"\\.\pipe\agyrs-ipc-{pid}-{short_id}");
        let pipe = ServerOptions::new()
            .first_pipe_instance(true)
            .reject_remote_clients(true)
            .create(&pipe_name)?;
        (pipe_name, pipe)
    };

    #[cfg(unix)]
    let (endpoint, unix_socket_path, unix_fallback_dir, listener) = {
        use std::os::unix::fs::PermissionsExt;
        use tokio::net::UnixListener;

        let candidate = runtime_dir.join(format!("agyrs-ipc-{pid}-{short_id}.sock"));
        let (sock_path, fallback_dir) = if candidate.as_os_str().len() > 96 {
            let fallback = std::env::temp_dir().join(format!("agyrs-ipc-{pid}-{short_id}"));
            ensure_private_dir(&fallback)?;
            let sp = fallback.join("s.sock");
            (sp, Some(fallback))
        } else {
            (candidate, None)
        };
        let _ = fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path)?;
        fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600))?;
        let ep = sock_path.to_string_lossy().into_owned();
        (ep, sock_path, fallback_dir, listener)
    };

    let base_record = SessionDiscoveryRecord {
        version: IPC_PROTOCOL_VERSION,
        pid,
        endpoint: endpoint.clone(),
        token: token.clone(),
        roots: initial_roots,
        created_at_ms,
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

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_IPC_CONNS));
    let ctx = AcceptLoopContext {
        roots_rx,
        active_roots_rx,
        roots_sync: Arc::clone(&roots_sync),
        server: Arc::clone(&server),
        token: Arc::from(token.as_str()),
        sem: Arc::clone(&sem),
        shutdown_rx,
    };

    #[cfg(windows)]
    let source = IpcAcceptSource::Windows {
        pipe_name: endpoint.clone(),
        current_pipe: Some(first_pipe),
    };

    #[cfg(unix)]
    let source = IpcAcceptSource::Unix(listener);

    let task = tokio::spawn(run_accept_loop(source, ctx));

    Ok(IpcServerHandle {
        #[cfg(test)]
        endpoint,
        #[cfg(test)]
        token,
        discovery_path,
        #[cfg(unix)]
        unix_socket_path,
        #[cfg(unix)]
        unix_fallback_dir,
        server,
        roots_sync,
        sem,
        shutdown_tx: Some(shutdown_tx),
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
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    match sem.try_acquire_owned() {
        Ok(permit) => {
            tokio::spawn(async move {
                let _permit = permit;
                handle_ipc_connection(stream, server, roots_rx, token).await;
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

enum IpcAcceptSource {
    #[cfg(windows)]
    Windows {
        pipe_name: String,
        current_pipe: Option<tokio::net::windows::named_pipe::NamedPipeServer>,
    },
    #[cfg(unix)]
    Unix(tokio::net::UnixListener),
}

impl IpcAcceptSource {
    async fn accept_one(
        &mut self,
        server: &Arc<CodeTools>,
        roots_rx: &watch::Receiver<Vec<PathBuf>>,
        token: &Arc<str>,
        sem: &Arc<Semaphore>,
    ) -> bool {
        match self {
            #[cfg(windows)]
            Self::Windows {
                pipe_name,
                current_pipe,
            } => {
                use tokio::net::windows::named_pipe::ServerOptions;
                let Some(pipe) = current_pipe.as_mut() else {
                    return false;
                };
                let connected = pipe.connect().await.is_ok();
                let prev = current_pipe.take();
                let keep_going = match ServerOptions::new()
                    .reject_remote_clients(true)
                    .create(pipe_name.as_str())
                {
                    Ok(next_pipe) => {
                        *current_pipe = Some(next_pipe);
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
                    );
                }
                keep_going
            }
            #[cfg(unix)]
            Self::Unix(listener) => match listener.accept().await {
                Ok((stream, _addr)) => {
                    spawn_connection_handler(
                        stream,
                        Arc::clone(server),
                        roots_rx.clone(),
                        Arc::clone(token),
                        Arc::clone(sem),
                    );
                    true
                }
                Err(_) => {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    true
                }
            },
        }
    }
}

async fn run_accept_loop(mut source: IpcAcceptSource, mut ctx: AcceptLoopContext) {
    let mut roots_open = true;
    let mut active_roots_open = true;
    let conn_roots_rx = ctx.roots_rx.clone();

    loop {
        tokio::select! {
            _ = &mut ctx.shutdown_rx => break,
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
            keep_going = source.accept_one(&ctx.server, &conn_roots_rx, &ctx.token, &ctx.sem) => {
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

async fn dispatch_call_frame(
    obj: &Map<String, Value>,
    server: &CodeTools,
    roots_rx: &watch::Receiver<Vec<PathBuf>>,
    authenticated: bool,
    expected_token: &str,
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
    if !server.has_tool(tool_name) {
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
        .call(
            tool_name,
            args,
            cwd,
            ToolCallOverrides {
                inline_max_bytes: max_bytes,
                call_timeout_secs: timeout_secs,
                entered_at: Some(std::time::Instant::now()),
                client_workspace_roots,
                #[cfg(windows)]
                cancel: None,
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
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half);

    let first_val = match read_frame_with_timeout(&mut reader).await {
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
            && (!is_forwardable_tool(tool_name) || !server.has_tool(tool_name))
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

        let call_val = match read_frame_with_timeout(&mut reader).await {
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
        let resp = dispatch_call_frame(call_obj, &server, &roots_rx, true, &token).await;
        let _ = write_ndjson_value(&mut write_half, &resp).await;
        return;
    }

    let resp = dispatch_call_frame(first_obj, &server, &roots_rx, false, &token).await;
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
}
