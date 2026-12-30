//! Persistent MCP workspace engine: OS-watched repository snapshots, trigram index,
//! fingerprint-verified AST cache, and bounded verified-result cache (512 MiB default ceiling).

mod ast_cache;
mod catalog;
mod change_stamp;
mod content_scope;
mod dirty;
mod disk_cache;
pub mod repo;
mod repo_watch;
mod sync;
mod trigram;
mod trigram_hash;
mod watcher_idle;

pub use ast_cache::{
    CachedAstBundle, CachedOutlineEntry, FileAstCache, FileFingerprint, SourceSnapshot,
    SymbolSearchIndex, SymbolSearchRow,
};
pub use catalog::{
    collect_walk_errors, read_snapshot_file, read_stamped_text, read_stamped_text_auto_gb,
    read_stamped_text_canonical, read_stamped_text_checked, walk_snapshot,
};
pub use change_stamp::FileChangeStamp;
pub use content_scope::SearchContentScope;
pub use repo::{
    IndexedDecodeKind, IndexedDir, IndexedFile, RepoHandle, RepoState, cmp_dfs_posix,
    is_agy_transient_file,
};
pub use sync::SyncedCatalog;
pub use trigram::{TrigramIndex, TrigramQueryResult};

use crate::paths::{
    canonicalize_best_effort, find_git_root, normalize_lexical, strip_windows_verbatim,
};
use parking_lot::{Mutex, RwLock};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

/// Default total memory cap across all tracked workspaces + AST cache (512 MiB).
pub const DEFAULT_MAX_ENGINE_BYTES: usize = 512 * 1024 * 1024;
/// Minimum configurable total engine memory cap (16 MiB).
const MIN_MAX_ENGINE_BYTES: usize = 16 * 1024 * 1024;
/// Maximum configurable total engine memory cap (4 GiB on 64-bit, `usize::MAX` clamped on 32-bit).
const MAX_ENGINE_BYTES_U64: u64 = 4 * 1024 * 1024 * 1024;
/// Environment variable overriding [`DEFAULT_MAX_ENGINE_BYTES`] in bytes.
const ENV_MAX_ENGINE_BYTES: &str = "AGYRS_MAX_ENGINE_BYTES";
/// Portion of total memory cap reserved for per-file AST/outline cache (128 MiB).
const AST_CACHE_BUDGET_BYTES: usize = 128 * 1024 * 1024;

pub(crate) fn clamp_max_engine_bytes(raw: u64) -> usize {
    let max_bytes = usize::try_from(MAX_ENGINE_BYTES_U64).unwrap_or(usize::MAX);
    let clamped = usize::try_from(raw).unwrap_or(max_bytes);
    clamped.clamp(MIN_MAX_ENGINE_BYTES, max_bytes)
}

fn resolve_max_engine_bytes() -> usize {
    std::env::vars()
        .find(|(k, _)| k.eq_ignore_ascii_case(ENV_MAX_ENGINE_BYTES))
        .and_then(|(_, v)| v.trim().parse::<u64>().ok())
        .map(clamp_max_engine_bytes)
        .unwrap_or(DEFAULT_MAX_ENGINE_BYTES)
}
/// Maximum cached verified `diff_impact` outputs.
const MAX_DIFF_CACHE_ENTRIES: usize = 32;

struct DiffCacheEntry {
    output: String,
    last_used: u64,
}

#[derive(Default)]
struct DiffImpactCache {
    entries: HashMap<String, DiffCacheEntry>,
    clock: u64,
}

pub(super) struct RepoRegistry {
    max_repo_bytes: usize,
    repos: RwLock<HashMap<PathBuf, Arc<RepoHandle>>>,
    access_clock: AtomicU64,
    watcher_idle_timeout: std::time::Duration,
    watcher_reaper: OnceLock<std::sync::mpsc::Sender<()>>,
}

impl RepoRegistry {
    fn new(max_repo_bytes: usize, watcher_idle_timeout: std::time::Duration) -> Self {
        Self {
            max_repo_bytes,
            repos: RwLock::new(HashMap::new()),
            access_clock: AtomicU64::new(1),
            watcher_idle_timeout,
            watcher_reaper: OnceLock::new(),
        }
    }

    pub(super) fn next_tick(&self) -> u64 {
        self.access_clock.fetch_add(1, Ordering::Relaxed)
    }

