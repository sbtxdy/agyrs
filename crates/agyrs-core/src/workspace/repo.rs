//! Per-repository live file catalog, in-memory content store, trigram index, and OS file watcher.

use super::ast_cache::{FileAstCache, FileFingerprint};
use super::trigram::TrigramIndex;
use super::{RepoRegistry, SearchContentScope};
use crate::paths::{
    DEFAULT_IGNORE_DIRS, canonicalize_best_effort, find_git_root, normalize_lexical,
    rel_posix_under, strip_windows_verbatim,
};
use notify::event::{CreateKind, ModifyKind, RemoveKind};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use parking_lot::{Mutex, RwLock};
use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

/// Maximum single file size loaded into the in-memory content/trigram store (8 MiB, matching `agyrs-search`).
pub const MAX_INDEXED_FILE_BYTES: u64 = 8 * 1024 * 1024;
/// Maximum number of files tracked in a single workspace snapshot.
pub const MAX_INDEXED_FILES: usize = 100_000;
/// If dirty paths exceed this threshold between syncs, promote to a full catalog rescan (`full_rescan`).
const DIRTY_PATH_PROMOTE_THRESHOLD: usize = 256;

/// How a tracked file decoded under `RequestedEncoding::Auto`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexedDecodeKind {
    /// Not yet loaded into RAM (catalog-only mode).
    Unloaded,
    /// Valid UTF-8 (with any UTF-8 BOM stripped).
    Utf8,
    /// Valid UTF-16 with BOM (decoded cleanly under both `Auto` and `Utf8`, matching `agyrs-search/decode.rs`).
    Utf16Bom,
    /// Valid BOM-less UTF-16 (decoded under `Auto`, skipped as binary under explicit `Utf8`, matching `agyrs-search/decode.rs`).
    Utf16Bomless,
    /// Valid GB18030 or lossy-decoded non-UTF-8 text (errors under strict `Utf8`).
    NonUtf8Auto,
    /// Genuine binary file (NUL bytes without UTF-16 BOM).
    Binary,
    /// File exceeds `MAX_INDEXED_FILE_BYTES`.
    TooLarge,
    /// Could not be opened or read.
    Unreadable,
}

/// Single file entry stored in `RepoState`.
#[derive(Debug, Clone)]
pub struct IndexedFile {
    pub id: u32,
    pub rel_posix: String,
    pub abs_path: PathBuf,
    pub fingerprint: FileFingerprint,
    pub decode_kind: IndexedDecodeKind,
    pub text: Option<Arc<str>>,
}

/// Single directory entry stored in `RepoState` (used by `glob` `kind: "directory"|"all"`).
#[derive(Debug, Clone)]
pub struct IndexedDir {
    pub rel_posix: String,
    pub abs_path: PathBuf,
    pub mtime_ns: i128,
}

/// Mutable state of a tracked repository protected by `RepoHandle::state`.
pub struct RepoState {
    pub root: PathBuf,
    pub in_git_repo: bool,
    pub initialized: bool,
    pub watcher_active: bool,
    pub has_symlinks: bool,
    pub catalog_truncated: bool,
    pub unreachable_dirs: usize,
    pub unreachable_dir_samples: Vec<String>,
    pub skipped_errors: usize,
    pub skipped_samples: Vec<String>,
    pub catalog_generation: u64,
    pub content_generation: u64,
    pub manifest_generation: u64,
    pub git_meta_generation: u64,
    /// Bumped on ANY non-`.git` filesystem event under `root` (including hidden, ignored, or
    /// `DEFAULT_IGNORE_DIRS` paths) so `diff_impact` never serves stale worktree diffs.
    pub worktree_event_generation: u64,
    pub next_file_id: u32,
    /// Sorted by `cmp_dfs_posix` for exact `batch_search` ordering parity.
    pub files: Vec<IndexedFile>,
    /// Sorted by `cmp_dfs_posix`.
    pub dirs: Vec<IndexedDir>,
    pub path_to_idx: HashMap<String, usize>,
    pub abs_to_idx: HashMap<PathBuf, usize>,
    pub id_to_idx: HashMap<u32, usize>,
    /// File indices sorted by `rel_posix.cmp` (lexicographical order matching `batch_search`).
    pub lex_order_indices: Vec<usize>,
    /// `lex_rank[idx]` is the lexicographical rank of `files[idx].rel_posix`.
    pub lex_rank: Vec<usize>,
    /// Indices of oversized (`> MAX_INDEXED_FILE_BYTES`) or unreadable files (usually empty).
    pub special_skip_indices: Vec<usize>,
    /// Indices of files with `IndexedDecodeKind::NonUtf8Auto` or `IndexedDecodeKind::Utf16Bomless`
    /// (usually empty in UTF-8 repos; consulted under strict `RequestedEncoding::Utf8`).
    pub non_utf8_auto_indices: Vec<usize>,
    /// True only for complete, repository-wide content coverage.
    pub content_loaded: bool,
    pub(super) search_scopes: Vec<SearchContentScope>,
    /// True when the repo exceeded the engine's memory budget so RAM content is incomplete.
    pub content_partial: bool,
    pub content_bytes: usize,
    pub trigrams: Option<TrigramIndex>,
}

