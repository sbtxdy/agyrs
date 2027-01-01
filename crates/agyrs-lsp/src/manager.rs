mod diagnostics;
mod reclaim;
mod startup;
mod status;

use crate::client::LspClient;
use crate::client_ready::StartCancelToken;
use crate::detect::{find_project_root, resolve_explicit_path, resolve_language_server};
use crate::timeouts::{StartTimeout, query_timeout};
use crate::transport::{LspTransport, TransportRegistry};
use crate::types::{
    LspDetectedServer, LspError, LspLanguage, LspLocation, LspRenamePlan, LspServerState,
    LspServerStatusSnapshot,
};
use agyrs_core::env_flags::env_var_is_truthy;
use agyrs_core::paths::{canonicalize_best_effort, rel_posix_under, to_posix_path};
pub use diagnostics::LspFileDiagnostics;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::sync::Mutex as AsyncMutex;

const DEFAULT_MAX_SERVERS: usize = 4;
const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 600;
pub fn is_lsp_disabled() -> bool {
    env_var_is_truthy("AGYRS_LSP_DISABLE")
}

struct ManagedSlot {
    init_lock: AsyncMutex<()>,
    active_start_cancel: Mutex<Option<StartCancelToken>>,
    transports: TransportRegistry,
    client: Mutex<Option<Arc<LspClient>>>,
    state: Mutex<LspServerState>,
    last_error: Mutex<Option<String>>,
    failures: Mutex<startup::StartFailures>,
    server_name: Mutex<String>,
    last_used_tick: AtomicU64,
    last_used_at: Mutex<Instant>,
    stop_epoch: AtomicU64,
    in_use: AtomicUsize,
}

struct SlotUseGuard<'a> {
    manager: &'a LspManager,
    slot: Arc<ManagedSlot>,
}

impl<'a> SlotUseGuard<'a> {
    fn acquire(manager: &'a LspManager, slot: Arc<ManagedSlot>) -> Self {
        slot.in_use.fetch_add(1, Ordering::AcqRel);
        Self { manager, slot }
    }
}

impl Drop for SlotUseGuard<'_> {
    fn drop(&mut self) {
        *self.slot.last_used_at.lock() = Instant::now();
        if self.slot.in_use.fetch_sub(1, Ordering::AcqRel) == 1 {
            for client in self.manager.take_lru_victims() {
                if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                    runtime.spawn(async move {
                        client.shutdown().await;
                    });
                } else {
                    client.force_kill_now();
                }
            }
        }
    }
}

type BoxedGroupFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

struct JoinAll<'a, T> {
    futures: Vec<Option<BoxedGroupFuture<'a, T>>>,
    results: Vec<Option<T>>,
    remaining: usize,
}

impl<T: Unpin> Future for JoinAll<'_, T> {
    type Output = Vec<T>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        for (slot, out) in this.futures.iter_mut().zip(this.results.iter_mut()) {
            if let Some(fut) = slot.as_mut()
                && let Poll::Ready(val) = fut.as_mut().poll(cx)
            {
                *out = Some(val);
                *slot = None;
                this.remaining -= 1;
            }
        }
        if this.remaining == 0 {
            let completed = this.results.iter_mut().filter_map(Option::take).collect();
            Poll::Ready(completed)
        } else {
            Poll::Pending
        }
    }
}

fn join_all_boxed<'a, T>(futures: Vec<BoxedGroupFuture<'a, T>>) -> JoinAll<'a, T> {
    let len = futures.len();
    let mut results = Vec::with_capacity(len);
    results.resize_with(len, || None);
    JoinAll {
        futures: futures.into_iter().map(Some).collect(),
        results,
        remaining: len,
    }
}

struct ActiveStartGuard<'a> {
    slot: &'a ManagedSlot,
}

impl Drop for ActiveStartGuard<'_> {
    fn drop(&mut self) {
        *self.slot.active_start_cancel.lock() = None;
    }
}