    /// Evicts cached content from least-recently-used repos if total tracked memory exceeds budget.
    pub(super) fn enforce_memory_budget(&self, keep_root: &Path) {
        let snapshot: Vec<(PathBuf, Arc<RepoHandle>, usize, bool, u64)> = {
            let repos = self.repos.read();
            repos
                .iter()
                .map(|(k, v)| {
                    let (approx, has_reclaimable) = v.memory_accounting();
                    (
                        k.clone(),
                        Arc::clone(v),
                        approx,
                        has_reclaimable,
                        v.last_access_tick(),
                    )
                })
                .collect()
        };
        let mut total: usize = snapshot.iter().map(|(_, _, b, _, _)| *b).sum();
        if total <= self.max_repo_bytes {
            return;
        }
        let mut victims: Vec<_> = snapshot
            .into_iter()
            .filter(|(root, _, _, has_reclaimable, _)| root != keep_root && *has_reclaimable)
            .collect();
        victims.sort_unstable_by_key(|(_, _, _, _, tick)| *tick);
        for (_, handle, _, _, _) in victims {
            if total <= self.max_repo_bytes {
                break;
            }
            let freed = handle.evict_content_returning_freed();
            total = total.saturating_sub(freed);
        }
    }
}

/// Process-lifetime workspace acceleration engine injected into persistent MCP servers.
///
/// One-shot CLI subcommands leave `ToolRuntimeConfig::workspace_engine = None` so they
/// incur zero watcher or background initialization cost.
pub struct WorkspaceEngine {
    ast_cache: Arc<FileAstCache>,
    registry: Arc<RepoRegistry>,
    diff_cache: Mutex<DiffImpactCache>,
}

