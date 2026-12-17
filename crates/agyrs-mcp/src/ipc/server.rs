//! Local IPC listener (Windows Named Pipe) attached to a resident `McpServer` or `UnifiedSession` via `CodeTools`.

#[cfg(test)]
pub(crate) use super::connection::handle_ipc_connection;
use super::connection::{
    SessionRegisteredCallback, fallback_error, handle_ipc_connection_with_session_hook,
};
#[cfg(test)]
use super::read_bounded_ndjson_line_buf;
use super::{
    IPC_PROTOCOL_VERSION, MAX_CONCURRENT_IPC_CONNS, SessionDiscoveryRecord, ensure_private_dir,
    generate_session_token, now_unix_ms, resolve_ipc_runtime_dir, write_discovery_file_atomic,
    write_ndjson_value,
};
use crate::protocol::CodeTools;
#[cfg(test)]
use crate::protocol::McpServer;
use crate::roots::merge_dynamic_roots;
use agyrs_core::paths::{
    canonicalize_best_effort, detect_unsafe_fallback_cwd, rel_posix_under, short_path_hash,
    short_str_hash,
};
use parking_lot::Mutex;
#[cfg(test)]
use serde_json::{Map, Value, json};
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
#[cfg(test)]
use tokio::io::BufReader;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinHandle;
use tokio::time::{Duration, timeout};
use tokio_util::sync::CancellationToken;

pub const IPC_SHUTDOWN_DRAIN_TIMEOUT_SECS: u64 = 15;
pub const IPC_SHUTDOWN_ACCEPT_STOP_TIMEOUT_SECS: u64 = 2;
pub const IPC_SHUTDOWN_CANCEL_GRACE_SECS: u64 = 6;

/// Options for configuring an IPC server instance (supports isolated directories in tests).
#[derive(Clone, Default)]
pub struct IpcServerOptions {
    pub runtime_dir: Option<PathBuf>,
    /// A hot-reload candidate must wait for activation before serving calls.
    pub start_paused: bool,
    pub initial_roots: Option<Vec<PathBuf>>,
    pub plugin_root: Option<PathBuf>,
    pub process_creation_100ns: Option<u64>,
    pub on_session_registered: Option<SessionRegisteredCallback>,
}

impl std::fmt::Debug for IpcServerOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IpcServerOptions")
            .field("runtime_dir", &self.runtime_dir)
            .field("start_paused", &self.start_paused)
            .field("initial_roots", &self.initial_roots)
            .field("plugin_root", &self.plugin_root)
            .field("process_creation_100ns", &self.process_creation_100ns)
            .field(
                "on_session_registered",
                &self.on_session_registered.as_ref().map(|_| "<callback>"),
            )
            .finish()
    }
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
    admission: Arc<IpcAdmission>,
    accept_cancel: CancellationToken,
    shutdown_token: CancellationToken,
    task: Option<JoinHandle<()>>,
}

#[derive(Default)]
struct IpcAdmission {
    paused: Mutex<bool>,
    in_flight: Arc<AtomicUsize>,
}

impl IpcAdmission {
    fn try_enter(&self) -> Option<InFlightGuard> {
        // Publish the count under the same lock as pause. Once pause returns a
        // drain probe sees every admitted call, even before its first task poll.
        let paused = self.paused.lock();
        if *paused {
            return None;
        }
        self.in_flight.fetch_add(1, Ordering::AcqRel);
        Some(InFlightGuard {
            counter: Arc::clone(&self.in_flight),
        })
    }
}

struct InFlightGuard {
    counter: Arc<AtomicUsize>,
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
    /// only when roots change or a failed scope release needs to be republished.
    pub fn sync_session_roots(&self, roots: &[PathBuf]) {
        let extra: Vec<_> = roots
            .iter()
            .map(|path| canonicalize_best_effort(path))
            .filter(|path| !self.server.is_spill_dir(path))
            .collect();
        self.roots_sync.sync_session_roots(&extra);
    }

    /// Returns a cloneable callback that immediately syncs server-published workspace roots
    /// (`roots/list`) into `session-<pid>.json`.
    pub fn server_roots_sync_hook(&self) -> Arc<dyn Fn(Vec<PathBuf>) + Send + Sync> {
        let roots_sync = Arc::clone(&self.roots_sync);
        Arc::new(move |roots| roots_sync.sync_server_roots(roots))
    }