impl ManagedSlot {
    fn new(server_name: String, tick: u64) -> Self {
        Self {
            init_lock: AsyncMutex::new(()),
            active_start_cancel: Mutex::new(None),
            transports: TransportRegistry::default(),
            client: Mutex::new(None),
            state: Mutex::new(LspServerState::Stopped),
            last_error: Mutex::new(None),
            failures: Mutex::default(),
            server_name: Mutex::new(server_name),
            last_used_tick: AtomicU64::new(tick),
            last_used_at: Mutex::new(Instant::now()),
            stop_epoch: AtomicU64::new(0),
            in_use: AtomicUsize::new(0),
        }
    }

    fn touch(&self, tick: u64) {
        self.last_used_tick.store(tick, Ordering::Relaxed);
        *self.last_used_at.lock() = Instant::now();
    }
}

/// Manages lazily started per-project/language LSP servers with LRU eviction and idle shutdown.
pub struct LspManager {
    watch_external: AtomicBool,
    slots: Mutex<HashMap<(PathBuf, LspLanguage), Arc<ManagedSlot>>>,
    tick: AtomicU64,
    shutdown_epoch: AtomicU64,
    max_servers: usize,
    idle_timeout: Duration,
    force_disabled: bool,
    bin_overrides: HashMap<LspLanguage, PathBuf>,
}

impl LspManager {
    /// Only resident MCP and broker processes reuse servers across independent
    /// requests. One-shot commands must never create a directory watcher.
    pub fn enable_external_changes(&self) {
        self.watch_external.store(true, Ordering::Release);
    }

