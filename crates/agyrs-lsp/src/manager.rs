use crate::client::LspClient;
use crate::client_ready::StartCancelToken;
use crate::detect::{
    detect_available_servers, find_project_root, resolve_explicit_path, resolve_language_server,
};
use crate::types::{
    LspDetectedServer, LspDiagnostic, LspError, LspLanguage, LspLocation, LspRenamePlan,
    LspServerState, LspServerStatusSnapshot, LspStatusSnapshot,
};
use agyrs_core::env_flags::env_var_is_truthy;
use agyrs_core::paths::{canonicalize_best_effort, rel_posix_under, to_posix_path};
use parking_lot::Mutex;
use std::collections::{HashMap, hash_map::Entry};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex as AsyncMutex, Semaphore};

const DEFAULT_MAX_SERVERS: usize = 4;
const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 600;
const DEFAULT_START_TIMEOUT: Duration = Duration::from_secs(20);
const DEFAULT_QUERY_TIMEOUT: Duration = Duration::from_secs(15);

pub fn is_lsp_disabled() -> bool {
    env_var_is_truthy("AGYRS_LSP_DISABLE")
}

struct ManagedSlot {
    init_lock: AsyncMutex<()>,
    active_start_cancel: Mutex<Option<StartCancelToken>>,
    client: Mutex<Option<Arc<LspClient>>>,
    state: Mutex<LspServerState>,
    last_error: Mutex<Option<String>>,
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

type FileDiagResult = Result<(String, Vec<LspDiagnostic>), LspError>;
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

#[derive(Clone, Copy)]
struct BatchDiagBudget {
    per_file_cap: Duration,
    overall_deadline: tokio::time::Instant,
    total_budget: Duration,
}

fn batch_budget_exhausted_err(total_budget: Duration) -> LspError {
    LspError::Timeout {
        method: "diagnostics (shared batch budget exhausted)".to_string(),
        timeout_ms: crate::client_ready::timeout_ms(total_budget),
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
            client: Mutex::new(None),
            state: Mutex::new(LspServerState::Stopped),
            last_error: Mutex::new(None),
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
    slots: Mutex<HashMap<(PathBuf, LspLanguage), Arc<ManagedSlot>>>,
    retiring: Mutex<Vec<std::sync::Weak<LspClient>>>,
    tick: AtomicU64,
    shutdown_epoch: AtomicU64,
    max_servers: usize,
    idle_timeout: Duration,
    force_disabled: bool,
    bin_overrides: HashMap<LspLanguage, PathBuf>,
}

impl LspManager {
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
        Self {
            slots: Mutex::new(HashMap::new()),
            retiring: Mutex::default(),
            tick: AtomicU64::new(1),
            shutdown_epoch: AtomicU64::new(0),
            max_servers: max_servers.max(1),
            idle_timeout,
            force_disabled: false,
            bin_overrides: HashMap::new(),
        }
    }

    pub fn with_overrides(
        max_servers: usize,
        idle_timeout: Duration,
        force_disabled: bool,
        bin_overrides: HashMap<LspLanguage, PathBuf>,
    ) -> Self {
        Self {
            slots: Mutex::new(HashMap::new()),
            retiring: Mutex::default(),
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
        lang: LspLanguage,
        start_timeout: Duration,
    ) -> Result<(Arc<LspClient>, SlotUseGuard<'_>), LspError> {
        if self.is_disabled() {
            return Err(LspError::Disabled);
        }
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
            && !existing_client.is_dead()
        {
            slot.touch(self.next_tick());
            return Ok((existing_client, lease));
        }

        let start_global_epoch = self.shutdown_epoch.load(Ordering::Acquire);
        let _init_guard = slot.init_lock.lock().await;
        if self.shutdown_epoch.load(Ordering::Acquire) != start_global_epoch {
            return Err(LspError::Disabled);
        }
        let start_slot_epoch = slot.stop_epoch.load(Ordering::Acquire);
        let locked_client = slot.client.lock().as_ref().cloned();
        if let Some(existing_client) = locked_client
            && !existing_client.is_dead()
        {
            slot.touch(self.next_tick());
            return Ok((existing_client, lease));
        }

        let cancel = StartCancelToken::new();
        *slot.active_start_cancel.lock() = Some(cancel.clone());
        let _start_guard = ActiveStartGuard { slot: &slot };
        if self.shutdown_epoch.load(Ordering::Acquire) != start_global_epoch
            || slot.stop_epoch.load(Ordering::Acquire) != start_slot_epoch
        {
            cancel.cancel();
            *slot.state.lock() = LspServerState::Stopped;
            return Err(LspError::Disabled);
        }

        let detected = self.resolve_server_for_slot(lang, &canon_root)?;
        *slot.server_name.lock() = detected.server_name.clone();
        *slot.last_error.lock() = None;

        match LspClient::start(detected, start_timeout, cancel).await {
            Ok(client) => {
                if self.shutdown_epoch.load(Ordering::Acquire) != start_global_epoch
                    || slot.stop_epoch.load(Ordering::Acquire) != start_slot_epoch
                {
                    client.force_kill_now();
                    *slot.state.lock() = LspServerState::Stopped;
                    return Err(LspError::Disabled);
                }
                *slot.client.lock() = Some(Arc::clone(&client));
                *slot.state.lock() = LspServerState::Ready;
                slot.touch(self.next_tick());
                for victim in self.take_lru_victims() {
                    victim.shutdown().await;
                }
                Ok((client, lease))
            }
            Err(err) => {
                *slot.client.lock() = None;
                if self.shutdown_epoch.load(Ordering::Acquire) != start_global_epoch
                    || slot.stop_epoch.load(Ordering::Acquire) != start_slot_epoch
                {
                    *slot.state.lock() = LspServerState::Stopped;
                    *slot.last_error.lock() = None;
                    return Err(LspError::Disabled);
                }
                *slot.state.lock() = LspServerState::Failed;
                *slot.last_error.lock() = Some(err.to_string());
                Err(err)
            }
        }
    }

    async fn evict_idle_clients(&self) {
        let now = Instant::now();
        let victims: Vec<Arc<LspClient>> = {
            let map = self.slots.lock();
            let mut out = Vec::new();
            for slot in map.values() {
                let expired = slot.in_use.load(Ordering::Acquire) == 0
                    && now.saturating_duration_since(*slot.last_used_at.lock())
                        >= self.idle_timeout;
                if expired && let Some(client) = slot.client.lock().take() {
                    *slot.state.lock() = LspServerState::Stopped;
                    out.push(client);
                }
            }
            out
        };
        for client in victims {
            client.shutdown().await;
        }
    }

    fn take_lru_victims(&self) -> Vec<Arc<LspClient>> {
        let map = self.slots.lock();
        if map.len() <= self.max_servers {
            return Vec::new();
        }
        let mut active = 0usize;
        let mut idle = Vec::new();
        for slot in map.values() {
            if slot
                .client
                .lock()
                .as_ref()
                .is_some_and(|client| !client.is_dead())
            {
                active += 1;
                if slot.in_use.load(Ordering::Acquire) == 0 {
                    idle.push(slot);
                }
            }
        }
        idle.sort_by_key(|slot| slot.last_used_tick.load(Ordering::Relaxed));
        let victims: Vec<_> = idle
            .into_iter()
            .take(active.saturating_sub(self.max_servers))
            .filter_map(|slot| {
                let client = slot.client.lock().take()?;
                *slot.state.lock() = LspServerState::Stopped;
                Some(client)
            })
            .collect();
        if !victims.is_empty() {
            let mut retiring = self.retiring.lock();
            retiring.retain(|client| client.strong_count() > 0);
            retiring.extend(victims.iter().map(Arc::downgrade));
        }
        victims
    }

    /// Queries diagnostics for a single file, returning `(server_name, diagnostics)`.
    pub async fn diagnostics_for_file(
        &self,
        file: &Path,
        boundary_root: &Path,
        timeout: Option<Duration>,
    ) -> Result<(String, Vec<LspDiagnostic>), LspError> {
        let lang = LspLanguage::from_path(file)
            .ok_or_else(|| LspError::UnsupportedLanguage(file.display().to_string()))?;
        let project_root = find_project_root(file, lang, boundary_root);
        let (client, _lease) = self
            .get_or_start_client(&project_root, lang, DEFAULT_START_TIMEOUT)
            .await?;
        let server_name = client.detected().server_name.clone();
        let diags = client
            .diagnostics(file, timeout.unwrap_or(DEFAULT_QUERY_TIMEOUT))
            .await?;
        Ok((server_name, diags))
    }

    /// Queries diagnostics for multiple files, batching per `(project_root, language)` client
    /// to avoid O(N^2) open-document resyncs and executing distinct groups concurrently while
    /// strictly preserving input path order.
    pub async fn diagnostics_for_files(
        &self,
        targets: &[(&Path, &Path)],
        per_file_cap: Duration,
        total_budget: Duration,
    ) -> Vec<Result<(String, Vec<LspDiagnostic>), LspError>> {
        if targets.is_empty() {
            return Vec::new();
        }
        let budget = BatchDiagBudget {
            per_file_cap,
            overall_deadline: tokio::time::Instant::now() + total_budget,
            total_budget,
        };
        let mut results: Vec<Option<FileDiagResult>> = (0..targets.len()).map(|_| None).collect();

        let mut group_order: Vec<(PathBuf, LspLanguage)> = Vec::new();
        let mut groups: HashMap<(PathBuf, LspLanguage), Vec<(usize, PathBuf)>> = HashMap::new();
        for (idx, &(file, boundary_root)) in targets.iter().enumerate() {
            let Some(lang) = LspLanguage::from_path(file) else {
                results[idx] = Some(Err(LspError::UnsupportedLanguage(
                    file.display().to_string(),
                )));
                continue;
            };
            let project_root =
                canonicalize_best_effort(&find_project_root(file, lang, boundary_root));
            let key = (project_root, lang);
            match groups.entry(key) {
                Entry::Occupied(mut occ) => {
                    occ.get_mut().push((idx, file.to_path_buf()));
                }
                Entry::Vacant(vac) => {
                    group_order.push(vac.key().clone());
                    vac.insert(vec![(idx, file.to_path_buf())]);
                }
            }
        }

        let concurrency = Semaphore::new(self.max_servers.max(1));
        let mut group_futs: Vec<BoxedGroupFuture<'_, Vec<(usize, FileDiagResult)>>> =
            Vec::with_capacity(group_order.len());
        for key in group_order {
            let Some(group_items) = groups.remove(&key) else {
                continue;
            };
            let (project_root, lang) = key;
            group_futs.push(Box::pin(self.run_diagnostics_group(
                project_root,
                lang,
                group_items,
                budget,
                &concurrency,
            )));
        }

        for group_outputs in join_all_boxed(group_futs).await {
            for (idx, res) in group_outputs {
                results[idx] = Some(res);
            }
        }

        results
            .into_iter()
            .map(|slot| {
                slot.unwrap_or_else(|| {
                    Err(LspError::Protocol {
                        method: "diagnostics".to_string(),
                        message: "Missing batch diagnostics slot".to_string(),
                    })
                })
            })
            .collect()
    }

    async fn run_diagnostics_group(
        &self,
        project_root: PathBuf,
        lang: LspLanguage,
        group_items: Vec<(usize, PathBuf)>,
        budget: BatchDiagBudget,
        concurrency: &Semaphore,
    ) -> Vec<(usize, FileDiagResult)> {
        let remaining = budget
            .overall_deadline
            .saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            let err = batch_budget_exhausted_err(budget.total_budget);
            return group_items
                .into_iter()
                .map(|(idx, _)| (idx, Err(err.clone_for_batch())))
                .collect();
        }
        let _permit =
            match tokio::time::timeout_at(budget.overall_deadline, concurrency.acquire()).await {
                Ok(Ok(permit)) => permit,
                Ok(Err(_)) | Err(_) => {
                    let err = batch_budget_exhausted_err(budget.total_budget);
                    return group_items
                        .into_iter()
                        .map(|(idx, _)| (idx, Err(err.clone_for_batch())))
                        .collect();
                }
            };
        let remaining = budget
            .overall_deadline
            .saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            let err = batch_budget_exhausted_err(budget.total_budget);
            return group_items
                .into_iter()
                .map(|(idx, _)| (idx, Err(err.clone_for_batch())))
                .collect();
        }
        let (client, _lease) = match self
            .get_or_start_client(&project_root, lang, DEFAULT_START_TIMEOUT.min(remaining))
            .await
        {
            Ok(pair) => pair,
            Err(err) => {
                return group_items
                    .into_iter()
                    .map(|(idx, _)| (idx, Err(err.clone_for_batch())))
                    .collect();
            }
        };
        let server_name = client.detected().server_name.clone();
        let batch_paths: Vec<PathBuf> = group_items.iter().map(|(_, p)| p.clone()).collect();
        let batch_res = client
            .diagnostics_batch(
                &batch_paths,
                budget.per_file_cap,
                budget.overall_deadline,
                budget.total_budget,
            )
            .await;
        group_items
            .into_iter()
            .zip(batch_res)
            .map(|((idx, _), res)| (idx, res.map(|diags| (server_name.clone(), diags))))
            .collect()
    }