impl RepoState {
    fn new(root: PathBuf, in_git_repo: bool) -> Self {
        Self {
            root,
            in_git_repo,
            initialized: false,
            watcher_active: false,
            has_symlinks: false,
            catalog_truncated: false,
            unreachable_dirs: 0,
            unreachable_dir_samples: Vec::new(),
            skipped_errors: 0,
            skipped_samples: Vec::new(),
            catalog_generation: 0,
            content_generation: 0,
            manifest_generation: 0,
            git_meta_generation: 0,
            worktree_event_generation: 0,
            next_file_id: 1,
            files: Vec::new(),
            dirs: Vec::new(),
            path_to_idx: HashMap::new(),
            abs_to_idx: HashMap::new(),
            id_to_idx: HashMap::new(),
            lex_order_indices: Vec::new(),
            lex_rank: Vec::new(),
            special_skip_indices: Vec::new(),
            non_utf8_auto_indices: Vec::new(),
            content_loaded: false,
            search_scopes: Vec::new(),
            content_partial: false,
            content_bytes: 0,
            trigrams: None,
        }
    }

    pub fn approx_memory_bytes(&self) -> usize {
        let tri_bytes = self.trigrams.as_ref().map_or(0, TrigramIndex::approx_bytes);
        let meta_bytes = self.files.len() * 192 + self.dirs.len() * 128;
        self.content_bytes + tri_bytes + meta_bytes
    }

    /// Looks up a tracked file index by absolute path using platform-normalized keys
    /// (case-insensitive POSIX-normalized on Windows, with canonical fallback).
    pub fn lookup_abs_idx(&self, path: &Path) -> Option<usize> {
        let key = abs_lookup_key(path);
        if let Some(&idx) = self.abs_to_idx.get(&key) {
            return Some(idx);
        }
        let canon = canonicalize_best_effort(path);
        let canon_key = abs_lookup_key(&canon);
        if canon_key != key {
            return self.abs_to_idx.get(&canon_key).copied();
        }
        None
    }

    /// Releases all in-memory file contents and trigrams.
    pub(super) fn clear_content(&mut self, mark_partial: bool) {
        for f in &mut self.files {
            f.text = None;
            f.decode_kind = IndexedDecodeKind::Unloaded;
        }
        self.content_bytes = 0;
        self.trigrams = None;
        self.content_loaded = false;
        self.search_scopes.clear();
        self.content_partial = mark_partial;
        self.refresh_decode_skip_indices();
    }

    /// Recomputes `special_skip_indices` and `non_utf8_auto_indices` in one linear pass over
    /// `files` so trigram-pruned searches stay O(hits) instead of O(total_files).
    pub(super) fn refresh_decode_skip_indices(&mut self) {
        self.special_skip_indices.clear();
        self.non_utf8_auto_indices.clear();
        for (idx, f) in self.files.iter().enumerate() {
            if matches!(
                f.decode_kind,
                IndexedDecodeKind::TooLarge | IndexedDecodeKind::Unreadable
            ) || f.fingerprint.len > MAX_INDEXED_FILE_BYTES
            {
                self.special_skip_indices.push(idx);
            } else if matches!(
                f.decode_kind,
                IndexedDecodeKind::NonUtf8Auto | IndexedDecodeKind::Utf16Bomless
            ) {
                self.non_utf8_auto_indices.push(idx);
            }
        }
    }

    /// Rebuilds the 3 lookup maps and precomputed lexical order assuming `files` and `dirs`
    /// are already in DFS order.
    pub(super) fn rebuild_lookups_sorted(&mut self) {
        self.path_to_idx.clear();
        self.abs_to_idx.clear();
        self.id_to_idx.clear();
        let n = self.files.len();
        self.path_to_idx.reserve(n);
        self.abs_to_idx.reserve(n);
        self.id_to_idx.reserve(n);
        for (idx, f) in self.files.iter().enumerate() {
            self.path_to_idx.insert(f.rel_posix.clone(), idx);
            self.abs_to_idx.insert(abs_lookup_key(&f.abs_path), idx);
            self.id_to_idx.insert(f.id, idx);
        }
        self.lex_order_indices.clear();
        self.lex_order_indices.extend(0..n);
        self.lex_order_indices
            .sort_unstable_by(|&a, &b| self.files[a].rel_posix.cmp(&self.files[b].rel_posix));
        self.lex_rank.resize(n, 0);
        for (rank, &idx) in self.lex_order_indices.iter().enumerate() {
            self.lex_rank[idx] = rank;
        }
        self.refresh_decode_skip_indices();
    }
}