    pub fn global() -> &'static Self {
        static GLOBAL: OnceLock<LspManager> = OnceLock::new();
        GLOBAL.get_or_init(Self::from_env)
    }

    pub fn new_ephemeral() -> Self {
        Self::with_limits(
            DEFAULT_MAX_SERVERS,
            Duration::from_secs(DEFAULT_IDLE_TIMEOUT_SECS),
        )
    }

    pub fn from_env() -> Self {
        let max_servers = std::env::var("AGYRS_LSP_MAX_SERVERS")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .map(|v| v.clamp(1, 16))
            .unwrap_or(DEFAULT_MAX_SERVERS);
        let idle_secs = std::env::var("AGYRS_LSP_IDLE_TIMEOUT_SECS")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map(|v| v.clamp(5, 86_400))
            .unwrap_or(DEFAULT_IDLE_TIMEOUT_SECS);
        Self::with_limits(max_servers, Duration::from_secs(idle_secs))
    }

    pub fn with_limits(max_servers: usize, idle_timeout: Duration) -> Self {
        Self::with_overrides(max_servers, idle_timeout, false, HashMap::new())
    }

    pub fn with_overrides(
        max_servers: usize,
        idle_timeout: Duration,
        force_disabled: bool,
        bin_overrides: HashMap<LspLanguage, PathBuf>,
    ) -> Self {
        Self {
            watch_external: AtomicBool::new(false),
            slots: Mutex::new(HashMap::new()),
            tick: AtomicU64::new(1),
            shutdown_epoch: AtomicU64::new(0),
            max_servers: max_servers.max(1),
            idle_timeout,
            force_disabled,
            bin_overrides,
        }
    }

    fn is_disabled(&self) -> bool {
        self.force_disabled || is_lsp_disabled()
    }

    fn resolve_server_for_slot(
        &self,
        lang: LspLanguage,
        project_root: &Path,
    ) -> Result<LspDetectedServer, LspError> {
        if let Some(override_path) = self.bin_overrides.get(&lang) {
            return resolve_explicit_path(lang, override_path, project_root);
        }
        resolve_language_server(lang, project_root)
    }

    fn next_tick(&self) -> u64 {
        self.tick.fetch_add(1, Ordering::Relaxed)
    }

    async fn get_or_start_client(
        &self,
        project_root: &Path,
        boundary_root: &Path,
        lang: LspLanguage,
        start_cap: Option<Duration>,
    ) -> Result<(Arc<LspClient>, SlotUseGuard<'_>), LspError> {
        let entered = tokio::time::Instant::now();
        // Keep the startup state machine off every semantic request's stack.
        let (client, lease) = Box::pin(self.acquire_client(project_root, lang, start_cap)).await?;
        // Edits may arrive during initialization too. Flush after releasing
        // the startup lock, while the lease still protects the client.
        client
            .flush_external_changes(
                boundary_root,
                start_cap.map(|cap| cap.saturating_sub(entered.elapsed())),
            )
            .await?;
        Ok((client, lease))
    }

    async fn acquire_client(
        &self,
        project_root: &Path,
        lang: LspLanguage,
        start_cap: Option<Duration>,
    ) -> Result<(Arc<LspClient>, SlotUseGuard<'_>), LspError> {
        if self.is_disabled() {
            return Err(LspError::Disabled);
        }
        let entered = tokio::time::Instant::now();
        self.evict_idle_clients().await;

        let canon_root = canonicalize_best_effort(project_root);
        let key = (canon_root.clone(), lang);
        let tick = self.next_tick();

        let lease = {
            let mut map = self.slots.lock();
            let slot = map
                .entry(key)
                .or_insert_with(|| Arc::new(ManagedSlot::new(lang.as_str().to_string(), tick)));
            slot.touch(tick);
            SlotUseGuard::acquire(self, Arc::clone(slot))
        };
        let slot = Arc::clone(&lease.slot);

        let fast_client = slot.client.lock().as_ref().cloned();
        if let Some(existing_client) = fast_client
            && existing_client.can_reuse()
        {
            slot.touch(self.next_tick());
            return Ok((existing_client, lease));
        }

        let start_global_epoch = self.shutdown_epoch.load(Ordering::Acquire);
        let start_slot_epoch = slot.stop_epoch.load(Ordering::Acquire);
        let _init_guard = if let Some(cap) = start_cap {
            tokio::time::timeout_at(entered + cap, slot.init_lock.lock())
                .await
                .map_err(|_| LspError::Timeout {
                    method: "initialize (waiting for concurrent startup)".into(),
                    timeout_ms: crate::client_ready::timeout_ms(cap),
                })?
        } else {
            slot.init_lock.lock().await
        };
        if self.shutdown_epoch.load(Ordering::Acquire) != start_global_epoch
            || slot.stop_epoch.load(Ordering::Acquire) != start_slot_epoch
        {
            return Err(LspError::startup_cancelled());
        }
        let locked_client = slot.client.lock().as_ref().cloned();
        if let Some(existing_client) = locked_client
            && existing_client.can_reuse()
        {
            slot.touch(self.next_tick());
            return Ok((existing_client, lease));
        }

        slot.check_backoff()?;
        let cancel = StartCancelToken::new();
        *slot.active_start_cancel.lock() = Some(cancel.clone());
        let _start_guard = ActiveStartGuard { slot: &slot };
        if self.shutdown_epoch.load(Ordering::Acquire) != start_global_epoch
            || slot.stop_epoch.load(Ordering::Acquire) != start_slot_epoch
        {
            cancel.cancel();
            *slot.state.lock() = LspServerState::Stopped;
            return Err(LspError::startup_cancelled());
        }

        let detected = self
            .resolve_server_for_slot(lang, &canon_root)
            .inspect_err(|err| slot.start_failed(err))?;
        *slot.server_name.lock() = detected.server_name.clone();
        *slot.last_error.lock() = None;

        // Expiring the caller's remaining budget cancels only this attempt.
        // Keep the server's own handshake timeout inside the backoff boundary.
        let start = LspClient::start(
            detected,
            StartTimeout::for_language(lang),
            cancel,
            &slot.transports,
            self.watch_external.load(Ordering::Acquire),
        );
        let result = if let Some(cap) = start_cap {
            let deadline = entered + cap;
            let exhausted = || {
                *slot.state.lock() = LspServerState::Stopped;
                LspError::Timeout {
                    method: "initialize (caller budget exhausted)".into(),
                    timeout_ms: crate::client_ready::timeout_ms(cap),
                }
            };
            if tokio::time::Instant::now() >= deadline {
                return Err(exhausted());
            }
            tokio::time::timeout_at(deadline, start)
                .await
                .map_err(|_| exhausted())?
        } else {
            start.await
        };
        match result {
            Ok(client) => {
                if self.shutdown_epoch.load(Ordering::Acquire) != start_global_epoch
                    || slot.stop_epoch.load(Ordering::Acquire) != start_slot_epoch
                {
                    client.force_kill_now();
                    *slot.state.lock() = LspServerState::Stopped;
                    return Err(LspError::startup_cancelled());
                }
                *slot.client.lock() = Some(Arc::clone(&client));
                *slot.state.lock() = LspServerState::Ready;
                slot.touch(self.next_tick());
                self.schedule_idle_shutdown(&slot, &client);
                for victim in self.take_lru_victims() {
                    victim.shutdown().await;
                }
                Ok((client, lease))
            }
            Err(err) => {
                if self.shutdown_epoch.load(Ordering::Acquire) != start_global_epoch
                    || slot.stop_epoch.load(Ordering::Acquire) != start_slot_epoch
                {
                    *slot.state.lock() = LspServerState::Stopped;
                    *slot.last_error.lock() = None;
                    return Err(LspError::startup_cancelled());
                }
                slot.start_failed(&err);
                Err(err)
            }
        }
    }

    pub async fn call_hierarchy_at(
        &self,
        file: &Path,
        cursor: ((u32, u32), &str),
        boundary_root: &Path,
        incoming: bool,
        timeout: Duration,
    ) -> Result<crate::CallHierarchy, LspError> {
        let lang = LspLanguage::from_path(file)
            .ok_or_else(|| LspError::UnsupportedLanguage(file.display().to_string()))?;
        let project_root = find_project_root(file, lang, boundary_root);
        let (client, _lease) = self
            .get_or_start_client(&project_root, boundary_root, lang, Some(timeout))
            .await?;
        client
            .call_hierarchy(file, cursor, incoming, query_timeout(Some(timeout)))
            .await
    }

    pub async fn inspect_at(
        &self,
        file: &Path,
        cursor: ((u32, u32), &str),
        boundary_root: &Path,
        timeout: Option<Duration>,
    ) -> Result<crate::LspInspection, LspError> {
        self.inspect_with_options(file, cursor, boundary_root, timeout, false, None)
            .await
    }

    pub async fn inspect_with_options(
        &self,
        file: &Path,
        cursor: ((u32, u32), &str),
        boundary_root: &Path,
        timeout: Option<Duration>,
        warm_only: bool,
        hint_lines: Option<(usize, usize)>,
    ) -> Result<crate::LspInspection, LspError> {
        let lang = LspLanguage::from_path(file)
            .ok_or_else(|| LspError::UnsupportedLanguage(file.display().to_string()))?;
        let (client, _lease) = if warm_only {
            let pair = self
                .warm_client(file, boundary_root)
                .ok_or_else(|| LspError::Protocol {
                    method: "inspect".into(),
                    message: "no ready LSP for this project".into(),
                })?;
            pair.0
                .flush_external_changes(boundary_root, timeout)
                .await?;
            pair
        } else {
            let project_root = find_project_root(file, lang, boundary_root);
            self.get_or_start_client(&project_root, boundary_root, lang, timeout)
                .await?
        };
        client
            .inspect(file, cursor, query_timeout(timeout), hint_lines)
            .await
    }

    /// Queries semantic references at 0-based `(line0, utf8_byte_col0)` returning `(server_name, locations)`.
    pub async fn references_at(
        &self,
        file: &Path,
        pos0: (u32, u32),
        include_declaration: bool,
        boundary_root: &Path,
        timeout: Option<Duration>,
    ) -> Result<(String, Vec<LspLocation>), LspError> {
        self.references_at_checked(
            file,
            (pos0, None),
            include_declaration,
            boundary_root,
            timeout,
        )
        .await
    }

    /// Bind a resolved cursor to the source revision across startup and retries.
    pub async fn references_at_checked(
        &self,
        file: &Path,
        cursor: ((u32, u32), Option<&str>),
        include_declaration: bool,
        boundary_root: &Path,
        timeout: Option<Duration>,
    ) -> Result<(String, Vec<LspLocation>), LspError> {
        let lang = LspLanguage::from_path(file)
            .ok_or_else(|| LspError::UnsupportedLanguage(file.display().to_string()))?;
        let project_root = find_project_root(file, lang, boundary_root);
        let (client, _lease) = self
            .get_or_start_client(&project_root, boundary_root, lang, None)
            .await?;
        let server_name = client.detected().server_name.clone();
        let locs = client
            .references(file, cursor, include_declaration, query_timeout(timeout))
            .await?;
        Ok((server_name, locs))
    }

    /// Computes a CAS-ready cross-file rename plan using LSP `prepareRename` + `rename`.
    pub async fn prepare_and_rename(
        &self,
        file: &Path,
        pos0: (u32, u32),
        new_name: &str,
        allowed_roots: &[PathBuf],
        boundary_root: &Path,
        timeout: Option<Duration>,
    ) -> Result<LspRenamePlan, LspError> {
        self.prepare_and_rename_checked(
            file,
            (pos0, None),
            new_name,
            allowed_roots,
            boundary_root,
            timeout,
        )
        .await
    }

    /// Bind a previously resolved cursor to the exact decoded text it came from.
    pub async fn prepare_and_rename_checked(
        &self,
        file: &Path,
        cursor: ((u32, u32), Option<&str>),
        new_name: &str,
        allowed_roots: &[PathBuf],
        boundary_root: &Path,
        timeout: Option<Duration>,
    ) -> Result<LspRenamePlan, LspError> {
        let lang = LspLanguage::from_path(file)
            .ok_or_else(|| LspError::UnsupportedLanguage(file.display().to_string()))?;
        let project_root = find_project_root(file, lang, boundary_root);
        let (client, _lease) = self
            .get_or_start_client(&project_root, boundary_root, lang, None)
            .await?;
        client
            .prepare_and_rename(
                file,
                cursor,
                new_name,
                allowed_roots,
                query_timeout(timeout),
            )
            .await
    }

    pub async fn code_actions(
        &self,
        file: &Path,
        cursor: ((u32, u32), &str),
        allowed_roots: &[PathBuf],
        boundary_root: &Path,
        timeout: Option<Duration>,
    ) -> Result<Vec<crate::LspCodeAction>, LspError> {
        let lang = LspLanguage::from_path(file)
            .ok_or_else(|| LspError::UnsupportedLanguage(file.display().to_string()))?;
        let project_root = find_project_root(file, lang, boundary_root);
        let started = tokio::time::Instant::now();
        let (client, _lease) = self
            .get_or_start_client(&project_root, boundary_root, lang, timeout)
            .await?;
        let remaining = timeout.map(|limit| limit.saturating_sub(started.elapsed()));
        client
            .code_actions(file, cursor, allowed_roots, query_timeout(remaining))
            .await
    }

    pub async fn warmup(
        &self,
        workspace_root: &Path,
        lang: LspLanguage,
    ) -> Result<LspServerStatusSnapshot, LspError> {
        self.warmup_at(workspace_root, workspace_root, lang).await
    }

    pub async fn warmup_at(
        &self,
        target: &Path,
        boundary_root: &Path,
        lang: LspLanguage,
    ) -> Result<LspServerStatusSnapshot, LspError> {
        let project_root = find_project_root(target, lang, boundary_root);
        let budget = StartTimeout::for_language(lang);
        let deadline = tokio::time::Instant::now() + budget.maximum;
        let (client, _lease) = self
            .get_or_start_client(&project_root, boundary_root, lang, None)
            .await?;
        if !client.wait_for_initial_ready(deadline).await? {
            return Err(crate::client_ready::indexing_timeout(
                "warmup",
                budget.maximum,
            ));
        }
        Ok(self.snapshot_for_slot(&project_root, lang))
    }

    pub async fn restart(
        &self,
        workspace_root: &Path,
        lang: LspLanguage,
    ) -> Result<LspServerStatusSnapshot, LspError> {
        self.restart_at(workspace_root, workspace_root, lang).await
    }

    pub async fn restart_at(
        &self,
        target: &Path,
        boundary_root: &Path,
        lang: LspLanguage,
    ) -> Result<LspServerStatusSnapshot, LspError> {
        let project_root = find_project_root(target, lang, boundary_root);
        self.stop_matching(&project_root, lang, false).await;
        self.warmup_at(&project_root, boundary_root, lang).await
    }

    /// Stop only the project selected by this path, even when its root is the workspace.
    pub async fn stop_at(&self, target: &Path, boundary_root: &Path, lang: LspLanguage) -> bool {
        let project_root = find_project_root(target, lang, boundary_root);
        self.stop_matching(&project_root, lang, false).await
    }

    /// A workspace-wide language stop includes separately managed subprojects.
    pub async fn stop(&self, workspace_root: &Path, lang: LspLanguage) -> bool {
        self.stop_matching(workspace_root, lang, true).await
    }

    async fn stop_matching(
        &self,
        root: &Path,
        lang: LspLanguage,
        include_subprojects: bool,
    ) -> bool {
        let canon_root = canonicalize_best_effort(root);
        let mut cancelled_starting = false;
        let matching_slots: Vec<Arc<ManagedSlot>> = {
            let map = self.slots.lock();
            map.iter()
                .filter_map(|((slot_root, slot_lang), slot)| {
                    if *slot_lang == lang
                        && (slot_root == &canon_root
                            || include_subprojects
                                && rel_posix_under(&canon_root, slot_root).is_some())
                    {
                        slot.stop_epoch.fetch_add(1, Ordering::AcqRel);
                        if let Some(cancel) = slot.active_start_cancel.lock().clone() {
                            cancel.cancel();
                            cancelled_starting = true;
                        }
                        Some(Arc::clone(slot))
                    } else {
                        None
                    }
                })
                .collect()
        };
        let mut stopped = cancelled_starting;
        for slot in matching_slots {
            let _guard = slot.init_lock.lock().await;
            *slot.failures.lock() = startup::StartFailures::default();
            *slot.last_error.lock() = None;
            *slot.state.lock() = LspServerState::Stopped;
            let client = slot.client.lock().take();
            if let Some(client) = client {
                stopped = true;
                client.shutdown().await;
            }
            LspTransport::terminate_and_wait(&slot.transports.pending()).await;
        }
        stopped
    }

    pub async fn notify_paths_changed(&self, paths: &[PathBuf]) {
        let _ = self.flush_paths_changed(paths, &[]).await;
    }

    pub async fn notify_paths_changed_with_creations(
        &self,
        paths: &[PathBuf],
        created: &[PathBuf],
    ) {
        let _ = self.flush_paths_changed(paths, created).await;
    }

    /// Only acknowledge external writes after all affected live clients have flushed.
    pub async fn flush_paths_changed(
        &self,
        paths: &[PathBuf],
        created: &[PathBuf],
    ) -> Result<(), LspError> {
        if paths.is_empty() || self.is_disabled() {
            return Ok(());
        }
        let created = created
            .iter()
            .map(|path| crate::client::open_doc_key(&canonicalize_best_effort(path)))
            .collect();
        let active_clients: Vec<_> = {
            let map = self.slots.lock();
            map.iter()
                .filter_map(|((root, _), slot)| {
                    slot.client
                        .lock()
                        .as_ref()
                        .filter(|c| !c.is_dead())
                        .map(|c| (root.clone(), Arc::clone(c), Arc::clone(slot)))
                })
                .collect()
        };
        let mut notifications: Vec<BoxedGroupFuture<'_, Result<(), LspError>>> = Vec::new();
        for (root, client, slot) in active_clients {
            let matching: Vec<PathBuf> = paths
                .iter()
                .filter(|p| {
                    let canon = canonicalize_best_effort(p);
                    canon == root
                        || rel_posix_under(&root, &canon).is_some()
                        || rel_posix_under(&canon, &root).is_some()
                })
                .cloned()
                .collect();
            if !matching.is_empty() {
                let lease = {
                    let current = slot.client.lock();
                    if !current
                        .as_ref()
                        .is_some_and(|active| Arc::ptr_eq(active, &client))
                    {
                        continue;
                    }
                    SlotUseGuard::acquire(self, Arc::clone(&slot))
                };
                let created = &created;
                notifications.push(Box::pin(async move {
                    let _lease = lease;
                    let result = client.notify_files_changed(&matching, created).await;
                    if result.is_err() {
                        // A partially synchronized client must never serve a stale reply.
                        client.force_kill_now();
                    }
                    result
                }));
            }
        }
        join_all_boxed(notifications).await.into_iter().collect()
    }

    pub async fn shutdown_all(&self) {
        self.shutdown_all_with_timeout(Duration::from_millis(2_500))
            .await;
    }

    async fn shutdown_all_with_timeout(&self, graceful_timeout: Duration) {
        self.shutdown_epoch.fetch_add(1, Ordering::AcqRel);
        let (clients, starting_slots) = {
            let map = self.slots.lock();
            let mut clients: Vec<(Arc<ManagedSlot>, Arc<LspClient>)> = Vec::new();
            let mut starting: Vec<Arc<ManagedSlot>> = Vec::new();
            for slot in map.values() {
                slot.stop_epoch.fetch_add(1, Ordering::AcqRel);
                if let Some(cancel) = slot.active_start_cancel.lock().clone() {
                    cancel.cancel();
                    starting.push(Arc::clone(slot));
                }
                if let Some(c) = slot.client.lock().take() {
                    clients.push((Arc::clone(slot), c));
                }
            }
            (clients, starting)
        };
        let mut set = tokio::task::JoinSet::new();
        for (slot, client) in clients {
            set.spawn(async move {
                *slot.state.lock() = LspServerState::Stopped;
                client.shutdown().await;
            });
        }
        let timed_out = tokio::time::timeout(graceful_timeout, async {
            while set.join_next().await.is_some() {}
        })
        .await
        .is_err();
        if timed_out {
            set.abort_all();
            let _ = tokio::time::timeout(Duration::from_millis(200), async {
                while set.join_next().await.is_some() {}
            })
            .await;
        }
        if !starting_slots.is_empty() {
            let _ = tokio::time::timeout(Duration::from_millis(1_500), async {
                for slot in starting_slots {
                    let _guard = slot.init_lock.lock().await;
                    *slot.state.lock() = LspServerState::Stopped;
                }
            })
            .await;
        }
        let pending = {
            let map = self.slots.lock();
            let mut pending = Vec::new();
            for slot in map.values() {
                if let Some(client) = slot.client.lock().take() {
                    *slot.state.lock() = LspServerState::Stopped;
                    client.force_kill_now();
                }
                pending.extend(slot.transports.pending());
            }
            pending
        };
        LspTransport::terminate_and_wait(&pending).await;
    }

    fn snapshot_for_slot(&self, project_root: &Path, lang: LspLanguage) -> LspServerStatusSnapshot {
        let canon = canonicalize_best_effort(project_root);
        let slot = self.slots.lock().get(&(canon.clone(), lang)).cloned();
        if let Some(slot) = slot {
            let client = slot.client.lock().clone();
            return build_slot_snapshot(&canon, lang, &slot, client);
        }
        LspServerStatusSnapshot {
            language: lang,
            server_name: lang.as_str().to_string(),
            project_root: to_posix_path(&canon.to_string_lossy()),
            installed: resolve_language_server(lang, &canon).is_ok(),
            state: LspServerState::Stopped,
            last_error: None,
            open_documents: 0,
            active_progress_tokens: 0,
            pid: None,
        }
    }
}