    pub async fn inspect_at(
        &self,
        file: &Path,
        cursor: ((u32, u32), &str),
        boundary_root: &Path,
        timeout: Option<Duration>,
    ) -> Result<crate::LspInspection, LspError> {
        let lang = LspLanguage::from_path(file)
            .ok_or_else(|| LspError::UnsupportedLanguage(file.display().to_string()))?;
        let project_root = find_project_root(file, lang, boundary_root);
        let (client, _lease) = self
            .get_or_start_client(&project_root, lang, DEFAULT_START_TIMEOUT)
            .await?;
        client
            .inspect(file, cursor, timeout.unwrap_or(DEFAULT_QUERY_TIMEOUT))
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
        let lang = LspLanguage::from_path(file)
            .ok_or_else(|| LspError::UnsupportedLanguage(file.display().to_string()))?;
        let project_root = find_project_root(file, lang, boundary_root);
        let (client, _lease) = self
            .get_or_start_client(&project_root, lang, DEFAULT_START_TIMEOUT)
            .await?;
        let server_name = client.detected().server_name.clone();
        let locs = client
            .references(
                file,
                pos0.0,
                pos0.1,
                include_declaration,
                timeout.unwrap_or(DEFAULT_QUERY_TIMEOUT),
            )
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
            .get_or_start_client(&project_root, lang, DEFAULT_START_TIMEOUT)
            .await?;
        client
            .prepare_and_rename(
                file,
                cursor,
                new_name,
                allowed_roots,
                timeout.unwrap_or(DEFAULT_QUERY_TIMEOUT),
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
        let (client, _lease) = self
            .get_or_start_client(&project_root, lang, DEFAULT_START_TIMEOUT)
            .await?;
        client
            .code_actions(
                file,
                cursor,
                allowed_roots,
                timeout.unwrap_or(DEFAULT_QUERY_TIMEOUT),
            )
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
        let (client, _lease) = self
            .get_or_start_client(&project_root, lang, DEFAULT_START_TIMEOUT)
            .await?;
        let deadline = tokio::time::Instant::now() + DEFAULT_START_TIMEOUT;
        let _ = client.wait_for_initial_ready(deadline).await?;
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
        self.stop(&project_root, lang).await;
        self.warmup_at(&project_root, boundary_root, lang).await
    }

    pub async fn stop_at(&self, target: &Path, boundary_root: &Path, lang: LspLanguage) -> bool {
        let project_root = find_project_root(target, lang, boundary_root);
        self.stop(&project_root, lang).await
    }

    pub async fn stop(&self, workspace_root: &Path, lang: LspLanguage) -> bool {
        let canon_root = canonicalize_best_effort(workspace_root);
        let mut cancelled_starting = false;
        let matching_slots: Vec<Arc<ManagedSlot>> = {
            let map = self.slots.lock();
            map.iter()
                .filter_map(|((slot_root, slot_lang), slot)| {
                    if *slot_lang == lang
                        && (slot_root == &canon_root
                            || rel_posix_under(&canon_root, slot_root).is_some())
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
            let client = slot.client.lock().take();
            if let Some(client) = client {
                stopped = true;
                *slot.state.lock() = LspServerState::Stopped;
                client.shutdown().await;
            }
        }
        stopped
    }

    pub async fn notify_paths_changed(&self, paths: &[PathBuf]) {
        if paths.is_empty() || self.is_disabled() {
            return;
        }
        let active_clients: Vec<(PathBuf, Arc<LspClient>)> = {
            let map = self.slots.lock();
            map.iter()
                .filter_map(|((root, _), slot)| {
                    slot.client
                        .lock()
                        .as_ref()
                        .filter(|c| !c.is_dead())
                        .map(|c| (root.clone(), Arc::clone(c)))
                })
                .collect()
        };
        for (root, client) in active_clients {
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
                client.notify_files_changed(&matching).await;
            }
        }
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
        let mut tracked: Vec<Arc<LspClient>> = clients.iter().map(|(_, c)| Arc::clone(c)).collect();
        tracked.extend(
            self.retiring
                .lock()
                .drain(..)
                .filter_map(|client| client.upgrade()),
        );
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
        for client in tracked {
            if !client.is_reaped() {
                client.force_kill_now();
            }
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
        let stragglers: Vec<Arc<LspClient>> = {
            let map = self.slots.lock();
            map.values()
                .filter_map(|slot| {
                    let c = slot.client.lock().take()?;
                    *slot.state.lock() = LspServerState::Stopped;
                    Some(c)
                })
                .collect()
        };
        for client in stragglers {
            if !client.is_reaped() {
                client.force_kill_now();
            }
        }
    }

    pub fn status_snapshot(&self, workspace_roots: &[PathBuf]) -> LspStatusSnapshot {
        let disabled = self.is_disabled();
        let mut servers: Vec<LspServerStatusSnapshot> = Vec::new();
        let mut seen_keys: Vec<(PathBuf, LspLanguage)> = Vec::new();

        {
            let map = self.slots.lock();
            for ((root, lang), slot) in map.iter() {
                seen_keys.push((root.clone(), *lang));
                servers.push(build_slot_snapshot(root, *lang, slot));
            }
        }

        for ws_root in workspace_roots {
            let canon_ws = canonicalize_best_effort(ws_root);
            for (lang, detected_opt) in detect_available_servers(&canon_ws) {
                let proj_root = detected_opt
                    .as_ref()
                    .map_or_else(|| canon_ws.clone(), |d| d.project_root.clone());
                let already_listed = seen_keys.iter().any(|(r, l)| {
                    *l == lang && (r == &proj_root || rel_posix_under(&canon_ws, r).is_some())
                });
                if already_listed {
                    continue;
                }
                let server_name = detected_opt
                    .as_ref()
                    .map_or_else(|| lang.as_str().to_string(), |d| d.server_name.clone());
                servers.push(LspServerStatusSnapshot {
                    language: lang,
                    server_name,
                    project_root: to_posix_path(&proj_root.to_string_lossy()),
                    installed: detected_opt.is_some(),
                    state: LspServerState::Stopped,
                    last_error: None,
                    open_documents: 0,
                    active_progress_tokens: 0,
                    pid: None,
                });
            }
        }

        servers.sort_by(|a, b| {
            a.project_root
                .cmp(&b.project_root)
                .then(a.language.cmp(&b.language))
        });
        LspStatusSnapshot {
            disabled,
            max_servers: self.max_servers,
            idle_timeout_secs: self.idle_timeout.as_secs(),
            servers,
        }
    }

    fn snapshot_for_slot(&self, project_root: &Path, lang: LspLanguage) -> LspServerStatusSnapshot {
        let canon = canonicalize_best_effort(project_root);
        let map = self.slots.lock();
        if let Some(slot) = map.get(&(canon.clone(), lang)) {
            return build_slot_snapshot(&canon, lang, slot);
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
) -> LspServerStatusSnapshot {
    let client_opt = slot.client.lock().clone();
    let installed = resolve_language_server(lang, project_root).is_ok() || client_opt.is_some();
    let (state, open_documents, active_progress_tokens, pid) = match client_opt {
        Some(client) if !client.is_dead() => {
            let progress = client.active_progress_count();
            let state = if progress > 0 {
                LspServerState::Indexing
            } else {
                LspServerState::Ready
            };
            (state, client.open_doc_count(), progress, client.pid())
        }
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
        assert!(!client.is_reaped());

        let (_, first_lease) = mgr
            .get_or_start_client(&dir, LspLanguage::TypeScript, Duration::from_secs(5))
            .await
            .unwrap();
        let other = dir.join("other");
        std::fs::create_dir_all(&other).unwrap();
        let (second, second_lease) = mgr
            .get_or_start_client(&other, LspLanguage::TypeScript, Duration::from_secs(5))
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

        #[cfg(windows)]
        {
            let mut exited = false;
            for _ in 0..30 {
                let out = std::process::Command::new("tasklist")
                    .args(["/FI", &format!("PID eq {pid}"), "/NH"])
                    .output()
                    .expect("tasklist");
                if !String::from_utf8_lossy(&out.stdout).contains(&pid.to_string()) {
                    exited = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert!(exited, "child pid {pid} survived shutdown_all force-kill");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