#[derive(Default)]
pub(super) struct DirtyState {
    pub(super) full_rescan: bool,
    pub(super) dirty_paths: HashSet<PathBuf>,
    /// Dirty paths from create/remove/rename or write-through events; a tracked directory in this
    /// set promotes to `full_rescan` so same-name recreation/rename never leaves ghost files.
    pub(super) structural_dirty_paths: HashSet<PathBuf>,
    pub(super) pending_unreadable: HashMap<PathBuf, (PathBuf, Instant, u8)>,
    pub(super) git_meta_dirty: bool,
    pub(super) worktree_event_dirty: bool,
    pub(super) root_removed: bool,
    restart_watcher: bool,
}

const MAX_UNREADABLE_RETRY_ATTEMPTS: u8 = 8;

fn unreadable_retry_delay(prev_attempts: u8) -> Duration {
    match prev_attempts {
        0 => Duration::ZERO,
        1 => Duration::from_millis(50),
        2 => Duration::from_millis(200),
        3 => Duration::from_millis(500),
        4 => Duration::from_secs(1),
        5 => Duration::from_secs(2),
        _ => Duration::from_secs(5),
    }
}

/// RAII guard ensuring `RepoHandle::sync_in_flight` resets to `false` even on panic.
struct SyncInFlightGuard<'a> {
    flag: &'a AtomicBool,
}

impl<'a> SyncInFlightGuard<'a> {
    fn enter(flag: &'a AtomicBool) -> Self {
        flag.store(true, Ordering::Release);
        Self { flag }
    }
}

impl Drop for SyncInFlightGuard<'_> {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::Release);
    }
}

/// Live repository watcher handle (`ReadDirectoryChangesW` on Windows).
pub(super) type RepoWatcher = RecommendedWatcher;

/// Live handle to one tracked repository inside `WorkspaceEngine`.
pub struct RepoHandle {
    pub(super) root: PathBuf,
    ephemeral_temp: bool,
    pub(super) max_content_bytes: usize,
    pub(super) ast_cache: Arc<FileAstCache>,
    budget_registry: Option<Weak<RepoRegistry>>,
    /// Singleflight lock serializing initial builds & sync mutations so concurrent
    /// cold tools share one scan instead of racing on disk.
    sync_lock: Mutex<()>,
    /// True while a thread holds `sync_lock` and has drained dirty flags or is mutating state.
    sync_in_flight: AtomicBool,
    pub(super) state: RwLock<RepoState>,
    dirty: Arc<Mutex<DirtyState>>,
    watcher: Mutex<Option<RepoWatcher>>,
    dep_graph_ext: Mutex<Option<Arc<dyn Any + Send + Sync>>>,
    last_access_tick: AtomicU64,
    last_watcher_access: Mutex<Instant>,
    pub(super) full_sync_count: AtomicU64,
    pub(super) incremental_sync_count: AtomicU64,
    pub(super) content_read_count: AtomicU64,
}

impl RepoHandle {
    pub(super) fn new(
        root: PathBuf,
        max_content_bytes: usize,
        ast_cache: Arc<FileAstCache>,
        access_tick: u64,
        budget_registry: Option<Weak<RepoRegistry>>,
    ) -> Self {
        let in_git_repo = find_git_root(&root).is_some();
        let ephemeral_temp = is_ephemeral_temp_dir(&root);
        Self {
            root: root.clone(),
            ephemeral_temp,
            max_content_bytes,
            ast_cache,
            budget_registry,
            sync_lock: Mutex::new(()),
            sync_in_flight: AtomicBool::new(false),
            state: RwLock::new(RepoState::new(root, in_git_repo)),
            dirty: Arc::new(Mutex::new(DirtyState::default())),
            watcher: Mutex::new(None),
            dep_graph_ext: Mutex::new(None),
            last_access_tick: AtomicU64::new(access_tick),
            last_watcher_access: Mutex::new(Instant::now()),
            full_sync_count: AtomicU64::new(0),
            incremental_sync_count: AtomicU64::new(0),
            content_read_count: AtomicU64::new(0),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn touch(&self, tick: u64) {
        self.last_access_tick.store(tick, Ordering::Relaxed);
        *self.last_watcher_access.lock() = Instant::now();
    }

    pub fn last_access_tick(&self) -> u64 {
        self.last_access_tick.load(Ordering::Relaxed)
    }

    pub fn approx_memory_bytes(&self) -> usize {
        self.state.read().approx_memory_bytes()
    }

    pub(super) fn memory_accounting(&self) -> (usize, bool) {
        let state = self.state.read();
        let has_reclaimable = state.content_loaded
            || state.content_partial
            || state.content_bytes > 0
            || state.trigrams.is_some();
        (state.approx_memory_bytes(), has_reclaimable)
    }

    /// Acquires a shared read guard to the synchronized repository state.
    pub fn read_state(&self) -> parking_lot::RwLockReadGuard<'_, RepoState> {
        self.state.read()
    }

    /// Accesses or initializes an opaque per-repo extension (e.g. `agyrs-analyze`'s incremental dep_graph).
    pub fn dep_graph_extension<T: Any + Send + Sync + 'static, F: FnOnce() -> T>(
        &self,
        init: F,
    ) -> Arc<T> {
        let mut guard = self.dep_graph_ext.lock();
        if let Some(ref existing) = *guard
            && let Ok(typed) = Arc::clone(existing).downcast::<T>()
        {
            return typed;
        }
        let created = Arc::new(init());
        *guard = Some(Arc::clone(&created) as Arc<dyn Any + Send + Sync>);
        created
    }