fn build_slot_snapshot(
    project_root: &Path,
    lang: LspLanguage,
    slot: &ManagedSlot,
    client_opt: Option<Arc<LspClient>>,
) -> LspServerStatusSnapshot {
    let installed = client_opt.is_some() || resolve_language_server(lang, project_root).is_ok();
    let (state, open_documents, active_progress_tokens, pid) = match client_opt {
        Some(client) if client.status_is_current() => {
            let progress = client.active_progress_count();
            let state = if progress > 0 {
                LspServerState::Indexing
            } else {
                LspServerState::Ready
            };
            (state, client.open_doc_count(), progress, client.pid())
        }
        Some(client) if !client.is_dead() => (LspServerState::Starting, 0, 0, client.pid()),
        Some(_) => (LspServerState::Failed, 0, 0, None),
        None => {
            let state = if slot.init_lock.try_lock().is_err() {
                LspServerState::Starting
            } else {
                *slot.state.lock()
            };
            (state, 0, 0, None)
        }
    };
    LspServerStatusSnapshot {
        language: lang,
        server_name: slot.server_name.lock().clone(),
        project_root: to_posix_path(&project_root.to_string_lossy()),
        installed,
        state,
        last_error: slot.last_error.lock().clone(),
        open_documents,
        active_progress_tokens,
        pid,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn shutdown_all_timeout_force_kills_unreaped_client_and_marks_reaped() {
        let dir = std::env::temp_dir().join(format!("agyrs-lsp-mgr-reap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join("tsconfig.json"), "{}").expect("tsconfig");
        let main_ts = dir.join("main.ts");
        std::fs::write(&main_ts, "const x = 1;\n").expect("write main.ts");

        let script = dir.join("ignore_shutdown.mjs");
        std::fs::write(
            &script,
            r#"
let buffer = Buffer.alloc(0);
function send(msg) {
  const payload = Buffer.from(JSON.stringify(msg), "utf8");
  const header = Buffer.from(`Content-Length: ${payload.length}\r\n\r\n`, "utf8");
  process.stdout.write(Buffer.concat([header, payload]));
}
setInterval(() => {}, 60000);
process.stdin.on("data", (chunk) => {
  buffer = Buffer.concat([buffer, chunk]);
  for (;;) {
    const sep = buffer.indexOf("\r\n\r\n");
    if (sep === -1) break;
    const m = /Content-Length:\s*(\d+)/i.exec(buffer.slice(0, sep).toString("utf8"));
    if (!m) break;
    const len = Number(m[1]);
    if (buffer.length < sep + 4 + len) break;
    const body = buffer.slice(sep + 4, sep + 4 + len).toString("utf8");
    buffer = buffer.slice(sep + 4 + len);
    const msg = JSON.parse(body);
    if (msg.method === "initialize") {
      send({
        jsonrpc: "2.0",
        id: msg.id,
        result: { capabilities: { positionEncoding: "utf-16", textDocumentSync: 1 } }
      });
    } else if (msg.method === "textDocument/didOpen") {
      send({
        jsonrpc: "2.0",
        method: "textDocument/publishDiagnostics",
        params: { uri: msg.params.textDocument.uri, version: msg.params.textDocument.version, diagnostics: [] }
      });
    }
    // Deliberately ignore shutdown and exit.
  }
});
"#,
        )
        .expect("write ignore_shutdown.mjs");

        let mut ov = HashMap::new();
        ov.insert(LspLanguage::TypeScript, script);
        let mgr = LspManager::with_overrides(1, Duration::from_secs(60), false, ov);
        let (_, diags) = mgr
            .diagnostics_for_file(&main_ts, &dir, Some(Duration::from_secs(5)))
            .await
            .expect("warm diagnostics");
        assert!(diags.is_empty());

        let client = {
            let map = mgr.slots.lock();
            map.values()
                .find_map(|slot| slot.client.lock().as_ref().map(Arc::clone))
                .expect("active client")
        };
        let pid = client.pid().expect("child pid");
        let created = agyrs_win32::win32::process_creation_time_100ns(pid).expect("active server");
        assert!(!client.is_reaped());

        let (_, first_lease) = mgr
            .get_or_start_client(
                &dir,
                &dir,
                LspLanguage::TypeScript,
                Some(Duration::from_secs(5)),
            )
            .await
            .unwrap();
        let other = dir.join("other");
        std::fs::create_dir_all(&other).unwrap();
        let (second, second_lease) = mgr
            .get_or_start_client(
                &other,
                &dir,
                LspLanguage::TypeScript,
                Some(Duration::from_secs(5)),
            )
            .await
            .unwrap();
        assert!(!client.is_dead() && !second.is_dead());
        drop(second_lease);
        assert!(!client.is_dead());
        assert_eq!(
            mgr.slots
                .lock()
                .values()
                .filter(|slot| slot.client.lock().is_some())
                .count(),
            1
        );
        drop(first_lease);

        mgr.shutdown_all_with_timeout(Duration::from_millis(150))
            .await;
        assert!(second.is_reaped());
        assert!(
            client.is_reaped(),
            "client must be marked reaped after timeout force-kill"
        );
        assert!(client.is_dead());

        assert!(
            !agyrs_win32::win32::is_same_process_alive(pid, created),
            "child pid {pid} survived shutdown_all force-kill"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
