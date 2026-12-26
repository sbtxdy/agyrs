//! Per-repository live file catalog, in-memory content store, trigram index, and OS file watcher.

use super::ast_cache::{FileAstCache, FileFingerprint};
pub use super::repo_watch::is_agy_transient_file;
#[cfg(test)]
pub(super) use super::repo_watch::{DirtyState, handle_notify_event};
use super::repo_watch::{ForcedRehash, RepoWatcher};
pub(super) use super::repo_watch::{
    abs_lookup_key, is_ephemeral_temp_dir, is_manifest_rel_path, normalize_event_path,
    path_is_under_dir,
};
use super::sync::{ExternalRules, RuleProbe};
use super::trigram::TrigramIndex;
use super::{RepoRegistry, SearchContentScope};
use crate::paths::{canonicalize_best_effort, find_git_root, rel_posix_under};
use parking_lot::{Mutex, RwLock};
use std::any::{Any, TypeId};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Instant;

/// Maximum single file size loaded into the in-memory content/trigram store (8 MiB, matching `agyrs-search`).
pub const MAX_INDEXED_FILE_BYTES: u64 = 8 * 1024 * 1024;
/// Maximum number of files tracked in a single workspace snapshot.
pub(super) const MAX_INDEXED_FILES: usize = 100_000;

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
    pub stamp: super::FileChangeStamp,
    /// True only when both clocks were stable before reading the indexed text.
    /// A later query must not promote an ambiguous snapshot based on its age.
    pub stamp_stable_at_read: bool,
    /// Monotonic per-repo revision incremented whenever this entry is created or refreshed.
    pub version: u64,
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
    /// Whole-repository callers must still fall back when any link is present.
    pub has_symlinks: bool,
    pub(super) symlink_paths: BTreeSet<PathBuf>,
    pub catalog_truncated: bool,
    pub unreachable_dirs: usize,
    pub unreachable_dir_samples: Vec<String>,
    pub skipped_errors: usize,
    pub skipped_samples: Vec<String>,
    pub catalog_generation: u64,
    /// Also changes when postings are evicted or repopulated. A lazy reader may
    /// otherwise reuse a candidate list across an unload/reload with identical mtimes.
    pub content_generation: u64,
    pub manifest_generation: u64,
    pub git_meta_generation: u64,
    /// Includes tracked paths outside the catalog, even under default-ignored directories.
    pub worktree_event_generation: u64,
    pub next_file_id: u32,
    pub(super) next_file_version: u64,
    /// Sorted by `cmp_dfs_posix` for exact `batch_search` ordering parity.
    pub files: Vec<IndexedFile>,
    /// Sorted by `cmp_dfs_posix`.
    pub dirs: Vec<IndexedDir>,
    /// Root and directory clocks captured before enumerating their children.
    /// A watcher event can update `dirs` for glob sorting while a sibling's
    /// event is still pending. Only the walk can confirm complete membership.
    pub(super) walked_directories: Arc<[(PathBuf, i128)]>,
    pub(super) external_rules: Option<ExternalRules>,
    pub(super) rule_probes: Arc<[RuleProbe]>,
    pub(super) folded_dirs: HashMap<String, usize>,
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
    pub(super) disk_cache_exclusions: HashSet<u32>,
    /// Incremental edits and failed publications need a fresh full snapshot.
    pub(super) disk_snapshot_dirty: Arc<AtomicBool>,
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
            symlink_paths: BTreeSet::new(),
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
            next_file_version: 1,
            files: Vec::new(),
            dirs: Vec::new(),
            walked_directories: Arc::default(),
            external_rules: None,
            rule_probes: Arc::default(),
            folded_dirs: HashMap::new(),
            path_to_idx: HashMap::new(),
            abs_to_idx: HashMap::new(),
            id_to_idx: HashMap::new(),
            lex_order_indices: Vec::new(),
            lex_rank: Vec::new(),
            special_skip_indices: Vec::new(),
            non_utf8_auto_indices: Vec::new(),
            content_loaded: false,
            search_scopes: Vec::new(),
            disk_cache_exclusions: HashSet::new(),
            disk_snapshot_dirty: Arc::default(),
            content_partial: false,
            content_bytes: 0,
            trigrams: None,
        }
    }

    /// Repeated root changes left no publishable snapshot. Force disk fallback
    /// without reusing file IDs or generations from a previous directory.
    pub(super) fn discard_unstable_catalog(&mut self) {
        *self = Self {
            initialized: true,
            catalog_truncated: true,
            catalog_generation: self.catalog_generation + 1,
            content_generation: self.content_generation + 1,
            manifest_generation: self.manifest_generation + 1,
            git_meta_generation: self.git_meta_generation + 1,
            worktree_event_generation: self.worktree_event_generation + 1,
            next_file_id: self.next_file_id,
            next_file_version: self.next_file_version,
            ..Self::new(self.root.clone(), self.in_git_repo)
        };
    }

    /// Returns true when the repository catalog is initialized, complete (non-truncated),
    /// and free of symlinks/junctions so indexed fast paths are safe to serve.
    pub fn has_healthy_catalog(&self) -> bool {
        self.initialized && !self.has_symlinks && !self.catalog_truncated
    }

    /// A subtree needs disk traversal if it contains a link or crosses one on the way in.
    /// The empty prefix denotes a whole-repository query.
    pub fn has_symlinks_in_scope(&self, sub_prefix: &str) -> bool {
        if !self.has_symlinks || sub_prefix.is_empty() {
            return self.has_symlinks;
        }
        overlaps_path(&self.symlink_paths, &symlink_key(sub_prefix))
    }

    pub(super) fn traverses_symlink(&self, relative: &Path) -> bool {
        relative.ancestors().any(|p| self.symlink_paths.contains(p))
    }

    /// Prefer an exact match, including in case-sensitive directories on Windows.
    pub fn lookup_dir_idx(&self, rel_posix: &str) -> Option<usize> {
        self.dirs
            .binary_search_by(|dir| cmp_dfs_posix(&dir.rel_posix, rel_posix))
            .ok()
            .or_else(|| self.folded_dirs.get(&rel_posix.to_lowercase()).copied())
    }

    /// Returns true when the repository has both a healthy catalog and complete, non-partial
    /// in-memory file content coverage.
    pub fn has_full_healthy_content(&self) -> bool {
        self.has_healthy_catalog() && self.content_loaded && !self.content_partial
    }

    /// Returns true when cached file contents or trigrams occupy reclaimable memory.
    pub fn has_reclaimable_content(&self) -> bool {
        self.content_loaded
            || self.content_partial
            || self.content_bytes > 0
            || self.trigrams.is_some()
    }

    pub(super) fn is_content_ready_for(&self, requested: &[SearchContentScope]) -> bool {
        self.covers_request(requested) || self.content_partial
    }

    pub(super) fn can_serve_warm_fast_path(
        &self,
        want_content: bool,
        requested: &[SearchContentScope],
    ) -> bool {
        self.initialized
            && self.watcher_active
            && (!want_content || self.is_content_ready_for(requested))
    }

    fn approx_memory_bytes(&self) -> usize {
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
        self.content_generation += 1;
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

    /// Verifies structural and state-machine invariants across all parallel indices
    /// and content/trigram accounting. Active only in debug/test builds (zero release cost).
    #[cfg(debug_assertions)]
    pub(super) fn debug_assert_invariants(&self) {
        let n = self.files.len();
        debug_assert_eq!(self.path_to_idx.len(), n, "path_to_idx len != files len");
        debug_assert!(self.abs_to_idx.len() <= n, "abs_to_idx len > files len");
        debug_assert_eq!(self.id_to_idx.len(), n, "id_to_idx len != files len");
        debug_assert_eq!(
            self.lex_order_indices.len(),
            n,
            "lex_order_indices len != files len"
        );
        debug_assert_eq!(self.lex_rank.len(), n, "lex_rank len != files len");

        let mut actual_content_bytes = 0usize;
        let mut expected_special = Vec::new();
        let mut expected_non_utf8 = Vec::new();
        let mut unique_abs_keys = std::collections::HashSet::with_capacity(n);
        for (idx, f) in self.files.iter().enumerate() {
            debug_assert!(f.id > 0, "file id must be non-zero for {}", f.rel_posix);
            debug_assert_eq!(self.path_to_idx.get(&f.rel_posix), Some(&idx));
            let abs_key = abs_lookup_key(&f.abs_path);
            let mapped = self.abs_to_idx.get(&abs_key);
            debug_assert!(
                mapped
                    .is_some_and(|&j| j < n && abs_lookup_key(&self.files[j].abs_path) == abs_key),
                "abs_to_idx entry missing or mismatched for {}",
                f.rel_posix
            );
            unique_abs_keys.insert(abs_key);
            debug_assert_eq!(self.id_to_idx.get(&f.id), Some(&idx));
            let rank = self.lex_rank[idx];
            debug_assert!(rank < n && self.lex_order_indices[rank] == idx);
            if let Some(ref text) = f.text {
                actual_content_bytes += text.len();
                debug_assert!(!matches!(
                    f.decode_kind,
                    IndexedDecodeKind::Unloaded
                        | IndexedDecodeKind::Binary
                        | IndexedDecodeKind::TooLarge
                        | IndexedDecodeKind::Unreadable
                ));
            }
            if matches!(
                f.decode_kind,
                IndexedDecodeKind::TooLarge | IndexedDecodeKind::Unreadable
            ) || f.fingerprint.len > MAX_INDEXED_FILE_BYTES
            {
                expected_special.push(idx);
            } else if matches!(
                f.decode_kind,
                IndexedDecodeKind::NonUtf8Auto | IndexedDecodeKind::Utf16Bomless
            ) {
                expected_non_utf8.push(idx);
            }
        }
        debug_assert_eq!(
            self.abs_to_idx.len(),
            unique_abs_keys.len(),
            "abs_to_idx len != unique abs_lookup_key count"
        );
        debug_assert!(
            self.lex_order_indices
                .windows(2)
                .all(|w| self.files[w[0]].rel_posix < self.files[w[1]].rel_posix),
            "lex_order_indices must be strictly sorted by rel_posix"
        );
        debug_assert_eq!(self.special_skip_indices, expected_special);
        debug_assert_eq!(self.non_utf8_auto_indices, expected_non_utf8);
        debug_assert_eq!(
            self.content_bytes, actual_content_bytes,
            "content_bytes diverged from sum of loaded texts"
        );
        if self.content_loaded {
            debug_assert!(!self.content_partial, "content_loaded && content_partial");
            debug_assert!(
                self.search_scopes.is_empty(),
                "content_loaded must have empty search_scopes"
            );
            debug_assert!(self.trigrams.is_some(), "content_loaded requires trigrams");
        }
        if !self.search_scopes.is_empty() {
            debug_assert!(!self.content_partial, "search_scopes && content_partial");
            debug_assert!(self.trigrams.is_some(), "search_scopes require trigrams");
        }
        if self.content_partial {
            debug_assert!(
                self.trigrams.is_none(),
                "content_partial must clear trigrams"
            );
            debug_assert_eq!(
                self.content_bytes, 0,
                "content_partial must clear content_bytes"
            );
        }
        if self.trigrams.is_none() {
            debug_assert_eq!(
                self.content_bytes, 0,
                "trigrams == None must have content_bytes == 0"
            );
        }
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
    pub(super) dirty: Arc<Mutex<super::repo_watch::DirtyState>>,
    pub(super) watcher: Mutex<Option<RepoWatcher>>,
    #[cfg(test)]
    pub(super) on_root_probe: fn(&Self) -> std::io::Result<()>,
    dep_graph_ext: Mutex<HashMap<TypeId, Arc<dyn Any + Send + Sync>>>,
    last_access_tick: AtomicU64,
    pub(super) last_watcher_access: Mutex<Instant>,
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
            dirty: Arc::new(Mutex::new(super::repo_watch::DirtyState::default())),
            watcher: Mutex::new(None),
            #[cfg(test)]
            on_root_probe: |_| Ok(()),
            dep_graph_ext: Mutex::default(),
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

    pub(super) fn touch(&self, tick: u64) {
        self.last_access_tick.store(tick, Ordering::Relaxed);
        *self.last_watcher_access.lock() = Instant::now();
    }

    pub(super) fn last_access_tick(&self) -> u64 {
        self.last_access_tick.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(super) fn approx_memory_bytes(&self) -> usize {
        self.state.read().approx_memory_bytes()
    }

    pub(super) fn accepts_lexical_ancestor(&self, lex: &Path) -> bool {
        let state = self.state.read();
        !state.has_symlinks
            || rel_posix_under(&self.root, lex)
                .is_some_and(|rel| !state.traverses_symlink(&symlink_key(&rel)))
    }

    fn bump_dirty_generations(&self, git_meta_dirty: bool, worktree_event_dirty: bool) {
        if git_meta_dirty || worktree_event_dirty {
            let mut state = self.state.write();
            if git_meta_dirty {
                state.git_meta_generation += 1;
            }
            if worktree_event_dirty {
                state.worktree_event_generation += 1;
            }
        }
    }

    pub(super) fn memory_accounting(&self) -> (usize, bool) {
        let state = self.state.read();
        (state.approx_memory_bytes(), state.has_reclaimable_content())
    }

    /// Acquires a shared read guard to the synchronized repository state.
    pub fn read_state(&self) -> parking_lot::RwLockReadGuard<'_, RepoState> {
        self.state.read()
    }

    /// Keep each kind of graph state for the lifetime of this repository. A trace
    /// snapshot must not replace the dependency resolver or its syntax cache.
    pub fn dep_graph_extension<T: Any + Send + Sync + 'static, F: FnOnce() -> T>(
        &self,
        init: F,
    ) -> Arc<T> {
        let mut extensions = self.dep_graph_ext.lock();
        let entry = extensions
            .entry(TypeId::of::<T>())
            .or_insert_with(|| Arc::new(init()));
        Arc::clone(entry)
            .downcast::<T>()
            .expect("repository extension stored under its own type")
    }

    /// Evicts cached file contents and trigram index to reclaim memory while keeping the lightweight catalog.
    pub fn evict_content(&self) {
        let _ = self.evict_content_returning_freed();
    }

    pub(super) fn evict_content_returning_freed(&self) -> usize {
        let _sync = self.sync_lock.lock();
        let _in_flight = SyncInFlightGuard::enter(&self.sync_in_flight);
        let mut state = self.state.write();
        if !state.has_reclaimable_content() {
            return 0;
        }
        let before = state.approx_memory_bytes();
        state.clear_content(false);
        #[cfg(debug_assertions)]
        state.debug_assert_invariants();
        let after = state.approx_memory_bytes();
        before.saturating_sub(after)
    }

    pub fn is_ephemeral(&self) -> bool {
        self.ephemeral_temp
    }

    /// Synchronizes the repository catalog (and optionally RAM content + trigram index) with disk.
    ///
    /// - Warm path with active OS watcher: probe external rules, pending events and due retries.
    /// - Incremental dirty-file path: updates ONLY mutated files + trigrams + AST cache (<0.5ms per file).
    /// - Ephemeral temp dirs (no OS handle held so Windows `fs.rmSync` never hits `EBUSY`): fast parallel
    ///   catalog diff preserving unchanged `Arc<str>` + trigrams.
    pub fn sync_if_needed(&self, want_content: bool) {
        self.sync_content(want_content, &[]);
    }

    // A concurrent sync may already have drained the dirty queue without
    // publishing its new state. Check again while the queue is locked.
    pub(super) fn sync_is_idle(&self, check_unreadable: bool) -> bool {
        let dirty = self.dirty.lock();
        let now = Instant::now();
        let unreadable_due = check_unreadable
            && dirty
                .pending_unreadable
                .values()
                .any(|(_, retry_after, _)| *retry_after <= now);
        !self.sync_in_flight.load(Ordering::Acquire)
            && !dirty.full_rescan
            && !dirty.restart_watcher
            && dirty.dirty_paths.is_empty()
            && dirty.forced_rehash_paths.is_empty()
            && !dirty.force_rehash_all
            && !dirty.git_meta_dirty
            && !dirty.worktree_event_dirty
            && !dirty.has_pending_outputs()
            && !unreadable_due
    }

    pub(super) fn sync_content(&self, want_content: bool, requested: &[SearchContentScope]) {
        // Probe without holding state or dirty locks. Reuse the observation if a
        // pending event or a new content scope takes us through the slow path.
        let probe_rules = || ExternalRules::recheck(self);
        let mut observed = None;
        if !self.sync_in_flight.load(Ordering::Acquire) && self.state.read().watcher_active {
            observed = probe_rules();
            let root_changed = self.watcher_root_changed();
            let state = self.state.read();
            if !root_changed
                && observed.is_some()
                && state.external_rules == observed
                && state.can_serve_warm_fast_path(want_content, requested)
                && self.sync_is_idle(want_content || state.trigrams.is_some())
            {
                return;
            }
        }

        let did_load_content = {
            let _sync = self.sync_lock.lock();
            let _in_flight = SyncInFlightGuard::enter(&self.sync_in_flight);

            if let Some(registry) = self.budget_registry.as_ref().and_then(Weak::upgrade) {
                self.touch(registry.next_tick());
            }

            // The watcher may have been replaced while waiting for another sync.
            if self.watcher_root_changed() {
                self.discard_replaced_watcher();
            }
            // Double-check after acquiring singleflight sync lock.
            let (initialized, watcher_active, has_content, content_partial, scopes) = {
                let mut state = self.state.write();
                let has_content = state.trigrams.is_some();
                let content_partial = state.content_partial;
                let scopes = if !want_content {
                    state.search_scopes.clone()
                } else {
                    state.extended_search_scopes(requested, self.max_content_bytes)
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
                let (pre_git_meta_dirty, pre_worktree_event_dirty, pre_forced_rehash) = {
                    let mut d = self.lock_dirty_for_sync();
                    d.restart_watcher = !self.ephemeral_temp && !watcher_ok;
                    d.full_rescan = false;
                    d.dirty_paths.clear();
                    d.structural_dirty_paths.clear();
                    let forced_rehash = ForcedRehash {
                        all: std::mem::take(&mut d.force_rehash_all),
                        keys: std::mem::take(&mut d.forced_rehash_paths),
                        after_idle: false,
                    };
                    let gm = d.git_meta_dirty;
                    let we = d.worktree_event_dirty;
                    d.git_meta_dirty = false;
                    d.worktree_event_dirty = false;
                    (gm, we, forced_rehash)
                };
                self.full_catalog_sync_with_retries(
                    watcher_ok,
                    want_content,
                    &scopes,
                    &HashMap::new(),
                    &pre_forced_rehash,
                );
                self.bump_dirty_generations(pre_git_meta_dirty, pre_worktree_event_dirty);
                want_content
            } else {
                struct DrainedDirty {
                    full_rescan: bool,
                    dirty_paths: std::collections::HashSet<PathBuf>,
                    structural_dirty_paths: std::collections::HashSet<PathBuf>,
                    forced_rehash: ForcedRehash,
                    git_meta_dirty: bool,
                    worktree_event_dirty: bool,
                    restart_watcher: bool,
                    due_unreadable_attempts: HashMap<PathBuf, u8>,
                }
                // A concurrent sync may have published a different catalog while
                // we waited. An unreadable rule cannot certify either snapshot.
                let rules_changed = watcher_active && {
                    let current = observed.or_else(probe_rules);
                    current.is_none() || self.state.read().external_rules != current
                };
                let drained = {
                    let mut d = self.lock_dirty_for_sync();
                    let fr = d.full_rescan || rules_changed;
                    let mut dp = std::mem::take(&mut d.dirty_paths);
                    let sp = std::mem::take(&mut d.structural_dirty_paths);
                    let forced_rehash = ForcedRehash {
                        all: std::mem::take(&mut d.force_rehash_all),
                        keys: std::mem::take(&mut d.forced_rehash_paths),
                        after_idle: d.restart_watcher,
                    };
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
                        forced_rehash,
                        git_meta_dirty: gm,
                        worktree_event_dirty: we,
                        restart_watcher: std::mem::take(&mut d.restart_watcher),
                        due_unreadable_attempts: due_attempts,
                    }
                };

                self.bump_dirty_generations(drained.git_meta_dirty, drained.worktree_event_dirty);

                let watcher_restarted =
                    !watcher_active && drained.restart_watcher && self.start_watcher();
                if !watcher_active && drained.restart_watcher && !watcher_restarted {
                    self.dirty.lock().restart_watcher = true;
                }
                let watcher_active = watcher_active || watcher_restarted;
                if !watcher_active || drained.full_rescan || watcher_restarted {
                    // Without an active watcher, fall back to a parallel diff walk on every access.
                    let load = (want_content && !content_partial) || has_content;
                    self.full_catalog_sync_with_retries(
                        watcher_active,
                        load,
                        &scopes,
                        &drained.due_unreadable_attempts,
                        &drained.forced_rehash,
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
                            if self.watcher_root_changed() {
                                self.rescan_replaced_root(load, &scopes);
                            } else {
                                self.full_catalog_sync_with_retries(
                                    true,
                                    load,
                                    &scopes,
                                    &drained.due_unreadable_attempts,
                                    &drained.forced_rehash,
                                );
                            }
                            ran_full = true;
                            updated_content = load;
                        } else {
                            updated_content = has_content;
                        }
                    }

                    if !ran_full
                        && want_content
                        && !self.state.read().is_content_ready_for(requested)
                    {
                        self.populate_content_and_trigrams(&scopes);
                        updated_content = true;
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
        dirty_paths: &std::collections::HashSet<PathBuf>,
    ) -> bool {
        let _sync = self.sync_lock.lock();
        let _in_flight = SyncInFlightGuard::enter(&self.sync_in_flight);
        self.apply_incremental_dirty_paths(dirty_paths)
    }
}

/// Path ordering compares components, so the first key at or after `scope` is
/// sufficient to decide whether any descendant is present.
pub(super) fn overlaps_path(paths: &BTreeSet<PathBuf>, scope: &Path) -> bool {
    use std::ops::Bound::{Included, Unbounded};
    !paths.is_empty()
        && (scope.ancestors().any(|p| paths.contains(p))
            || paths
                .range::<Path, _>((Included(scope), Unbounded))
                .next()
                .is_some_and(|path| path.starts_with(scope)))
}

pub(super) fn symlink_key(rel_posix: &str) -> PathBuf {
    PathBuf::from(rel_posix.to_lowercase())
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

#[cfg(all(test, debug_assertions))]
mod invariant_tests {
    use super::*;

    fn sample_state_with_file() -> RepoState {
        let mut state = RepoState::new(PathBuf::from("d:/repo"), true);
        state.files.push(IndexedFile {
            id: 1,
            rel_posix: "a.rs".to_string(),
            abs_path: PathBuf::from("d:/repo/a.rs"),
            fingerprint: FileFingerprint {
                len: 5,
                mtime_ns: 1,
            },
            stamp: Default::default(),
            stamp_stable_at_read: false,
            version: 1,
            decode_kind: IndexedDecodeKind::Unloaded,
            text: None,
        });
        state.next_file_id = 2;
        state.rebuild_lookups_sorted();
        state
    }

    #[test]
    fn debug_invariants_pass_for_consistent_state() {
        let state = sample_state_with_file();
        state.debug_assert_invariants();
    }

    #[test]
    #[should_panic(expected = "path_to_idx")]
    fn debug_invariants_catch_path_lookup_desync() {
        let mut state = sample_state_with_file();
        state.path_to_idx.clear();
        state.debug_assert_invariants();
    }

    #[test]
    #[should_panic(expected = "content_bytes")]
    fn debug_invariants_catch_content_bytes_drift() {
        let mut state = sample_state_with_file();
        state.content_bytes = 42;
        state.debug_assert_invariants();
    }

    #[test]
    #[should_panic(expected = "content_loaded && content_partial")]
    fn debug_invariants_catch_mutually_exclusive_content_flags() {
        let mut state = sample_state_with_file();
        state.content_loaded = true;
        state.content_partial = true;
        state.debug_assert_invariants();
    }
}