    /// Returns the number of active IPC connections/calls currently being handled.
    pub fn in_flight_count(&self) -> usize {
        self.admission.in_flight.load(Ordering::Acquire)
    }

    /// Returns a shared handle to the active IPC call counter for drain status checks.
    pub fn in_flight_counter(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.admission.in_flight)
    }

    /// Stop admitting connections before the final drain probe. Resume if the
    /// candidate worker fails or if a previously admitted request is still busy.
    pub fn accept_pause_hook(&self) -> Arc<dyn Fn(bool) + Send + Sync> {
        let admission = Arc::clone(&self.admission);
        Arc::new(move |paused| *admission.paused.lock() = paused)
    }

    pub async fn shutdown(mut self) {
        self.server.attach_ipc(None);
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
    /// finish up to the drain cap without cancelling them, then cancel any stragglers and wait
    /// long enough for mutating rollback grace (`MUTATING_ROLLBACK_GRACE`, 5s) to finish.
    pub async fn drain_then_shutdown(mut self) {
        self.drain_then_shutdown_with_timeouts(
            Duration::from_secs(IPC_SHUTDOWN_ACCEPT_STOP_TIMEOUT_SECS),
            Duration::from_secs(IPC_SHUTDOWN_DRAIN_TIMEOUT_SECS),
            Duration::from_secs(IPC_SHUTDOWN_CANCEL_GRACE_SECS),
        )
        .await;
    }

    async fn drain_then_shutdown_with_timeouts(
        &mut self,
        accept_stop_timeout: Duration,
        drain_timeout: Duration,
        cancel_grace: Duration,
    ) {
        self.server.attach_ipc(None);
        self.roots_sync.mark_closed();
        self.cleanup_files();
        self.accept_cancel.cancel();
        if let Some(task) = self.task.take() {
            let _ = timeout(accept_stop_timeout, task).await;
        }
        let drained = timeout(
            drain_timeout,
            self.sem.acquire_many(MAX_CONCURRENT_IPC_CONNS as u32),
        )
        .await;
        self.shutdown_token.cancel();
        if drained.is_err() {
            let _ = timeout(
                cancel_grace,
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
        self.server.attach_ipc(None);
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
    safe_root_cache: HashMap<PathBuf, Option<PathBuf>>,
    sessions: Arc<agyrs_edits::WorkspaceSessions>,
    // Keep released leases out of memory even if replacing the discovery file failed.
    // Retry once per sync using the latest record under the same lock.
    scope_release_pending: bool,
    closed: bool,
}

impl SessionRootsState {
    fn safe_root(&mut self, path: &Path) -> Option<PathBuf> {
        if let Some(cached) = self.safe_root_cache.get(path) {
            return cached.clone();
        }
        let formatted = is_safe_initial_root(path, self.plugin_root.as_deref())
            .then(|| canonicalize_best_effort(path));
        if self.safe_root_cache.len() >= 128 {
            self.safe_root_cache.clear();
        }
        self.safe_root_cache
            .insert(path.to_path_buf(), formatted.clone());
        formatted
    }

    fn merged_roots(&mut self) -> (Vec<String>, bool) {
        let mut merged = Vec::new();
        if let Some(explicit) = self.explicit_initial_roots.as_deref() {
            for root in explicit {
                push_unique_root(&mut merged, root.clone());
            }
        }
        for path in self.server_roots.clone() {
            if let Some(root) = self.safe_root(&path) {
                push_unique_root(&mut merged, root.to_string_lossy().into_owned());
            }
        }
        // Only discovery roots may subsume one another. A declared child is still a distinct
        // workspace even when an active or tracked ancestor covers it.
        let declared = merged.len();
        let candidates = self
            .active_roots
            .iter()
            .chain(&self.tracked_roots)
            .chain(&self.extra_roots)
            .cloned()
            .collect::<Vec<_>>();
        let dynamic =
            merge_dynamic_roots(candidates.iter().filter_map(|path| self.safe_root(path)));
        for root in dynamic {
            if !merged[..declared]
                .iter()
                .any(|path| rel_posix_under(Path::new(path), &root).is_some())
            {
                merged.push(root.to_string_lossy().into_owned());
            }
        }
        if merged.is_empty() {
            return (self.fallback_initial_roots.clone(), false);
        }
        (merged, true)
    }

    fn session_hashes(&self) -> Vec<String> {
        const MAX_DISCOVERY_SESSIONS: usize = 32;
        let mut hashes = BTreeSet::new();
        for ids in self.sessions.snapshot().values() {
            for id in ids {
                hashes.insert(short_str_hash(id));
            }
        }
        if let Some(id) = agyrs_edits::environment_session_id() {
            hashes.insert(short_str_hash(&id));
        }
        hashes.into_iter().take(MAX_DISCOVERY_SESSIONS).collect()
    }

    fn needs_sync(&self, roots_changed: bool) -> bool {
        !self.closed
            && (roots_changed
                || self.scope_release_pending
                || self.record.sessions != self.session_hashes())
    }

    fn flush_if_changed(&mut self) {
        if self.closed {
            return;
        }
        let (merged, verified) = self.merged_roots();
        let sessions = self.session_hashes();
        if self.scope_release_pending
            || self.record.roots != merged
            || self.record.roots_verified != verified
            || self.record.sessions != sessions
        {
            let mut next = self.record.clone();
            next.roots = merged;
            next.roots_verified = verified;
            next.sessions = sessions;
            if write_discovery_file_atomic(&self.discovery_path, &next).is_ok() {
                self.record = next;
                self.scope_release_pending = false;
            }
        }
    }
}

/// Synchronized publisher for `session-<pid>.json` `"roots"`, shared between `CodeTools`
/// (immediate post-call sync) and the background accept loop (`roots/list` updates).
pub(crate) struct SessionRootsSync {
    state: Mutex<SessionRootsState>,
}

struct DefaultScopeLease {
    sync: Arc<SessionRootsSync>,
    key: String,
}

impl Drop for DefaultScopeLease {
    fn drop(&mut self) {
        let mut st = self.sync.state.lock();
        // Each in-flight call owns one occurrence, including simultaneous
        // requests for the same workspace from this worker.
        let scopes = &mut st.record.default_scopes;
        if let Some(index) = scopes.iter().position(|key| *key == self.key) {
            scopes.swap_remove(index);
            if !st.closed {
                st.scope_release_pending =
                    write_discovery_file_atomic(&st.discovery_path, &st.record).is_err();
            }
        }
    }
}

impl SessionRootsSync {
    /// Two already warm workers may simultaneously enter a third project. Publish
    /// the journal key before checking peers, without advertising a new IPC route.
    fn reserve_default_scope(
        self: &Arc<Self>,
        root: &Path,
    ) -> Result<Option<DefaultScopeLease>, String> {
        let mut st = self.state.lock();
        if st.closed {
            return Err("Checkpoint discovery closed. Specify session_id. [effects: none]".into());
        }
        if st.record.roots_verified
            && st
                .record
                .roots
                .iter()
                .any(|path| rel_posix_under(Path::new(path), root).is_some())
        {
            return Ok(None);
        }
        let key = short_path_hash(root);
        let mut next = st.record.clone();
        next.default_scopes.push(key.clone());
        write_discovery_file_atomic(&st.discovery_path, &next).map_err(|err| {
            format!("Cannot register checkpoint root: {err}. Specify session_id. [effects: none]")
        })?;
        st.record = next;
        st.scope_release_pending = false;
        Ok(Some(DefaultScopeLease {
            sync: Arc::clone(self),
            key,
        }))
    }

    pub(crate) fn sync_session_roots(&self, roots: &[PathBuf]) {
        let mut st = self.state.lock();
        if !st.needs_sync(st.extra_roots.as_slice() != roots) {
            return;
        }
        st.extra_roots = roots.to_vec();
        st.flush_if_changed();
    }

    pub(crate) fn try_claim_or_match_roots(&self, incoming: &[PathBuf], allow_claim: bool) -> bool {
        if incoming.is_empty() {
            return false;
        }
        let mut st = self.state.lock();
        if st.closed {
            return false;
        }
        if !st.record.roots_verified {
            // Claiming one of several indistinguishable workers would leave
            // the next workspace with a false single candidate.
            if !allow_claim {
                return false;
            }
            st.active_roots = incoming.to_vec();
            st.flush_if_changed();
            return true;
        }
        incoming.iter().any(|inc| {
            let inc_canon = canonicalize_best_effort(inc);
            st.record.roots.iter().any(|existing| {
                let ex_canon = canonicalize_best_effort(Path::new(existing));
                rel_posix_under(&ex_canon, &inc_canon).is_some()
                    || rel_posix_under(&inc_canon, &ex_canon).is_some()
            })
        })
    }

    pub(crate) fn sync_active_and_tracked_roots(
        &self,
        active_roots: &[PathBuf],
        tracked_roots: &[PathBuf],
    ) {
        let mut st = self.state.lock();
        let active_changed = st.active_roots.as_slice() != active_roots;
        let tracked_changed = st.tracked_roots.as_slice() != tracked_roots;
        if !st.needs_sync(active_changed || tracked_changed) {
            return;
        }
        if active_changed {
            st.active_roots = active_roots.to_vec();
        }
        if tracked_changed {
            st.tracked_roots = tracked_roots.to_vec();
        }
        st.flush_if_changed();
    }

    pub(crate) fn sync_server_roots(&self, server_roots: Vec<PathBuf>) {
        let mut st = self.state.lock();
        if !st.needs_sync(st.server_roots != server_roots) {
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
    admission: Arc<IpcAdmission>,
    roots_rx: watch::Receiver<Vec<PathBuf>>,
    active_roots_rx: watch::Receiver<Vec<PathBuf>>,
    roots_sync: Arc<SessionRootsSync>,
    shutdown_token: CancellationToken,
    on_session_registered: Option<SessionRegisteredCallback>,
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
    let _ = super::sweep_stale_discovery_files_with(
        &runtime_dir,
        &["session-", "supervisor-"],
        pid,
        created_at_ms,
        super::is_owned_process_record_alive,
    );
    let active_roots_rx = server.subscribe_active_roots();
    let explicit_initial_roots = options
        .initial_roots
        .as_deref()
        .map(|roots| format_safe_roots(roots, options.plugin_root.as_deref()));
    let fallback_initial_roots = if explicit_initial_roots.is_none() {
        std::env::current_dir()
            .ok()
            .filter(|cwd| is_safe_initial_root(cwd, options.plugin_root.as_deref()))
            .map(|cwd| canonicalize_best_effort(&cwd))
            .filter(|cwd| !server.is_spill_dir(cwd))
            .map(|cwd| vec![cwd.to_string_lossy().into_owned()])
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let initial_server_roots = roots_rx.borrow().clone();
    let initial_active_roots = active_roots_rx.borrow().clone();
    let initial_tracked_roots = server.tracked_workspace_roots();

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
        roots: Vec::new(),
        roots_verified: false,
        default_scopes: Vec::new(),
        sessions: Vec::new(),
        created_at_ms,
        process_creation_100ns: options.process_creation_100ns,
        build_profile: Some(super::current_ipc_build_profile().to_string()),
    };
    let mut state = SessionRootsState {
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
        sessions: Arc::clone(server.sessions()),
        scope_release_pending: false,
        closed: false,
    };
    (state.record.roots, state.record.roots_verified) = state.merged_roots();
    state.record.sessions = state.session_hashes();
    write_discovery_file_atomic(&discovery_path, &state.record)?;
    let roots_sync = Arc::new(SessionRootsSync {
        state: Mutex::new(state),
    });
    let sync_for_hook = Arc::clone(&roots_sync);
    let sync_for_scope = Arc::clone(&roots_sync);
    server
        .sessions()
        .set_default_scope_guard(Some(Arc::new(move |root| {
            let lease = sync_for_scope.reserve_default_scope(root)?;
            super::client::check_default_scope(&runtime_dir, root)?;
            Ok(lease.map(|lease| Box::new(lease) as Box<dyn Send + Sync>))
        })));
    server.attach_ipc(Some(crate::protocol::IpcBinding {
        sync: Arc::new(move |active, tracked| {
            sync_for_hook.sync_active_and_tracked_roots(active, tracked);
        }),
        default_runtime: options.runtime_dir.is_none(),
    }));

    let accept_cancel = CancellationToken::new();
    let shutdown_token = CancellationToken::new();
    let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_IPC_CONNS));
    let admission = Arc::new(IpcAdmission {
        paused: Mutex::new(options.start_paused),
        ..Default::default()
    });
    let mut ctx = AcceptLoopContext {
        roots_rx,
        active_roots_rx,
        roots_sync: Arc::clone(&roots_sync),
        server: Arc::clone(&server),
        token: Arc::from(token.as_str()),
        sem: Arc::clone(&sem),
        admission: Arc::clone(&admission),
        shutdown_token: shutdown_token.clone(),
        on_session_registered: options.on_session_registered,
    };

    #[cfg(test)]
    let handle_endpoint = endpoint.clone();
    let mut source = IpcAcceptSource {
        pipe_name: endpoint,
        current_pipe: Some(first_pipe),
    };

    let stop = accept_cancel.clone();
    let task = tokio::spawn(async move {
        let mut backoff = agyrs_core::background::PanicBackoff::default();
        while backoff
            .retry_after_panic(
                "IPC listener",
                &stop,
                run_accept_loop(&mut source, &mut ctx),
            )
            .await
        {}
    });

    Ok(IpcServerHandle {
        #[cfg(test)]
        endpoint: handle_endpoint,
        #[cfg(test)]
        token,
        discovery_path,
        server,
        roots_sync,
        sem,
        admission,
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

#[derive(Clone)]
struct ConnSpawnCtx {
    server: Arc<CodeTools>,
    roots_sync: Arc<SessionRootsSync>,
    token: Arc<str>,
    sem: Arc<Semaphore>,
    admission: Arc<IpcAdmission>,
    shutdown_token: CancellationToken,
    on_session_registered: Option<SessionRegisteredCallback>,
}

fn spawn_connection_handler<S>(
    stream: S,
    ctx: &ConnSpawnCtx,
    roots_rx: watch::Receiver<Vec<PathBuf>>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let server = Arc::clone(&ctx.server);
    let roots_sync = Arc::clone(&ctx.roots_sync);
    let token = Arc::clone(&ctx.token);
    let shutdown_token = ctx.shutdown_token.clone();
    let on_session_registered = ctx.on_session_registered.as_ref().map(Arc::clone);
    match Arc::clone(&ctx.sem).try_acquire_owned() {
        Ok(permit) => {
            let Some(guard) = ctx.admission.try_enter() else {
                // Disconnect before handshake so the CLI can try the next worker.
                return;
            };
            tokio::spawn(async move {
                let _permit = permit;
                let _guard = guard;
                handle_ipc_connection_with_session_hook(
                    stream,
                    server,
                    Some(roots_sync),
                    roots_rx,
                    token,
                    shutdown_token,
                    on_session_registered,
                )
                .await;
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
        ctx: &ConnSpawnCtx,
        roots_rx: &watch::Receiver<Vec<PathBuf>>,
    ) -> bool {
        use tokio::net::windows::named_pipe::ServerOptions;
        let Some(pipe) = self.current_pipe.as_mut() else {
            return false;
        };
        let connected = pipe.connect().await.is_ok();
        let next = ServerOptions::new()
            .reject_remote_clients(true)
            .create(self.pipe_name.as_str())
            .ok();
        let keep_going = next.is_some();
        let prev = std::mem::replace(&mut self.current_pipe, next);
        if connected && let Some(stream) = prev {
            spawn_connection_handler(stream, ctx, roots_rx.clone());
        }
        keep_going
    }
}

async fn run_accept_loop(source: &mut IpcAcceptSource, ctx: &mut AcceptLoopContext) {
    let mut roots_open = true;
    let mut active_roots_open = true;
    let conn_roots_rx = ctx.roots_rx.clone();
    let conn_ctx = ConnSpawnCtx {
        server: Arc::clone(&ctx.server),
        roots_sync: Arc::clone(&ctx.roots_sync),
        token: Arc::clone(&ctx.token),
        sem: Arc::clone(&ctx.sem),
        admission: Arc::clone(&ctx.admission),
        shutdown_token: ctx.shutdown_token.clone(),
        on_session_registered: ctx.on_session_registered.as_ref().map(Arc::clone),
    };

    loop {
        tokio::select! {
            changed = ctx.roots_rx.changed(), if roots_open => {
                if changed.is_ok() {
                    update_server_discovery_roots(ctx);
                } else {
                    roots_open = false;
                }
            }
            changed = ctx.active_roots_rx.changed(), if active_roots_open => {
                if changed.is_ok() {
                    update_active_discovery_roots(ctx);
                } else {
                    active_roots_open = false;
                }
            }
            keep_going = source.accept_one(&conn_ctx, &conn_roots_rx) => {
                if !keep_going {
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::client::try_forward_tool_in_dir;
    use crate::tools::register_tools_with_mode;

    #[test]
    fn discovery_merges_dynamic_sources_and_preserves_nested_declarations() {
        let parent = PathBuf::from("D:/repo");
        let child = PathBuf::from("D:/repo/lib");
        let nested = PathBuf::from("D:/repo/lib/src");
        let mut state = SessionRootsState {
            discovery_path: PathBuf::new(),
            record: serde_json::from_value(json!({
                "version": IPC_PROTOCOL_VERSION, "pid": 1, "endpoint": "test", "token": "test"
            }))
            .unwrap(),
            explicit_initial_roots: None,
            fallback_initial_roots: vec!["D:/fallback".into()],
            plugin_root: None,
            server_roots: Vec::new(),
            active_roots: vec![nested.clone()],
            tracked_roots: vec![child.clone()],
            extra_roots: Vec::new(),
            safe_root_cache: [parent.clone(), child, nested.clone()]
                .into_iter()
                .map(|path| (path.clone(), Some(path)))
                .collect(),
            sessions: Arc::new(agyrs_edits::WorkspaceSessions::default()),
            scope_release_pending: false,
            closed: false,
        };
        assert_eq!(state.merged_roots(), (vec!["D:/repo/lib".to_owned()], true));
        state.extra_roots.push(parent);
        assert_eq!(state.merged_roots(), (vec!["D:/repo".to_owned()], true));
        state.explicit_initial_roots = Some(vec!["D:/repo/lib".into()]);
        state.server_roots.push(nested);
        assert_eq!(
            state.merged_roots().0,
            ["D:/repo/lib", "D:/repo/lib/src", "D:/repo"]
        );
        state.extra_roots.clear();
        assert_eq!(state.merged_roots().0, ["D:/repo/lib", "D:/repo/lib/src"]);
    }

    #[tokio::test]
    async fn failed_scope_release_retries_on_unchanged_roots_until_closed() {
        use std::os::windows::fs::OpenOptionsExt;

        let base = std::env::temp_dir().join(format!("agy-ipc-scope-{}", generate_session_token()));
        let root = base.join("workspace");
        fs::create_dir_all(&root).unwrap();
        let (_tx, roots_rx) = watch::channel(Vec::new());
        let handle = start_ipc_server_for_tools(
            Arc::new(CodeTools::new(Vec::new(), false)),
            roots_rx,
            IpcServerOptions {
                runtime_dir: Some(base.join("ipc")),
                initial_roots: Some(Vec::new()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let sync = Arc::clone(&handle.roots_sync);
        let path = handle.discovery_path().to_owned();
        let read =
            || SessionDiscoveryRecord::from_json_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let reserve = || sync.reserve_default_scope(&root).unwrap().unwrap();
        let block_replace = || {
            fs::File::options()
                .read(true)
                .share_mode(0)
                .open(&path)
                .unwrap()
        };
        let original = read();
        let updates: [fn(&SessionRootsSync); 3] = [
            |s| s.sync_active_and_tracked_roots(&[], &[]),
            |s| s.sync_server_roots(Vec::new()),
            |s| s.sync_session_roots(&[]),
        ];
        for update in updates {
            let lease = reserve();
            let leased = read();
            assert_eq!(leased.default_scopes, [short_path_hash(&root)]);
            // Both the release and the first retry fail while Windows denies replacement.
            let lock = block_replace();
            drop(lease);
            assert!(sync.state.lock().record.default_scopes.is_empty());
            update(&sync);
            drop(lock);
            assert_eq!(read(), leased);
            update(&sync);
            assert_eq!(read(), original);
            assert!(!sync.state.lock().scope_release_pending);
        }

        let held = reserve();
        let other = reserve();
        let lock = block_replace();
        drop(other);
        drop(lock);
        assert_eq!(sync.state.lock().record.default_scopes.len(), 1);
        handle.shutdown().await;
        sync.sync_session_roots(&[]);
        drop(held);
        assert!(!path.exists(), "late sync or lease drop rewrote discovery");
        fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn ipc_forwards_client_workspace_roots_for_sibling_apply_and_checkpoint() {
        if !crate::isolated_plugin_data::in_child() {
            return;
        }
        let base = std::env::temp_dir().join("agy-ipc-sib");
        let ipc_dir = base.join("rt");
        let root_a = base.join("repo-a");
        let root_b = base.join("repo-b");
        let unrelated = base.join("unrelated");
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
                ..Default::default()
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
                start_paused: true,
                runtime_dir: Some(ipc_dir.clone()),
                initial_roots: Some(vec![root.clone()]),
                plugin_root: None,
                process_creation_100ns: None,
                ..Default::default()
            },
        )
        .await
        .expect("start ipc server");

        let counter = handle.in_flight_counter();
        let set_paused = handle.accept_pause_hook();
        let early =
            try_forward_tool_in_dir("batch_search", &Map::new(), &root, 9_800, 1, Some(&ipc_dir))
                .await;
        assert!(
            early.is_none(),
            "a candidate cannot accept calls before activation"
        );
        set_paused(false);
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

        set_paused(true);
        let blocked =
            try_forward_tool_in_dir("batch_search", &Map::new(), &root, 9_800, 1, Some(&ipc_dir))
                .await;
        assert!(
            blocked.is_none(),
            "a paused worker must not accept a new call"
        );
        assert_eq!(handle.in_flight_count(), 1, "original handler is draining");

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

        set_paused(false);
        release.notify_one();
        let resumed =
            try_forward_tool_in_dir("batch_search", &Map::new(), &root, 9_800, 2, Some(&ipc_dir))
                .await
                .expect("worker accepts requests after aborted swap");
        assert_eq!(resumed.text, "ipc-tracked-ok");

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
                ..Default::default()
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

    #[tokio::test]
    async fn ipc_server_drain_then_shutdown_waits_cancel_grace_for_rollback() {
        use crate::protocol::RegisteredTool;
        use agyrs_core::ToolOutput;
        use std::sync::atomic::AtomicBool;
        use tokio::sync::Notify;

        let base = std::env::temp_dir().join(format!(
            "agyrs_ipc_cancel_grace_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("ws");
        let ipc_dir = base.join("ipc");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&ipc_dir).unwrap();

        let started = Arc::new(Notify::new());
        let rollback_done = Arc::new(AtomicBool::new(false));
        let started_tool = Arc::clone(&started);
        let rollback_done_tool = Arc::clone(&rollback_done);
        let tool = RegisteredTool {
            name: "apply_edits".to_string(),
            definition: json!({ "name": "apply_edits", "inputSchema": { "type": "object" } }),
            handler: Arc::new(move |_args, _root, overrides| {
                let started_tool = Arc::clone(&started_tool);
                let rollback_done_tool = Arc::clone(&rollback_done_tool);
                Box::pin(async move {
                    let cancel = overrides.cancel.expect("cancel token");
                    started_tool.notify_one();
                    cancel.cancelled().await;
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    rollback_done_tool.store(true, Ordering::Release);
                    ToolOutput::err("rolled back")
                })
            }),
        };

        let tools = Arc::new(CodeTools::new(vec![tool], true));
        let (_roots_tx, roots_rx) = watch::channel(vec![root.clone()]);
        let mut handle = start_ipc_server_for_tools(
            tools,
            roots_rx,
            IpcServerOptions {
                runtime_dir: Some(ipc_dir.clone()),
                initial_roots: Some(vec![root.clone()]),
                plugin_root: None,
                process_creation_100ns: None,
                ..Default::default()
            },
        )
        .await
        .expect("start ipc server");

        let call_dir = ipc_dir.clone();
        let call_root = root.clone();
        let client_task = tokio::spawn(async move {
            let args = Map::new();
            try_forward_tool_in_dir("apply_edits", &args, &call_root, 9_800, 30, Some(&call_dir))
                .await
        });

        timeout(Duration::from_secs(2), started.notified())
            .await
            .expect("ipc call entered handler");

        const _: () = assert!(
            IPC_SHUTDOWN_CANCEL_GRACE_SECS >= 6,
            "cancel grace must cover MUTATING_ROLLBACK_GRACE (5s)"
        );
        handle
            .drain_then_shutdown_with_timeouts(
                Duration::from_millis(50),
                Duration::from_millis(20),
                Duration::from_secs(IPC_SHUTDOWN_CANCEL_GRACE_SECS),
            )
            .await;

        assert!(
            rollback_done.load(Ordering::Acquire),
            "drain_then_shutdown must wait for post-cancel rollback grace before returning"
        );
        let out = timeout(Duration::from_secs(2), client_task)
            .await
            .expect("ipc client completed")
            .expect("client task join")
            .expect("ipc call response");
        assert!(out.is_error);
        assert_eq!(out.text, "rolled back");

        let _ = fs::remove_dir_all(&base);
    }
}