    /// Evicts cached file contents and trigram index to reclaim memory while keeping the lightweight catalog.
    pub fn evict_content(&self) {
        let _ = self.evict_content_returning_freed();
    }

    pub(super) fn evict_content_returning_freed(&self) -> usize {
        let _sync = self.sync_lock.lock();
        let _in_flight = SyncInFlightGuard::enter(&self.sync_in_flight);
        let mut state = self.state.write();
        if !state.content_loaded
            && !state.content_partial
            && state.content_bytes == 0
            && state.trigrams.is_none()
        {
            return 0;
        }
        let before = state.approx_memory_bytes();
        state.clear_content(false);
        let after = state.approx_memory_bytes();
        before.saturating_sub(after)
    }

    pub fn is_ephemeral(&self) -> bool {
        self.ephemeral_temp
    }

    pub(super) fn has_watcher_or_needs_restart(&self) -> bool {
        self.state.read().watcher_active || self.dirty.lock().restart_watcher
    }

    pub(super) fn take_idle_watcher(&self, idle: Duration) -> Option<RepoWatcher> {
        if self.last_watcher_access.lock().elapsed() < idle {
            return None;
        }
        let watcher = self.watcher.lock().take()?;
        let mut state = self.state.write();
        state.watcher_active = false;
        // Files may be replaced with the same size and mtime while nobody is listening.
        for file in &mut state.files {
            file.fingerprint = FileFingerprint::INVALID;
        }
        drop(state);
        self.ast_cache.invalidate_root(&self.root);
        let mut dirty = self.dirty.lock();
        dirty.full_rescan = true;
        dirty.restart_watcher = true;
        dirty.worktree_event_dirty = true;
        dirty.git_meta_dirty = true;
        Some(watcher)
    }

    /// Drops the OS watcher handle (used on eviction or when root disappears).
    pub fn stop_watcher(&self) {
        let mut w = self.watcher.lock();
        *w = None;
        self.state.write().watcher_active = false;
    }

    /// Returns true if the watched root directory was removed on disk.
    pub fn is_root_removed(&self) -> bool {
        self.dirty.lock().root_removed
    }

    /// Synchronizes the repository catalog (and optionally RAM content + trigram index) with disk.
    ///
    /// - Warm path with active OS watcher and no pending events: shared state read lock + `dirty` mutex + `Instant::now()` due-retry check, zero filesystem I/O.
    /// - Incremental dirty-file path: updates ONLY mutated files + trigrams + AST cache (<0.5ms per file).
    /// - Ephemeral temp dirs (no OS handle held so Windows `fs.rmSync` never hits `EBUSY`): fast parallel
    ///   catalog diff preserving unchanged `Arc<str>` + trigrams.
    pub fn sync_if_needed(&self, want_content: bool) {
        self.sync_content(want_content, &[]);
    }