impl WorkspaceEngine {
    /// Returns the shared process-lifetime `WorkspaceEngine` instance (512 MiB default ceiling,
    /// overridable via `AGYRS_MAX_ENGINE_BYTES`), initialized lazily on first access by persistent
    /// MCP tool handlers.
    pub fn global() -> &'static Self {
        static ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
        ENGINE.get_or_init(Self::new_default)
    }

    pub fn new_default() -> Self {
        Self::with_max_memory_bytes(resolve_max_engine_bytes())
    }

    fn with_max_memory_bytes(total_max_bytes: usize) -> Self {
        Self::with_watcher_idle_timeout(total_max_bytes, watcher_idle::configured_timeout())
    }

    /// Customize the idle time before releasing an OS directory watcher.
    pub(super) fn with_watcher_idle_timeout(
        total_max_bytes: usize,
        idle_timeout: std::time::Duration,
    ) -> Self {
        let ast_budget = (total_max_bytes / 4).min(AST_CACHE_BUDGET_BYTES);
        let repo_budget = total_max_bytes
            .saturating_sub(ast_budget)
            .max(8 * 1024 * 1024);
        Self {
            ast_cache: Arc::new(FileAstCache::new(ast_budget)),
            registry: Arc::new(RepoRegistry::new(repo_budget, idle_timeout)),
            diff_cache: Mutex::new(DiffImpactCache::default()),
        }
    }

    #[cfg(test)]
    fn with_exact_repo_budget_for_test(repo_budget: usize) -> Self {
        Self {
            ast_cache: Arc::new(FileAstCache::new(1024 * 1024)),
            registry: Arc::new(RepoRegistry::new(
                repo_budget,
                watcher_idle::DEFAULT_TIMEOUT,
            )),
            diff_cache: Mutex::new(DiffImpactCache::default()),
        }
    }

    /// Shared per-file AST & outline cache verified by `(len, mtime_ns)`.
    pub fn ast_cache(&self) -> &FileAstCache {
        &self.ast_cache
    }

    /// Bind one parser to the resident engine. Does no disk I/O or background work.
    pub fn register_snapshot_parser(&self, parser: Arc<dyn crate::AstAnalyzer>) {
        if parser.snapshot_abi().is_some() {
            let _ = self.ast_cache.snapshot_parser.set(parser);
        }
    }

    /// Resolves the canonical workspace root to track for `target_dir`: prefers an already-tracked
    /// ancestor repo or the enclosing git root so subdirectory queries share one live index.
    pub fn resolve_tracked_root(&self, target_dir: &Path) -> PathBuf {
        let lex = crate::paths::normalize_lexical(&crate::paths::strip_windows_verbatim(
            target_dir.to_path_buf(),
        ));
        if let Some(existing) = self.find_tracked_ancestor(&lex)
            && existing.accepts_lexical_ancestor(&lex)
        {
            return existing.root.clone();
        }
        let canon = canonicalize_best_effort(target_dir);
        if let Some(existing) = self.find_tracked_ancestor(&canon) {
            return existing.root.clone();
        }
        if let Some(git_root) = find_git_root(&canon) {
            return canonicalize_best_effort(&git_root);
        }
        canon
    }

    /// Gets or creates the live `RepoHandle` for `dir` (reusing an enclosing tracked repo if any).
    pub fn get_or_create_repo(&self, dir: &Path) -> Arc<RepoHandle> {
        self.get_or_create_repo_at_root(self.resolve_tracked_root(dir))
    }

    /// Pin an explicitly authorized canonical root without walking up to an enclosing Git repo.
    /// A workspace broker calls this before any ordinary lookups on its dedicated engine.
    pub fn get_or_create_repo_at_root(&self, root: PathBuf) -> Arc<RepoHandle> {
        let tick = self.registry.next_tick();

        {
            let repos = self.registry.repos.read();
            if let Some(existing) = repos.get(&root)
                && !existing.is_root_removed()
            {
                existing.touch(tick);
                return Arc::clone(existing);
            }
        }

        let handle = {
            let mut repos = self.registry.repos.write();
            if let Some(existing) = repos.get(&root) {
                if !existing.is_root_removed() {
                    existing.touch(tick);
                    return Arc::clone(existing);
                }
                existing.stop_watcher();
                repos.remove(&root);
            }
            let created = Arc::new(RepoHandle::new(
                root.clone(),
                self.registry.max_repo_bytes,
                Arc::clone(&self.ast_cache),
                tick,
                Some(Arc::downgrade(&self.registry)),
            ));
            repos.insert(root.clone(), Arc::clone(&created));
            created
        };

        if !handle.is_ephemeral() {
            self.registry.start_watcher_reaper();
        }
        self.registry.enforce_memory_budget(&root);
        handle
    }

    /// Synchronously notifies all matching tracked repositories and the AST cache that `paths`
    /// were committed by `apply_edits`.
    pub fn notify_paths_mutated(&self, paths: &[PathBuf]) {
        self.update_mutated_paths(paths, false);
    }

    /// Flush changed paths into already-warm indexes before acknowledging an external write.
    pub fn invalidate_paths(&self, paths: &[PathBuf]) {
        self.update_mutated_paths(paths, true);
    }

    fn update_mutated_paths(&self, paths: &[PathBuf], refresh: bool) {
        if paths.is_empty() {
            return;
        }
        self.diff_cache.lock().entries.clear();
        let lex_paths: Vec<PathBuf> = paths
            .iter()
            .map(|p| normalize_lexical(&strip_windows_verbatim(p.to_path_buf())))
            .collect();
        let canon_paths: Vec<PathBuf> = paths.iter().map(|p| canonicalize_best_effort(p)).collect();
        for p in lex_paths.iter().chain(canon_paths.iter()) {
            self.ast_cache.invalidate_canonical_path(p);
        }

        let matching_repos: Vec<(Arc<RepoHandle>, bool, Vec<PathBuf>)> = {
            let repos = self.registry.repos.read();
            repos
                .iter()
                .filter_map(|(root, handle)| {
                    let mut full_rescan_root = false;
                    let mut hits: Vec<PathBuf> = Vec::new();
                    for (lex, canon) in lex_paths.iter().zip(canon_paths.iter()) {
                        if repo::path_is_under_dir(root, canon)
                            || repo::path_is_under_dir(root, lex)
                        {
                            full_rescan_root = true;
                        } else if repo::path_is_under_dir(canon, root) {
                            hits.push(canon.clone());
                        } else if repo::path_is_under_dir(lex, root) {
                            hits.push(lex.clone());
                        }
                    }
                    if full_rescan_root || !hits.is_empty() {
                        Some((Arc::clone(handle), full_rescan_root, hits))
                    } else {
                        None
                    }
                })
                .collect()
        };

        for (handle, full_rescan_root, hits) in matching_repos {
            if full_rescan_root {
                self.ast_cache.invalidate_root(handle.root());
                handle.mark_full_rescan();
            }
            if !hits.is_empty() {
                handle.apply_write_through_pre_normalized(hits);
            }
            if refresh {
                handle.sync_if_needed(false);
            }
        }
    }

    /// Looks up a verified cached `diff_impact` response by composite freshness key.
    pub fn get_diff_cache(&self, key: &str) -> Option<String> {
        let mut cache = self.diff_cache.lock();
        cache.clock = cache.clock.wrapping_add(1);
        let now = cache.clock;
        let entry = cache.entries.get_mut(key)?;
        entry.last_used = now;
        Some(entry.output.clone())
    }

    /// Stores a verified `diff_impact` response under `key`.
    pub fn put_diff_cache(&self, key: String, output: String) {
        let mut cache = self.diff_cache.lock();
        cache.clock = cache.clock.wrapping_add(1);
        let now = cache.clock;
        cache.entries.insert(
            key,
            DiffCacheEntry {
                output,
                last_used: now,
            },
        );
        if cache.entries.len() > MAX_DIFF_CACHE_ENTRIES
            && let Some(oldest_key) = cache
                .entries
                .iter()
                .min_by_key(|(_, v)| v.last_used)
                .map(|(k, _)| k.clone())
        {
            cache.entries.remove(&oldest_key);
        }
    }

    /// Looks up an already-tracked ancestor repository without creating a new entry.
    pub fn get_tracked_repo(&self, path: &Path) -> Option<Arc<RepoHandle>> {
        let lex = crate::paths::normalize_lexical(&crate::paths::strip_windows_verbatim(
            path.to_path_buf(),
        ));
        if let Some(existing) = self.find_tracked_ancestor(&lex)
            && existing.accepts_lexical_ancestor(&lex)
        {
            existing.touch(self.registry.next_tick());
            return Some(existing);
        }
        let canon = canonicalize_best_effort(path);
        let existing = self.find_tracked_ancestor(&canon)?;
        existing.touch(self.registry.next_tick());
        Some(existing)
    }

    /// Returns an already-tracked ancestor repo, or creates one ONLY when `path` is outside
    /// ephemeral OS temp directories (avoiding catalog allocation for disposable test folders).
    pub fn get_tracked_or_persistent_repo(&self, path: &Path) -> Option<Arc<RepoHandle>> {
        if let Some(existing) = self.get_tracked_repo(path) {
            return Some(existing);
        }
        let root = self.resolve_tracked_root(path);
        if repo::is_ephemeral_temp_dir(&root) {
            return None;
        }
        Some(self.get_or_create_repo(&root))
    }

    /// Hold an access lease and synchronize an existing watched repo before using its caches.
    pub fn sync_tracked_path(&self, path: &Path) -> Option<Arc<RepoHandle>> {
        let lex = crate::paths::normalize_lexical(&crate::paths::strip_windows_verbatim(
            path.to_path_buf(),
        ));
        let repo = self
            .find_tracked_ancestor(&lex)
            .filter(|existing| existing.accepts_lexical_ancestor(&lex))
            .or_else(|| self.find_tracked_ancestor(&canonicalize_best_effort(path)))?;
        if !repo.has_watcher_or_needs_restart() {
            return None;
        }
        repo.touch(self.registry.next_tick());
        repo.sync_if_needed(false);
        Some(repo)
    }

    /// Returns sorted canonical roots of all currently tracked, non-removed repositories.
    pub fn tracked_roots(&self) -> Vec<PathBuf> {
        let repos = self.registry.repos.read();
        let mut roots: Vec<PathBuf> = repos
            .iter()
            .filter(|(_, handle)| !handle.is_root_removed())
            .map(|(root, _)| root.clone())
            .collect();
        roots.sort();
        roots
    }

    fn find_tracked_ancestor(&self, canon: &Path) -> Option<Arc<RepoHandle>> {
        let repos = self.registry.repos.read();
        repos
            .iter()
            .filter(|(root, handle)| {
                !handle.is_root_removed() && repo::path_is_under_dir(canon, root)
            })
            .max_by_key(|(root, _)| root.as_os_str().len())
            .map(|(_, handle)| Arc::clone(handle))
    }
}

#[cfg(test)]
mod tests;