    pub(super) fn sync_content(&self, want_content: bool, requested: &[SearchContentScope]) {
        // Ultra-fast warm path: skip only when no sync is in flight and no dirty events exist.
        // Re-check `sync_in_flight` while holding `dirty` so a concurrent sync that already
        // drained `dirty` cannot be bypassed before committing its new state.
        if !self.sync_in_flight.load(Ordering::Acquire) {
            let state = self.state.read();
            let content_ready = state.covers_request(requested) || state.content_partial;
            if state.initialized && state.watcher_active && (!want_content || content_ready) {
                let dirty = self.dirty.lock();
                let now = Instant::now();
                let unreadable_due = (want_content || state.trigrams.is_some())
                    && dirty
                        .pending_unreadable
                        .values()
                        .any(|(_, retry_after, _)| *retry_after <= now);
                if !self.sync_in_flight.load(Ordering::Acquire)
                    && !dirty.full_rescan
                    && dirty.dirty_paths.is_empty()
                    && !dirty.git_meta_dirty
                    && !dirty.worktree_event_dirty
                    && !unreadable_due
                {
                    return;
                }
            }
        }

        let did_load_content = {
            let _sync = self.sync_lock.lock();
            let _in_flight = SyncInFlightGuard::enter(&self.sync_in_flight);

            if let Some(registry) = self.budget_registry.as_ref().and_then(Weak::upgrade) {
                self.touch(registry.next_tick());
            }

            // Double-check after acquiring singleflight sync lock.
            let (initialized, watcher_active, has_content, content_partial, scopes) = {
                let state = self.state.read();
                let has_content = state.trigrams.is_some();
                let content_partial = state.content_partial;
                let scopes = if !want_content {
                    state.search_scopes.clone()
                } else {
                    state.extended_search_scopes(requested)
                };
                (
                    state.initialized,
                    state.watcher_active,
                    has_content,
                    content_partial,
                    scopes,
                )
            };

            if !initialized {
                // Classic watch-before-scan: start OS watcher BEFORE walking disk so zero mutations
                // occurring during the initial scan can be missed.
                let watcher_ok = if self.ephemeral_temp {
                    false
                } else {
                    self.start_watcher()
                };
                // Drain dirty flags queued prior to the initial walk while preserving any
                // concurrent write-through or watcher events that arrive DURING the walk.
                let (pre_git_meta_dirty, pre_worktree_event_dirty) = {
                    let mut d = self.dirty.lock();
                    d.full_rescan = false;
                    d.dirty_paths.clear();
                    d.structural_dirty_paths.clear();
                    let gm = d.git_meta_dirty;
                    let we = d.worktree_event_dirty;
                    d.git_meta_dirty = false;
                    d.worktree_event_dirty = false;
                    (gm, we)
                };
                self.full_catalog_sync_with_retries(
                    watcher_ok,
                    want_content,
                    &scopes,
                    &HashMap::new(),
                );
                if pre_git_meta_dirty || pre_worktree_event_dirty {
                    let mut state = self.state.write();
                    if pre_git_meta_dirty {
                        state.git_meta_generation += 1;
                    }
                    if pre_worktree_event_dirty {
                        state.worktree_event_generation += 1;
                    }
                }
                want_content
            } else {
                struct DrainedDirty {
                    full_rescan: bool,
                    dirty_paths: HashSet<PathBuf>,
                    structural_dirty_paths: HashSet<PathBuf>,
                    git_meta_dirty: bool,
                    worktree_event_dirty: bool,
                    restart_watcher: bool,
                    due_unreadable_attempts: HashMap<PathBuf, u8>,
                }
                let drained = {
                    let mut d = self.dirty.lock();
                    let fr = d.full_rescan;
                    let mut dp = std::mem::take(&mut d.dirty_paths);
                    let sp = std::mem::take(&mut d.structural_dirty_paths);
                    let gm = d.git_meta_dirty;
                    let we = d.worktree_event_dirty;
                    d.full_rescan = false;
                    d.git_meta_dirty = false;
                    d.worktree_event_dirty = false;
                    let now = Instant::now();
                    let mut due_attempts = HashMap::new();
                    if fr {
                        for (key, (_, _, attempts)) in d.pending_unreadable.drain() {
                            due_attempts.insert(key, attempts);
                        }
                    } else if (want_content || has_content) && !d.pending_unreadable.is_empty() {
                        let due_keys: Vec<PathBuf> = d
                            .pending_unreadable
                            .iter()
                            .filter(|(_, (_, retry_after, _))| *retry_after <= now)
                            .map(|(k, _)| k.clone())
                            .collect();
                        for key in due_keys {
                            if let Some((abs_path, _, attempts)) = d.pending_unreadable.remove(&key)
                            {
                                due_attempts.insert(key, attempts);
                                dp.insert(abs_path);
                            }
                        }
                    }
                    DrainedDirty {
                        full_rescan: fr,
                        dirty_paths: dp,
                        structural_dirty_paths: sp,
                        git_meta_dirty: gm,
                        worktree_event_dirty: we,
                        restart_watcher: std::mem::take(&mut d.restart_watcher),
                        due_unreadable_attempts: due_attempts,
                    }
                };

                if drained.git_meta_dirty || drained.worktree_event_dirty {
                    let mut state = self.state.write();
                    if drained.git_meta_dirty {
                        state.git_meta_generation += 1;
                    }
                    if drained.worktree_event_dirty {
                        state.worktree_event_generation += 1;
                    }
                }

                let watcher_restarted =
                    !watcher_active && drained.restart_watcher && self.start_watcher();
                if !watcher_active && drained.restart_watcher && !watcher_restarted {
                    self.dirty.lock().restart_watcher = true;
                }
                let watcher_active = watcher_active || watcher_restarted;
                if !watcher_active {
                    // A directory without a watcher uses a parallel diff walk on every access.
                    let load = (want_content && !content_partial) || has_content;
                    self.full_catalog_sync_with_retries(
                        false,
                        load,
                        &scopes,
                        &drained.due_unreadable_attempts,
                    );
                    load
                } else if drained.full_rescan || watcher_restarted {
                    let load = (want_content && !content_partial) || has_content;
                    self.full_catalog_sync_with_retries(
                        true,
                        load,
                        &scopes,
                        &drained.due_unreadable_attempts,
                    );
                    load
                } else {
                    let mut ran_full = false;
                    let mut updated_content = false;
                    if !drained.dirty_paths.is_empty() {
                        let need_full = self.apply_incremental_dirty_paths_with_retries(
                            &drained.dirty_paths,
                            &drained.structural_dirty_paths,
                            &drained.due_unreadable_attempts,
                        );
                        if need_full {
                            let load = (want_content && !content_partial) || has_content;
                            self.full_catalog_sync_with_retries(
                                true,
                                load,
                                &scopes,
                                &drained.due_unreadable_attempts,
                            );
                            ran_full = true;
                            updated_content = load;
                        } else {
                            updated_content = has_content;
                        }
                    }

                    if !ran_full && want_content {
                        let (loaded_now, partial_now) = {
                            let s = self.state.read();
                            (s.covers_request(requested), s.content_partial)
                        };
                        if !loaded_now && !partial_now {
                            self.populate_content_and_trigrams(&scopes);
                            updated_content = true;
                        }
                    }
                    updated_content
                }
            }
        };

        // Enforce cross-repo LRU budget strictly AFTER releasing `sync_lock` and `sync_in_flight`
        // so concurrent syncs across repositories can never form an AB-BA lock cycle.
        if did_load_content
            && self.state.read().trigrams.is_some()
            && let Some(registry) = self.budget_registry.as_ref().and_then(Weak::upgrade)
        {
            registry.enforce_memory_budget(&self.root);
        }
    }

    /// Synchronously records write-through dirty paths right after `apply_edits` commits on disk.
    ///
    /// Invalidating AST cache and enqueueing dirty paths synchronously takes ~0.01 ms (zero disk
    /// re-read or trigram churn inside `apply_edits`) while guaranteeing zero race window for the
    /// immediately following read/search/graph call, which drains these paths before serving.
    pub fn apply_write_through(&self, committed_paths: &[PathBuf]) {
        if committed_paths.is_empty() {
            return;
        }
        let normalized: Vec<PathBuf> = committed_paths
            .iter()
            .map(|p| {
                let norm = normalize_event_path(p, &self.root);
                self.ast_cache.invalidate_canonical_path(&norm);
                norm
            })
            .collect();
        self.enqueue_write_through_normalized(normalized);
    }

    pub(super) fn apply_write_through_pre_normalized(&self, normalized: Vec<PathBuf>) {
        if normalized.is_empty() {
            return;
        }
        self.enqueue_write_through_normalized(normalized);
    }

    fn enqueue_write_through_normalized(&self, normalized: Vec<PathBuf>) {
        let mut d = self.dirty.lock();
        d.worktree_event_dirty = true;
        if d.full_rescan {
            return;
        }
        for norm in normalized {
            if norm
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| crate::ignore_rules::STANDARD_IGNORE_FILENAMES.contains(&name))
            {
                d.full_rescan = true;
                d.dirty_paths.clear();
                d.structural_dirty_paths.clear();
                return;
            }
            d.structural_dirty_paths.insert(norm.clone());
            d.dirty_paths.insert(norm);
        }
        if d.dirty_paths.len() > DIRTY_PATH_PROMOTE_THRESHOLD {
            d.full_rescan = true;
            d.dirty_paths.clear();
            d.structural_dirty_paths.clear();
        }
    }

    pub(super) fn sync_unreadable_retries(
        &self,
        schedule_retries: bool,
        resolved_paths: &[PathBuf],
        still_unreadable: &[PathBuf],
        due_attempts: &HashMap<PathBuf, u8>,
    ) {
        if resolved_paths.is_empty() && still_unreadable.is_empty() {
            return;
        }
        let existing_unreadable: Vec<(PathBuf, PathBuf)> = if schedule_retries {
            still_unreadable
                .iter()
                .filter(|p| p.symlink_metadata().is_ok())
                .map(|p| (abs_lookup_key(p), p.clone()))
                .collect()
        } else {
            Vec::new()
        };

        let mut d = self.dirty.lock();
        for p in resolved_paths {
            d.pending_unreadable.remove(&abs_lookup_key(p));
        }
        if !schedule_retries {
            for p in still_unreadable {
                d.pending_unreadable.remove(&abs_lookup_key(p));
            }
            return;
        }
        let now = Instant::now();
        for (key, abs_path) in existing_unreadable {
            let prev = due_attempts
                .get(&key)
                .copied()
                .unwrap_or_else(|| d.pending_unreadable.get(&key).map_or(0, |(_, _, n)| *n));
            if prev >= MAX_UNREADABLE_RETRY_ATTEMPTS {
                d.pending_unreadable.remove(&key);
                continue;
            }
            let delay = unreadable_retry_delay(prev);
            d.pending_unreadable
                .insert(key, (abs_path, now + delay, prev.saturating_add(1)));
        }
    }

    #[cfg(test)]
    pub(super) fn pending_unreadable_count(&self) -> usize {
        self.dirty.lock().pending_unreadable.len()
    }

    #[cfg(test)]
    pub(super) fn expire_pending_unreadable_for_test(&self) {
        let past = Instant::now() - Duration::from_secs(1);
        for (_, retry_after, _) in self.dirty.lock().pending_unreadable.values_mut() {
            *retry_after = past;
        }
    }

    #[cfg(test)]
    pub(super) fn full_sync_count(&self) -> u64 {
        self.full_sync_count.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(super) fn incremental_sync_count(&self) -> u64 {
        self.incremental_sync_count.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(super) fn content_read_count(&self) -> u64 {
        self.content_read_count.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(super) fn mark_full_rescan_for_test(&self) {
        self.dirty.lock().full_rescan = true;
    }

    #[cfg(test)]
    pub(super) fn populate_content_under_sync_lock_for_test(&self) {
        let _sync = self.sync_lock.lock();
        let _in_flight = SyncInFlightGuard::enter(&self.sync_in_flight);
        self.populate_content_and_trigrams(&[]);
    }

    #[cfg(test)]
    pub(super) fn apply_incremental_dirty_under_sync_lock_for_test(
        &self,
        dirty_paths: &HashSet<PathBuf>,
    ) -> bool {
        let _sync = self.sync_lock.lock();
        let _in_flight = SyncInFlightGuard::enter(&self.sync_in_flight);
        self.apply_incremental_dirty_paths(dirty_paths)
    }

    #[cfg(test)]
    pub(super) fn deliver_notify_event_for_test(&self, event: Event) {
        handle_notify_event(Ok(event), &self.root, &self.dirty);
    }

    fn start_watcher(&self) -> bool {
        let dirty = Arc::clone(&self.dirty);
        let root_for_cb = self.root.clone();
        let watcher_res = notify::recommended_watcher(move |res: notify::Result<Event>| {
            handle_notify_event(res, &root_for_cb, &dirty);
        });
        let Ok(mut watcher) = watcher_res else {
            return false;
        };
        if watcher.watch(&self.root, RecursiveMode::Recursive).is_err() {
            return false;
        }
        *self.watcher.lock() = Some(watcher);
        true
    }
}

pub(super) fn handle_notify_event(
    res: notify::Result<Event>,
    root: &Path,
    dirty: &Arc<Mutex<DirtyState>>,
) {
    let Ok(event) = res else {
        let mut d = dirty.lock();
        d.full_rescan = true;
        d.git_meta_dirty = true;
        d.worktree_event_dirty = true;
        return;
    };

    if event.need_rescan() {
        let mut d = dirty.lock();
        d.full_rescan = true;
        d.git_meta_dirty = true;
        d.worktree_event_dirty = true;
        return;
    }

    let is_structural = matches!(
        event.kind,
        EventKind::Create(CreateKind::Folder) | EventKind::Remove(RemoveKind::Folder)
    );
    let is_lifecycle_or_rename = matches!(
        event.kind,
        EventKind::Any
            | EventKind::Create(_)
            | EventKind::Remove(_)
            | EventKind::Modify(ModifyKind::Name(_))
            | EventKind::Other
    );

    let mut d = dirty.lock();
    for raw_path in event.paths {
        let path = strip_windows_verbatim(raw_path);
        let Some(rel_posix) = rel_posix_under(root, &path) else {
            continue;
        };
        if rel_posix.is_empty() {
            if matches!(event.kind, EventKind::Remove(_)) {
                d.root_removed = true;
                d.full_rescan = true;
            }
            continue;
        }

        let first_seg = rel_posix.split('/').next().unwrap_or("");
        if first_seg.eq_ignore_ascii_case(".git") {
            let rel_cmp = rel_posix.to_ascii_lowercase();
            if rel_cmp.starts_with(".git/objects") || rel_cmp.starts_with(".git/logs") {
                continue;
            }
            if rel_cmp == ".git/info/exclude" {
                d.full_rescan = true;
            }
            d.git_meta_dirty = true;
            continue;
        }

        let file_name = rel_posix.rsplit('/').next().unwrap_or(&rel_posix);
        if is_agy_transient_file(file_name) {
            continue;
        }

        // Any non-`.git` non-transient path change (including tracked files inside `vendor/`,
        // `dist/`, `.github/`, or force-added gitignored files) invalidates worktree diff caches
        // without triggering unnecessary catalog rescans.
        d.worktree_event_dirty = true;

        // Ignore catalog churn under DEFAULT_IGNORE_DIRS (node_modules, target, dist, etc.).
        let ignored_dir_hit = rel_posix
            .split('/')
            .any(|seg| DEFAULT_IGNORE_DIRS.contains(&seg));
        if ignored_dir_hit {
            continue;
        }

        if crate::ignore_rules::STANDARD_IGNORE_FILENAMES.contains(&file_name) {
            d.full_rescan = true;
            continue;
        }

        if is_structural {
            d.full_rescan = true;
            continue;
        }

        if !d.full_rescan {
            if is_lifecycle_or_rename {
                d.structural_dirty_paths.insert(path.clone());
            }
            d.dirty_paths.insert(path);
            if d.dirty_paths.len() > DIRTY_PATH_PROMOTE_THRESHOLD {
                d.full_rescan = true;
                d.dirty_paths.clear();
                d.structural_dirty_paths.clear();
            }
        }
    }
}

pub(super) fn abs_lookup_key(path: &Path) -> PathBuf {
    platform_path_key(normalize_lexical(&strip_windows_verbatim(
        path.to_path_buf(),
    )))
}

pub(super) fn platform_path_key(path: PathBuf) -> PathBuf {
    PathBuf::from(crate::paths::to_posix_path(&path.to_string_lossy()).to_ascii_lowercase())
}

pub(super) fn path_is_under_dir(path: &Path, dir: &Path) -> bool {
    let p_lossy = path.to_string_lossy();
    let d_lossy = dir.to_string_lossy();
    let pb = p_lossy.as_bytes();
    let db = d_lossy.as_bytes();
    let mut d_len = db.len();
    while d_len > 0 && (db[d_len - 1] == b'\\' || db[d_len - 1] == b'/') {
        if d_len == 3 && db[1] == b':' {
            break;
        }
        d_len -= 1;
    }
    if pb.len() < d_len {
        return false;
    }
    for i in 0..d_len {
        let a = if pb[i] == b'/' {
            b'\\'
        } else {
            pb[i].to_ascii_lowercase()
        };
        let b = if db[i] == b'/' {
            b'\\'
        } else {
            db[i].to_ascii_lowercase()
        };
        if a != b {
            return false;
        }
    }
    pb.len() == d_len
        || pb[d_len] == b'\\'
        || pb[d_len] == b'/'
        || (d_len > 0 && (db[d_len - 1] == b'\\' || db[d_len - 1] == b'/'))
}

pub(super) fn normalize_event_path(path: &Path, root: &Path) -> PathBuf {
    let lex = normalize_lexical(&strip_windows_verbatim(path.to_path_buf()));
    if rel_posix_under(root, &lex).is_some() {
        return lex;
    }
    canonicalize_best_effort(&lex)
}

/// Checks whether `root` resides inside the OS temporary directory.
/// On Windows, holding an OS `ReadDirectoryChangesW` handle on short-lived temp dirs
/// can cause `fs.rmSync` in test harnesses to hit `EBUSY`; those directories use fast
/// stat-diff sync instead of an open watcher handle.
pub(super) fn is_ephemeral_temp_dir(root: &Path) -> bool {
    let temp_root = canonicalize_best_effort(&std::env::temp_dir());
    let norm_root = canonicalize_best_effort(root);
    path_is_under_dir(&norm_root, &temp_root)
}

pub fn is_agy_transient_file(name: &str) -> bool {
    name.starts_with(".agy-lock-")
        || (name.starts_with('.')
            && (name.contains(".agy-tmp-")
                || name.contains(".agy-bak-")
                || name.contains(".agy-rb-")
                || name.contains(".agy-link-")))
}

pub(super) fn is_manifest_rel_path(rel_posix: &str) -> bool {
    let file_name = rel_posix.rsplit('/').next().unwrap_or(rel_posix);
    matches!(
        file_name,
        "Cargo.toml" | "package.json" | "pnpm-workspace.yaml" | "go.mod"
    ) || (file_name.ends_with(".json")
        && (file_name.starts_with("tsconfig") || file_name.starts_with("jsconfig")))
}

/// Orders relative paths by depth-first traversal of path segments.
pub fn cmp_dfs_posix(a: &str, b: &str) -> std::cmp::Ordering {
    let a_trim = a.trim_end_matches('/');
    let b_trim = b.trim_end_matches('/');
    a_trim
        .split('/')
        .cmp(b_trim.split('/'))
        .then_with(|| a.cmp(b))
}
