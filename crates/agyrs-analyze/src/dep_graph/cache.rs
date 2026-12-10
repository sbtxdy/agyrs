//! Incremental per-repository dependency graph backed by `WorkspaceEngine`.
//!
//! Caches `ImportResolver` and per-file resolved edges across calls. Editing a single source
//! file re-parses and re-resolves ONLY that file (<0.5 ms), while manifest/catalog changes
//! rebuild `ImportResolver` and re-resolve from `FileAstCache` with zero Tree-sitter re-parsing.

use super::format::render_dep_graph;
use super::graph::{
    BuiltDependencyGraph, DepGraphView, FullDepGraphSnapshot, ResolvedFileEdges,
    resolve_imports_to_edges,
};
use super::resolve::ImportResolver;
use super::{
    DepDirection, DepGraphOpts, FocusResolveOutcome, MAX_SCAN_FILES, is_dep_graph_source_path,
    resolve_focus_paths,
};
use crate::workspace_io::{is_posix_path_in_dir, read_bounded_text, walk_repo_files};
use agyrs_core::encoding::normalize_crlf_cow;
use agyrs_core::lang::test_base;
use agyrs_core::paths::canonicalize_best_effort;
use agyrs_core::workspace::{FileFingerprint, RepoHandle, WorkspaceEngine};
use agyrs_core::{AstAnalyzer, AstBundleRequest, ImportedModule, ToolOutput};
use parking_lot::Mutex;
use rayon::prelude::*;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

const MAX_SOURCE_FILE_BYTES: u64 = 2 * 1024 * 1024;

struct CachedFileEntry {
    fingerprint: FileFingerprint,
    imports: Arc<[ImportedModule]>,
    edges: ResolvedFileEdges,
}

const MAX_RENDERED_GRAPH_CACHE: usize = 32;

#[derive(Default)]
struct DepGraphCacheState {
    catalog_generation: u64,
    manifest_generation: u64,
    synced_content_generation: u64,
    resolver: Option<Arc<ImportResolver>>,
    /// Per-file extracted & resolved edges keyed by repo-relative POSIX path.
    files: HashMap<String, CachedFileEntry>,
    /// True once all supported files (up to `MAX_SCAN_FILES`) are loaded into the maps below.
    full_graph_built: bool,
    supported_count: usize,
    supported_truncated: bool,
    forward_edges: BTreeMap<String, BTreeSet<String>>,
    cycle_forward_edges: BTreeMap<String, BTreeSet<String>>,
    reverse_edges: BTreeMap<String, BTreeSet<String>>,
    external_edges: BTreeMap<String, BTreeSet<String>>,
    /// Rendered response cache cleared immediately whenever `content_generation` changes.
    rendered_generation: u64,
    rendered_cache: HashMap<String, String>,
}

impl DepGraphCacheState {
    fn remove_file_edges(&mut self, rel: &str) {
        if let Some(old) = self.files.remove(rel) {
            self.forward_edges.remove(rel);
            self.cycle_forward_edges.remove(rel);
            self.external_edges.remove(rel);
            for dst in &old.edges.locals {
                if let Some(rev) = self.reverse_edges.get_mut(dst) {
                    rev.remove(rel);
                    if rev.is_empty() {
                        self.reverse_edges.remove(dst);
                    }
                }
            }
        }
    }

    fn insert_file_edges(&mut self, rel: String, entry: CachedFileEntry) {
        self.remove_file_edges(&rel);
        for dst in &entry.edges.locals {
            self.reverse_edges
                .entry(dst.clone())
                .or_default()
                .insert(rel.clone());
        }
        if !entry.edges.locals.is_empty() {
            self.forward_edges
                .insert(rel.clone(), entry.edges.locals.clone());
        }
        if !entry.edges.cycle_locals.is_empty() {
            self.cycle_forward_edges
                .insert(rel.clone(), entry.edges.cycle_locals.clone());
        }
        if !entry.edges.externals.is_empty() {
            self.external_edges
                .insert(rel.clone(), entry.edges.externals.clone());
        }
        self.files.insert(rel, entry);
    }

    fn apply_recomputed_edges(&mut self, rel: &str, new_edges: ResolvedFileEdges) {
        let changed = self
            .files
            .get(rel)
            .is_some_and(|old| old.edges != new_edges);
        if !changed {
            return;
        }
        if let Some(old) = self.files.get(rel) {
            for dst in &old.edges.locals {
                if let Some(rev) = self.reverse_edges.get_mut(dst) {
                    rev.remove(rel);
                    if rev.is_empty() {
                        self.reverse_edges.remove(dst);
                    }
                }
            }
        }
        if new_edges.locals.is_empty() {
            self.forward_edges.remove(rel);
        } else {
            for dst in &new_edges.locals {
                self.reverse_edges
                    .entry(dst.clone())
                    .or_default()
                    .insert(rel.to_string());
            }
            self.forward_edges
                .insert(rel.to_string(), new_edges.locals.clone());
        }
        if new_edges.cycle_locals.is_empty() {
            self.cycle_forward_edges.remove(rel);
        } else {
            self.cycle_forward_edges
                .insert(rel.to_string(), new_edges.cycle_locals.clone());
        }
        if new_edges.externals.is_empty() {
            self.external_edges.remove(rel);
        } else {
            self.external_edges
                .insert(rel.to_string(), new_edges.externals.clone());
        }
        if let Some(entry) = self.files.get_mut(rel) {
            entry.edges = new_edges;
        }
    }

    fn is_stale_writeback(&self, catalog_gen: u64, manifest_gen: u64, content_gen: u64) -> bool {
        self.catalog_generation != catalog_gen
            || self.manifest_generation != manifest_gen
            || self.synced_content_generation > content_gen
            || self.rendered_generation > content_gen
    }

    fn prepare_render_generation(&mut self, content_gen: u64) -> bool {
        if self.rendered_generation > content_gen || self.synced_content_generation > content_gen {
            return false;
        }
        if self.rendered_generation < content_gen {
            self.rendered_cache.clear();
            self.rendered_generation = content_gen;
        }
        true
    }

    fn store_rendered(
        &mut self,
        render_key: String,
        output: String,
        content_gen: u64,
        catalog_gen: u64,
        manifest_gen: u64,
    ) {
        if self.rendered_generation == content_gen
            && self.synced_content_generation <= content_gen
            && self.catalog_generation == catalog_gen
            && self.manifest_generation == manifest_gen
        {
            if self.rendered_cache.len() >= MAX_RENDERED_GRAPH_CACHE {
                self.rendered_cache.clear();
            }
            self.rendered_cache.insert(render_key, output);
        }
    }
}

/// Thread-safe incremental dependency graph stored inside `RepoHandle::dep_graph_extension`.
pub(crate) struct CachedRepoDepGraph {
    inner: Mutex<DepGraphCacheState>,
}

impl CachedRepoDepGraph {
    pub(crate) fn new() -> Self {
        Self {
            inner: Mutex::new(DepGraphCacheState::default()),
        }
    }

    /// Returns the cached `ImportResolver` when catalog & manifest generations still match
    /// and none of the watched non-default config targets (e.g. `tsconfig.json` `extends`/
    /// `references`) changed on disk.
    pub(crate) fn cached_resolver_if_fresh(
        &self,
        catalog_gen: u64,
        manifest_gen: u64,
    ) -> Option<Arc<ImportResolver>> {
        let resolver = {
            let guard = self.inner.lock();
            if guard.catalog_generation == catalog_gen && guard.manifest_generation == manifest_gen
            {
                guard.resolver.as_ref().map(Arc::clone)
            } else {
                None
            }
        }?;
        if resolver.extra_config_files_stale() {
            None
        } else {
            Some(resolver)
        }
    }
}

struct ExtractTask {
    rel_path: String,
    abs_path: PathBuf,
    fingerprint: FileFingerprint,
    ram_text: Option<Arc<str>>,
}

fn extract_one_cached(
    task: &ExtractTask,
    ast_analyzer: &dyn AstAnalyzer,
    resolver: &ImportResolver,
    engine: &WorkspaceEngine,
) -> (String, Option<CachedFileEntry>) {
    const WANT_IMPORTS: AstBundleRequest = AstBundleRequest {
        symbols: false,
        noise_spans: false,
        imports: true,
    };

    // Fast path: check `FileAstCache` BEFORE reading file bytes from disk.
    // `task.abs_path` comes from `WorkspaceEngine::state.files` and is already canonical.
    let imports_arc: Arc<[ImportedModule]> = if let Some(cached_imports) = engine
        .ast_cache()
        .get_cached_bundle_canonical(&task.abs_path, task.fingerprint, WANT_IMPORTS)
        .and_then(|b| b.imports)
    {
        cached_imports
    } else {
        let raw_text: Option<Cow<'_, str>> = if let Some(ref text) = task.ram_text {
            Some(Cow::Borrowed(text.as_ref()))
        } else if task.fingerprint.len <= MAX_SOURCE_FILE_BYTES {
            read_bounded_text(&task.abs_path, MAX_SOURCE_FILE_BYTES).map(Cow::Owned)
        } else {
            None
        };

        let Some(raw) = raw_text else {
            if task.fingerprint.len <= MAX_SOURCE_FILE_BYTES {
                // Transient disk read failure (e.g. Windows sharing violation): do not cache
                // empty edges under a valid fingerprint.
                return (task.rel_path.clone(), None);
            }
            return (
                task.rel_path.clone(),
                Some(CachedFileEntry {
                    fingerprint: task.fingerprint,
                    imports: Arc::from([]),
                    edges: ResolvedFileEdges::default(),
                }),
            );
        };

        let norm = normalize_crlf_cow(&raw);
        engine
            .ast_cache()
            .get_or_compute_bundle_canonical(
                &task.abs_path,
                task.fingerprint,
                &norm,
                ast_analyzer,
                WANT_IMPORTS,
            )
            .imports
            .unwrap_or_else(|| Arc::from([]))
    };

    let edges = resolve_imports_to_edges(&task.rel_path, &imports_arc, resolver, true);

    (
        task.rel_path.clone(),
        Some(CachedFileEntry {
            fingerprint: task.fingerprint,
            imports: imports_arc,
            edges,
        }),
    )
}

fn extract_dirty_tasks(
    dirty_tasks: &[ExtractTask],
    ast_analyzer: &dyn AstAnalyzer,
    resolver: &ImportResolver,
    engine: &WorkspaceEngine,
) -> Vec<(String, Option<CachedFileEntry>)> {
    if dirty_tasks.is_empty() {
        Vec::new()
    } else if dirty_tasks.len() >= 4 {
        dirty_tasks
            .par_iter()
            .map(|t| extract_one_cached(t, ast_analyzer, resolver, engine))
            .collect()
    } else {
        dirty_tasks
            .iter()
            .map(|t| extract_one_cached(t, ast_analyzer, resolver, engine))
            .collect()
    }
}

pub(super) enum CachedGraphSink<'a> {
    Render,
    Reverse(&'a mut HashSet<String>),
    FullSnapshot(&'a mut Option<FullDepGraphSnapshot>),
}

/// Attempts to serve `dep_graph` via `WorkspaceEngine`'s incremental graph cache.
/// Returns `None` if any edge condition requires falling back to a direct disk walk
/// (e.g. symlinked repo, truncated catalog, explicit focus path outside default catalog,
/// stale concurrent generation, or `opts.root` differing from the tracked repo root).
pub(super) fn try_execute_dep_graph_cached(
    opts: &DepGraphOpts,
    ast_analyzer: &dyn AstAnalyzer,
    engine: &WorkspaceEngine,
) -> Option<ToolOutput> {
    execute_cached(opts, ast_analyzer, engine, CachedGraphSink::Render)
}

pub(super) fn execute_cached(
    opts: &DepGraphOpts,
    ast_analyzer: &dyn AstAnalyzer,
    engine: &WorkspaceEngine,
    sink: CachedGraphSink<'_>,
) -> Option<ToolOutput> {
    let repo: Arc<RepoHandle> = engine.get_or_create_repo(&opts.root);
    if canonicalize_best_effort(&opts.root) != repo.root() {
        return None;
    }
    repo.sync_if_needed(false);

    let state = repo.read_state();
    if !state.initialized || state.has_symlinks || state.catalog_truncated {
        return None;
    }

    // Step 1: Resolve & validate focus paths strictly against disk + live catalog, falling
    // back to a direct disk walk when an explicit hidden/ignored directory has source files.
    let (focus_files, focus_truncated) = if matches!(sink, CachedGraphSink::FullSnapshot(_)) {
        (Vec::new(), false)
    } else {
        let mut found_outside_catalog = false;
        let focus_cap = if matches!(sink, CachedGraphSink::Reverse(_)) {
            MAX_SCAN_FILES
        } else {
            super::MAX_FOCUS_FILES
        };
        match resolve_focus_paths(
            opts,
            ast_analyzer,
            &mut found_outside_catalog,
            focus_cap,
            |_, rel, _| state.path_to_idx.contains_key(rel),
            |outside_catalog, dir_rel, canon| {
                let matches: Vec<String> = state
                    .files
                    .iter()
                    .filter(|f| {
                        is_posix_path_in_dir(&f.rel_posix, dir_rel)
                            && is_dep_graph_source_path(&f.abs_path, ast_analyzer)
                    })
                    .map(|f| f.rel_posix.clone())
                    .collect();
                if matches.is_empty() && !dir_rel.is_empty() {
                    let dir_walk = walk_repo_files(canon, &opts.root, 1, opts.deadline, |p, _| {
                        is_dep_graph_source_path(p, ast_analyzer)
                            && (!opts.exclude_tests || test_base(p).is_none())
                    });
                    if !dir_walk.files.is_empty() || dir_walk.truncated {
                        *outside_catalog = true;
                        return (
                            dir_walk.files.into_iter().map(|wf| wf.rel_path).collect(),
                            dir_walk.truncated,
                        );
                    }
                }
                (matches, false)
            },
        ) {
            FocusResolveOutcome::Ready { files, truncated } => {
                if found_outside_catalog {
                    return None;
                }
                (files, truncated)
            }
            FocusResolveOutcome::Done(out) => {
                if found_outside_catalog && !out.is_error {
                    return None;
                }
                return Some(out);
            }
            FocusResolveOutcome::Fallback => return None,
        }
    };

    // Capture generation snapshot and drop `state` BEFORE acquiring `cache_ext.inner` so
    // `RepoHandle::state` and `DepGraphCacheState::inner` are NEVER held simultaneously
    // (eliminating lock-order inversion with write-preferring `parking_lot::RwLock`).
    let snap_content_gen = state.content_generation;
    let snap_catalog_gen = state.catalog_generation;
    let snap_manifest_gen = state.manifest_generation;
    drop(state);

    let focus_set: HashSet<String> = focus_files.iter().cloned().collect();
    let cache_ext = repo.dep_graph_extension(CachedRepoDepGraph::new);
    let initial_resolver = {
        let cache = cache_ext.inner.lock();
        if cache.catalog_generation > snap_catalog_gen
            || cache.manifest_generation > snap_manifest_gen
            || cache.synced_content_generation > snap_content_gen
            || cache.rendered_generation > snap_content_gen
        {
            return None;
        }
        cache.resolver.as_ref().map(Arc::clone)
    };
    let initial_extra_stale = initial_resolver
        .as_ref()
        .is_some_and(|r| r.extra_config_files_stale());

    let mut cache = cache_ext.inner.lock();

    if cache.catalog_generation > snap_catalog_gen
        || cache.manifest_generation > snap_manifest_gen
        || cache.synced_content_generation > snap_content_gen
        || cache.rendered_generation > snap_content_gen
    {
        return None;
    }

    let extra_configs_stale = match (&initial_resolver, &cache.resolver) {
        (Some(prev), Some(curr)) if Arc::ptr_eq(prev, curr) => initial_extra_stale,
        (_, Some(curr)) => {
            let curr_arc = Arc::clone(curr);
            drop(cache);
            let stale = curr_arc.extra_config_files_stale();
            cache = cache_ext.inner.lock();
            if cache.catalog_generation > snap_catalog_gen
                || cache.manifest_generation > snap_manifest_gen
                || cache.synced_content_generation > snap_content_gen
                || cache.rendered_generation > snap_content_gen
            {
                return None;
            }
            if !cache
                .resolver
                .as_ref()
                .is_some_and(|r| Arc::ptr_eq(r, &curr_arc))
            {
                return None;
            }
            stale
        }
        (_, None) => false,
    };

    // Fast path: if nothing in the repository changed since the last identical query, return
    // the verified rendered output directly (skipping Tarjan SCC and string formatting).
    let render_key = format!(
        "{:?}|{}|{}|{}|{}|{}|{}|{}|{:?}",
        opts.direction,
        opts.depth,
        opts.detect_cycles,
        opts.include_external,
        opts.exclude_tests,
        opts.max_chars,
        opts.max_bytes,
        focus_truncated,
        focus_files,
    );
    if !extra_configs_stale
        && !opts.emit_ui_card
        && matches!(sink, CachedGraphSink::Render)
        && cache.rendered_generation == snap_content_gen
        && cache.catalog_generation == snap_catalog_gen
        && cache.manifest_generation == snap_manifest_gen
        && let Some(cached_out) = cache.rendered_cache.get(&render_key)
    {
        return Some(ToolOutput::ok(cached_out.clone()));
    }
    if !cache.prepare_render_generation(snap_content_gen) {
        return None;
    }

    // Step 2: Incrementally refresh ImportResolver & existing file edges when catalog/manifests change.
    // All disk manifest loads and parallel edge re-resolution happen outside BOTH locks; generations
    // and edges are committed atomically together so concurrent readers never observe half-updated
    // edges paired with advanced generations.
    let need_resolver_rebuild = extra_configs_stale
        || cache.resolver.is_none()
        || cache.catalog_generation != snap_catalog_gen
        || cache.manifest_generation != snap_manifest_gen;

    let cache = if need_resolver_rebuild {
        if cache.catalog_generation > snap_catalog_gen
            || cache.manifest_generation > snap_manifest_gen
        {
            return None;
        }
        let manifest_changed = extra_configs_stale
            || cache.resolver.is_none()
            || cache.manifest_generation != snap_manifest_gen;
        let prev_resolver = cache.resolver.clone();
        drop(cache);

        let known_files: HashSet<String> = {
            let state = repo.read_state();
            if state.catalog_generation != snap_catalog_gen
                || state.manifest_generation != snap_manifest_gen
                || state.content_generation != snap_content_gen
                || state.has_symlinks
                || state.catalog_truncated
            {
                return None;
            }
            state.files.iter().map(|f| f.rel_posix.clone()).collect()
        };

        let new_resolver = if !manifest_changed && let Some(prev) = prev_resolver.as_ref() {
            Arc::new(prev.with_updated_known_files(known_files))
        } else {
            Arc::new(ImportResolver::build(&opts.root, known_files))
        };

        // Snapshot existing cached imports under lock WITHOUT advancing generations yet.
        let reresolve_items: Option<Vec<(String, Arc<[ImportedModule]>)>> = {
            let guard = cache_ext.inner.lock();
            let same_stale_resolver = extra_configs_stale
                && prev_resolver.as_ref().is_some_and(|prev| {
                    guard
                        .resolver
                        .as_ref()
                        .is_some_and(|curr| Arc::ptr_eq(curr, prev))
                });
            if guard.catalog_generation == snap_catalog_gen
                && guard.manifest_generation == snap_manifest_gen
                && guard.resolver.is_some()
                && !same_stale_resolver
            {
                None
            } else if guard.catalog_generation > snap_catalog_gen
                || guard.manifest_generation > snap_manifest_gen
            {
                return None;
            } else {
                Some(
                    guard
                        .files
                        .iter()
                        .filter(|(rel, _)| new_resolver.contains_known_file(rel))
                        .map(|(rel, entry)| (rel.clone(), Arc::clone(&entry.imports)))
                        .collect(),
                )
            }
        };

        if let Some(items) = reresolve_items {
            let recomputed: Vec<(String, Arc<[ImportedModule]>, ResolvedFileEdges)> = if items.len()
                >= 16
            {
                items
                    .into_par_iter()
                    .map(|(rel, imports)| {
                        let edges =
                            resolve_imports_to_edges(&rel, &imports, new_resolver.as_ref(), true);
                        (rel, imports, edges)
                    })
                    .collect()
            } else {
                items
                    .into_iter()
                    .map(|(rel, imports)| {
                        let edges =
                            resolve_imports_to_edges(&rel, &imports, new_resolver.as_ref(), true);
                        (rel, imports, edges)
                    })
                    .collect()
            };

            let mut guard = cache_ext.inner.lock();
            let same_stale_resolver = extra_configs_stale
                && prev_resolver.as_ref().is_some_and(|prev| {
                    guard
                        .resolver
                        .as_ref()
                        .is_some_and(|curr| Arc::ptr_eq(curr, prev))
                });
            if guard.catalog_generation == snap_catalog_gen
                && guard.manifest_generation == snap_manifest_gen
                && guard.resolver.is_some()
                && !same_stale_resolver
            {
                guard
            } else if guard.catalog_generation > snap_catalog_gen
                || guard.manifest_generation > snap_manifest_gen
            {
                return None;
            } else {
                let removed: Vec<String> = guard
                    .files
                    .keys()
                    .filter(|rel| !new_resolver.contains_known_file(rel))
                    .cloned()
                    .collect();
                for rel in removed {
                    guard.remove_file_edges(&rel);
                }
                let mut recomputed_map: HashMap<
                    String,
                    (Arc<[ImportedModule]>, ResolvedFileEdges),
                > = recomputed
                    .into_iter()
                    .map(|(rel, imports, edges)| (rel, (imports, edges)))
                    .collect();
                let current_keys: Vec<String> = guard.files.keys().cloned().collect();
                for rel in current_keys {
                    match recomputed_map.remove(&rel) {
                        Some((snap_imports, new_edges))
                            if guard
                                .files
                                .get(&rel)
                                .is_some_and(|e| Arc::ptr_eq(&e.imports, &snap_imports)) =>
                        {
                            guard.apply_recomputed_edges(&rel, new_edges);
                        }
                        _ => {
                            // File was inserted/updated concurrently while re-resolving; drop
                            // its stale-resolver entry so Step 3 re-extracts with `new_resolver`.
                            guard.remove_file_edges(&rel);
                        }
                    }
                }
                guard.resolver = Some(new_resolver);
                guard.catalog_generation = snap_catalog_gen;
                guard.manifest_generation = snap_manifest_gen;
                guard.full_graph_built = false;
                guard.rendered_cache.clear();
                guard
            }
        } else {
            cache_ext.inner.lock()
        }
    } else {
        cache
    };
    if cache.is_stale_writeback(snap_catalog_gen, snap_manifest_gen, snap_content_gen) {
        return None;
    }

    // Step 3: Incrementally update ONLY dirty or unextracted files required by `opts.direction`.
    // Strict invariant: NEVER hold `state` or `cache` across `rayon::par_iter()`, preventing
    // global-pool work-stealing self-deadlocks when concurrent requests hit the same repository.
    let resolver = Arc::clone(cache.resolver.as_ref()?);
    let mut scan_truncated = false;

    if opts.direction == DepDirection::Deps {
        drop(cache);

        let max_hops = if opts.detect_cycles {
            usize::MAX
        } else {
            opts.depth
        };
        let mut parsed: HashSet<String> = HashSet::new();
        let mut frontier: Vec<String> = focus_files.clone();
        let mut scanned_files = 0usize;

        let mut sub_forward: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut sub_cycle_forward: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut sub_external: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let empty_reverse: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut had_transient_read_error = false;

        for _ in 0..max_hops {
            if frontier.is_empty() {
                break;
            }
            if Instant::now() >= opts.deadline || scanned_files >= MAX_SCAN_FILES {
                scan_truncated = true;
                break;
            }
            let remaining_cap = MAX_SCAN_FILES.saturating_sub(scanned_files);
            let mut batch_rels: Vec<String> = Vec::new();
            let mut candidate_tasks: Vec<ExtractTask> = Vec::new();

            // Read `state` alone, then drop it before touching `cache` (zero lock nesting).
            {
                let state = repo.read_state();
                if state.catalog_generation != snap_catalog_gen
                    || state.manifest_generation != snap_manifest_gen
                    || state.content_generation != snap_content_gen
                {
                    return None;
                }
                for rel in &frontier {
                    if !parsed.insert(rel.clone()) {
                        continue;
                    }
                    let Some(&idx) = state.path_to_idx.get(rel) else {
                        continue;
                    };
                    let f = &state.files[idx];
                    if !is_dep_graph_source_path(&f.abs_path, ast_analyzer) {
                        continue;
                    }
                    if batch_rels.len() >= remaining_cap {
                        scan_truncated = true;
                        break;
                    }
                    batch_rels.push(rel.clone());
                    candidate_tasks.push(ExtractTask {
                        rel_path: f.rel_posix.clone(),
                        abs_path: f.abs_path.clone(),
                        fingerprint: f.fingerprint,
                        ram_text: f.text.clone(),
                    });
                }
            }
            if batch_rels.is_empty() {
                break;
            }

            let dirty_tasks: Vec<ExtractTask> = {
                let cache = cache_ext.inner.lock();
                if cache.catalog_generation != snap_catalog_gen
                    || cache.manifest_generation != snap_manifest_gen
                {
                    return None;
                }
                candidate_tasks
                    .into_iter()
                    .filter(|t| {
                        !cache
                            .files
                            .get(&t.rel_path)
                            .is_some_and(|e| e.fingerprint == t.fingerprint)
                    })
                    .collect()
            };

            let fresh = extract_dirty_tasks(&dirty_tasks, ast_analyzer, resolver.as_ref(), engine);

            scanned_files += batch_rels.len();
            let mut next_frontier = Vec::new();
            {
                let mut cache = cache_ext.inner.lock();
                if cache.is_stale_writeback(snap_catalog_gen, snap_manifest_gen, snap_content_gen) {
                    return None;
                }
                for (rel, maybe_entry) in fresh {
                    if let Some(entry) = maybe_entry {
                        cache.insert_file_edges(rel, entry);
                    } else {
                        had_transient_read_error = true;
                    }
                }
                for rel in batch_rels {
                    if let Some(entry) = cache.files.get(&rel) {
                        for dst in &entry.edges.locals {
                            if !parsed.contains(dst)
                                && (!opts.exclude_tests
                                    || test_base(std::path::Path::new(dst)).is_none())
                            {
                                next_frontier.push(dst.clone());
                            }
                        }
                        if opts.include_external
                            && focus_set.contains(&rel)
                            && !entry.edges.externals.is_empty()
                        {
                            sub_external.insert(rel.clone(), entry.edges.externals.clone());
                        }
                        if opts.detect_cycles && !entry.edges.cycle_locals.is_empty() {
                            sub_cycle_forward.insert(rel.clone(), entry.edges.cycle_locals.clone());
                        }
                        if !entry.edges.locals.is_empty() {
                            sub_forward.insert(rel, entry.edges.locals.clone());
                        }
                    }
                }
            }
            frontier = next_frontier;
        }

        let built = BuiltDependencyGraph {
            forward_edges: sub_forward,
            cycle_forward_edges: sub_cycle_forward,
            reverse_edges: empty_reverse,
            external_edges: sub_external,
            scanned_files,
            scan_truncated,
        };
        let output = render_dep_graph(
            opts,
            &focus_files,
            &focus_set,
            focus_truncated,
            scan_truncated,
            built.as_view(),
        );
        if !scan_truncated && !had_transient_read_error {
            cache_ext.inner.lock().store_rendered(
                render_key,
                output.clone(),
                snap_content_gen,
                snap_catalog_gen,
                snap_manifest_gen,
            );
        }
        let out = ToolOutput::ok(output);
        return Some(super::ui_card::with_optional_dep_graph_ui_card(
            out,
            opts,
            &focus_files,
            &focus_set,
            scan_truncated,
            built.as_view(),
        ));
    }

    let need_full_sync =
        !cache.full_graph_built || cache.synced_content_generation != snap_content_gen;
    let mut had_transient_read_error = false;

    let mut cache = if need_full_sync {
        // Drop `cache` BEFORE reading `repo.read_state()` so locks are never nested.
        drop(cache);

        let (candidates, supported_count, supported_truncated) = {
            let state = repo.read_state();
            if state.catalog_generation != snap_catalog_gen
                || state.manifest_generation != snap_manifest_gen
                || state.content_generation != snap_content_gen
            {
                return None;
            }
            let mut tasks: Vec<ExtractTask> = Vec::new();
            let mut count = 0usize;
            let mut truncated = false;
            for f in &state.files {
                if !is_dep_graph_source_path(&f.abs_path, ast_analyzer) {
                    continue;
                }
                if count >= MAX_SCAN_FILES {
                    truncated = true;
                    break;
                }
                count += 1;
                tasks.push(ExtractTask {
                    rel_path: f.rel_posix.clone(),
                    abs_path: f.abs_path.clone(),
                    fingerprint: f.fingerprint,
                    ram_text: f.text.clone(),
                });
            }
            (tasks, count, truncated)
        };

        let (dirty_tasks, maybe_ready_guard) = {
            let mut guard = cache_ext.inner.lock();
            if guard.is_stale_writeback(snap_catalog_gen, snap_manifest_gen, snap_content_gen) {
                return None;
            }
            let dirty: Vec<ExtractTask> = candidates
                .into_iter()
                .filter(|t| {
                    !guard
                        .files
                        .get(&t.rel_path)
                        .is_some_and(|e| e.fingerprint == t.fingerprint)
                })
                .collect();
            if dirty.is_empty() {
                guard.full_graph_built = true;
                guard.synced_content_generation = snap_content_gen;
                guard.supported_count = supported_count;
                guard.supported_truncated = supported_truncated;
                (dirty, Some(guard))
            } else {
                drop(guard);
                (dirty, None)
            }
        };

        if let Some(guard) = maybe_ready_guard {
            guard
        } else {
            let fresh = extract_dirty_tasks(&dirty_tasks, ast_analyzer, resolver.as_ref(), engine);
            let mut reacquired = cache_ext.inner.lock();
            if reacquired.is_stale_writeback(snap_catalog_gen, snap_manifest_gen, snap_content_gen)
            {
                return None;
            }
            for (rel, maybe_entry) in fresh {
                if let Some(entry) = maybe_entry {
                    reacquired.insert_file_edges(rel, entry);
                } else {
                    had_transient_read_error = true;
                }
            }
            if !had_transient_read_error {
                reacquired.full_graph_built = true;
                reacquired.synced_content_generation = snap_content_gen;
            }
            reacquired.supported_count = supported_count;
            reacquired.supported_truncated = supported_truncated;
            reacquired
        }
    } else {
        cache
    };
    scan_truncated |= cache.supported_truncated;

    match sink {
        CachedGraphSink::Reverse(reached) => {
            super::graph::bfs_collect(&focus_files, &cache.reverse_edges, opts.depth, reached);
            return Some(ToolOutput::ok(""));
        }
        CachedGraphSink::FullSnapshot(slot) => {
            let mut all_files: Vec<String> = cache.files.keys().cloned().collect();
            all_files.sort_unstable();
            *slot = Some(FullDepGraphSnapshot {
                forward_edges: cache.forward_edges.clone(),
                reverse_edges: cache.reverse_edges.clone(),
                all_files,
                scanned_files: cache.supported_count,
                scan_truncated,
            });
            return Some(ToolOutput::ok(""));
        }
        CachedGraphSink::Render => {}
    }

    let view = DepGraphView {
        forward_edges: &cache.forward_edges,
        cycle_forward_edges: &cache.cycle_forward_edges,
        reverse_edges: &cache.reverse_edges,
        external_edges: &cache.external_edges,
        scanned_files: cache.supported_count,
    };

    let output = render_dep_graph(
        opts,
        &focus_files,
        &focus_set,
        focus_truncated,
        scan_truncated,
        view,
    );
    let out = super::ui_card::with_optional_dep_graph_ui_card(
        ToolOutput::ok(output.clone()),
        opts,
        &focus_files,
        &focus_set,
        scan_truncated,
        view,
    );
    if !scan_truncated && !had_transient_read_error {
        cache.store_rendered(
            render_key,
            output,
            snap_content_gen,
            snap_catalog_gen,
            snap_manifest_gen,
        );
    }
    Some(out)
}

#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct CachedGraphEdgeKeys {
    pub files: BTreeSet<String>,
    pub forward_edges: BTreeMap<String, BTreeSet<String>>,
    pub cycle_forward_edges: BTreeMap<String, BTreeSet<String>>,
    pub reverse_edges: BTreeMap<String, BTreeSet<String>>,
    pub external_edges: BTreeMap<String, BTreeSet<String>>,
    pub rendered_cache_len: usize,
}

#[cfg(test)]
impl CachedRepoDepGraph {
    pub(crate) fn debug_edge_keys(&self) -> CachedGraphEdgeKeys {
        let st = self.inner.lock();
        CachedGraphEdgeKeys {
            files: st.files.keys().cloned().collect(),
            forward_edges: st.forward_edges.clone(),
            cycle_forward_edges: st.cycle_forward_edges.clone(),
            reverse_edges: st.reverse_edges.clone(),
            external_edges: st.external_edges.clone(),
            rendered_cache_len: st.rendered_cache.len(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agyrs_core::{ImportedModule, OutlineSymbol};
    use std::fs;
    use std::path::Path;
    use std::time::Duration;

    struct DummyImportAnalyzer;

    impl AstAnalyzer for DummyImportAnalyzer {
        fn is_supported_path(&self, path: &Path) -> bool {
            path.extension().and_then(|e| e.to_str()) == Some("ts")
        }
        fn extract_symbols(&self, _path: &Path, _lines: &[&str]) -> Vec<OutlineSymbol> {
            Vec::new()
        }
        fn extract_imports(&self, _path: &Path, source: &str) -> Vec<ImportedModule> {
            source
                .lines()
                .enumerate()
                .filter_map(|(i, line)| {
                    let rest = line.strip_prefix("import '")?.strip_suffix("';")?;
                    Some(ImportedModule {
                        specifier: rest.to_string(),
                        line: i + 1,
                        end_line: i + 1,
                        kind: "import".to_string(),
                        is_reexport: false,
                    })
                })
                .collect()
        }
    }

    #[test]
    fn concurrent_dep_graph_cached_on_global_rayon_pool_never_deadlocks() {
        let root = std::env::temp_dir().join(format!(
            "agy-depgraph-rayon-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&root).unwrap();
        for i in 0..12 {
            let next = (i + 1) % 12;
            fs::write(
                root.join(format!("m{i}.ts")),
                format!("import './m{next}';\nexport const v{i} = {i};\n"),
            )
            .unwrap();
        }
        let canon_root = canonicalize_best_effort(&root);
        let engine = WorkspaceEngine::new_default();
        let analyzer = DummyImportAnalyzer;

        // Hammer the same RepoHandle concurrently from inside the global Rayon pool
        // with mixed `Deps` and `Both` requests to verify zero lock/work-stealing deadlock.
        let results: Vec<ToolOutput> = (0..12)
            .into_par_iter()
            .map(|i| {
                let opts = DepGraphOpts {
                    root: canon_root.clone(),
                    input_cwd: canon_root.clone(),
                    raw_paths: vec![format!("m{}.ts", i % 4)],
                    direction: if i % 2 == 0 {
                        DepDirection::Deps
                    } else {
                        DepDirection::Both
                    },
                    depth: 2,
                    detect_cycles: true,
                    include_external: false,
                    exclude_tests: false,
                    max_chars: 9000,
                    max_bytes: 9800,
                    deadline: Instant::now() + Duration::from_secs(10),
                    emit_ui_card: false,
                };
                try_execute_dep_graph_cached(&opts, &analyzer, &engine)
                    .expect("cached dep_graph should succeed")
            })
            .collect();

        assert_eq!(results.len(), 12);
        for out in results {
            assert!(!out.is_error, "unexpected error: {}", out.text);
            assert!(out.text.contains("Focus Nodes"));
        }
        let _ = fs::remove_dir_all(&root);
    }

    struct StagedImportAnalyzer {
        pause_on_marker: String,
        paused_once: std::sync::atomic::AtomicBool,
        entered_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
        resume_rx: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    }

    impl StagedImportAnalyzer {
        fn new(
            pause_on_marker: &str,
            entered_tx: std::sync::mpsc::Sender<()>,
            resume_rx: std::sync::mpsc::Receiver<()>,
        ) -> Self {
            Self {
                pause_on_marker: pause_on_marker.to_string(),
                paused_once: std::sync::atomic::AtomicBool::new(false),
                entered_tx: Mutex::new(Some(entered_tx)),
                resume_rx: Mutex::new(Some(resume_rx)),
            }
        }
    }

    impl AstAnalyzer for StagedImportAnalyzer {
        fn is_supported_path(&self, path: &Path) -> bool {
            path.extension().and_then(|e| e.to_str()) == Some("ts")
        }
        fn extract_symbols(&self, _path: &Path, _lines: &[&str]) -> Vec<OutlineSymbol> {
            Vec::new()
        }
        fn extract_imports(&self, _path: &Path, source: &str) -> Vec<ImportedModule> {
            if source.contains(&self.pause_on_marker)
                && !self
                    .paused_once
                    .swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                if let Some(tx) = self.entered_tx.lock().take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = self.resume_rx.lock().take() {
                    let _ = rx.recv_timeout(Duration::from_secs(5));
                }
            }
            DummyImportAnalyzer.extract_imports(_path, source)
        }
    }

    fn make_dep_opts(canon_root: &Path, raw_path: &str, direction: DepDirection) -> DepGraphOpts {
        DepGraphOpts {
            root: canon_root.to_path_buf(),
            input_cwd: canon_root.to_path_buf(),
            raw_paths: vec![raw_path.to_string()],
            direction,
            depth: 2,
            detect_cycles: true,
            include_external: false,
            exclude_tests: false,
            max_chars: 9000,
            max_bytes: 9800,
            deadline: Instant::now() + Duration::from_secs(10),
            emit_ui_card: false,
        }
    }

    fn make_staged_fixture(tag: &str) -> (PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "agy-depgraph-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("a.ts"), "import './b';\n").unwrap();
        fs::write(root.join("b.ts"), "export const b = 1;\n").unwrap();
        fs::write(root.join("c.ts"), "export const c = 2;\n").unwrap();
        let canon = canonicalize_best_effort(&root);
        (root, canon)
    }

    #[test]
    fn both_and_rdeps_stale_writeback_aborts_when_content_or_rendered_generation_advances() {
        // Case 1 (`Both`): newer `Both` commits `c.ts` and bumps `synced_content_generation`.
        let (root_both, canon_both) = make_staged_fixture("stale-both");
        let engine_both = Arc::new(WorkspaceEngine::new_default());
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        let analyzer_both = Arc::new(StagedImportAnalyzer::new("./b", entered_tx, resume_rx));

        let stale_both = {
            let (root, engine, analyzer) = (
                canon_both.clone(),
                Arc::clone(&engine_both),
                Arc::clone(&analyzer_both),
            );
            std::thread::spawn(move || {
                try_execute_dep_graph_cached(
                    &make_dep_opts(&root, "a.ts", DepDirection::Both),
                    analyzer.as_ref(),
                    engine.as_ref(),
                )
            })
        };
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("stale Both should pause during extraction");

        fs::write(root_both.join("a.ts"), "import './c';\n// gen-2\n").unwrap();
        let fresh = try_execute_dep_graph_cached(
            &make_dep_opts(&canon_both, "a.ts", DepDirection::Both),
            analyzer_both.as_ref(),
            engine_both.as_ref(),
        )
        .expect("fresh Both should populate cache");
        assert!(
            !fresh.is_error && fresh.text.contains("c.ts") && !fresh.text.contains("b.ts"),
            "{}",
            fresh.text
        );

        let repo_both = engine_both.get_or_create_repo(&canon_both);
        let expected_gen = repo_both.read_state().content_generation;
        let cache_ext_both = repo_both.dep_graph_extension(CachedRepoDepGraph::new);
        assert_eq!(
            cache_ext_both.inner.lock().synced_content_generation,
            expected_gen
        );

        resume_tx.send(()).expect("resume stale Both");
        assert!(
            stale_both.join().expect("join stale Both").is_none(),
            "stale Both must abort when synced_content_generation advanced"
        );
        {
            let st = cache_ext_both.inner.lock();
            assert_eq!(st.synced_content_generation, expected_gen);
            assert!(
                st.forward_edges
                    .get("a.ts")
                    .is_some_and(|s| s.contains("c.ts") && !s.contains("b.ts"))
            );
            assert!(
                st.reverse_edges
                    .get("c.ts")
                    .is_some_and(|r| r.contains("a.ts"))
            );
            assert!(!st.reverse_edges.contains_key("b.ts"));
        }
        let _ = fs::remove_dir_all(&root_both);

        // Case 2 (`Rdeps`): newer `Deps` advances `rendered_generation` while `synced_content_generation == 0`.
        let (root_rdeps, canon_rdeps) = make_staged_fixture("stale-rdeps");
        let engine_rdeps = Arc::new(WorkspaceEngine::new_default());
        let (entered_tx2, entered_rx2) = std::sync::mpsc::channel();
        let (resume_tx2, resume_rx2) = std::sync::mpsc::channel();
        let analyzer_rdeps = Arc::new(StagedImportAnalyzer::new("./b", entered_tx2, resume_rx2));

        let stale_rdeps = {
            let (root, engine, analyzer) = (
                canon_rdeps.clone(),
                Arc::clone(&engine_rdeps),
                Arc::clone(&analyzer_rdeps),
            );
            std::thread::spawn(move || {
                try_execute_dep_graph_cached(
                    &make_dep_opts(&root, "b.ts", DepDirection::Rdeps),
                    analyzer.as_ref(),
                    engine.as_ref(),
                )
            })
        };
        entered_rx2
            .recv_timeout(Duration::from_secs(5))
            .expect("stale Rdeps should pause during extraction");

        fs::write(root_rdeps.join("a.ts"), "import './c';\n// gen-2 deps\n").unwrap();
        let fresh_deps = try_execute_dep_graph_cached(
            &make_dep_opts(&canon_rdeps, "a.ts", DepDirection::Deps),
            analyzer_rdeps.as_ref(),
            engine_rdeps.as_ref(),
        )
        .expect("fresh Deps should advance rendered_generation");
        assert!(
            !fresh_deps.is_error && fresh_deps.text.contains("c.ts"),
            "{}",
            fresh_deps.text
        );

        let repo_rdeps = engine_rdeps.get_or_create_repo(&canon_rdeps);
        let expected_rendered = repo_rdeps.read_state().content_generation;
        let cache_ext_rdeps = repo_rdeps.dep_graph_extension(CachedRepoDepGraph::new);
        {
            let st = cache_ext_rdeps.inner.lock();
            assert_eq!(st.rendered_generation, expected_rendered);
            assert_eq!(st.synced_content_generation, 0);
        }

        resume_tx2.send(()).expect("resume stale Rdeps");
        assert!(
            stale_rdeps.join().expect("join stale Rdeps").is_none(),
            "stale Rdeps must abort when rendered_generation advanced"
        );
        {
            let st = cache_ext_rdeps.inner.lock();
            assert!(!st.full_graph_built);
            assert_eq!(st.synced_content_generation, 0);
            assert!(
                st.forward_edges
                    .get("a.ts")
                    .is_some_and(|s| s.contains("c.ts") && !s.contains("b.ts"))
            );
        }
        let _ = fs::remove_dir_all(&root_rdeps);
    }

    #[test]
    fn rendered_generation_never_regresses_or_overwrites_newer_cache_on_out_of_order_deps() {
        let mut st = DepGraphCacheState {
            catalog_generation: 1,
            manifest_generation: 1,
            ..DepGraphCacheState::default()
        };
        assert!(st.prepare_render_generation(2));
        st.store_rendered("k".to_string(), "gen-2-output".to_string(), 2, 1, 1);

        assert!(!st.prepare_render_generation(1));
        assert_eq!(st.rendered_generation, 2);
        st.store_rendered("k".to_string(), "stale-gen-1-output".to_string(), 1, 1, 1);
        assert_eq!(
            st.rendered_cache.get("k").map(String::as_str),
            Some("gen-2-output")
        );

        // Concurrent staged `Deps` race: stale gen-1 pauses while gen-2 finishes and caches `c.ts`.
        let (root, canon) = make_staged_fixture("stale-deps-rendered-gen");
        let engine = Arc::new(WorkspaceEngine::new_default());
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        let analyzer = Arc::new(StagedImportAnalyzer::new("./b", entered_tx, resume_rx));

        let stale_deps = {
            let (root, engine, analyzer) =
                (canon.clone(), Arc::clone(&engine), Arc::clone(&analyzer));
            std::thread::spawn(move || {
                try_execute_dep_graph_cached(
                    &make_dep_opts(&root, "a.ts", DepDirection::Deps),
                    analyzer.as_ref(),
                    engine.as_ref(),
                )
            })
        };
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("stale Deps should pause during extraction");

        fs::write(root.join("a.ts"), "import './c';\n// gen-2\n").unwrap();
        let fresh_deps = try_execute_dep_graph_cached(
            &make_dep_opts(&canon, "a.ts", DepDirection::Deps),
            analyzer.as_ref(),
            engine.as_ref(),
        )
        .expect("fresh Deps should populate gen-2 cache");
        assert!(
            !fresh_deps.is_error
                && fresh_deps.text.contains("c.ts")
                && !fresh_deps.text.contains("b.ts"),
            "{}",
            fresh_deps.text
        );

        let repo = engine.get_or_create_repo(&canon);
        let expected_rendered = repo.read_state().content_generation;
        let cache_ext = repo.dep_graph_extension(CachedRepoDepGraph::new);
        assert_eq!(
            cache_ext.inner.lock().rendered_generation,
            expected_rendered
        );

        resume_tx.send(()).expect("resume stale Deps");
        assert!(
            stale_deps.join().expect("join stale Deps").is_none(),
            "stale Deps must abort without regressing rendered_generation or overwriting cache"
        );
        {
            let guard = cache_ext.inner.lock();
            assert_eq!(guard.rendered_generation, expected_rendered);
            assert!(
                guard
                    .rendered_cache
                    .values()
                    .any(|out| out.contains("c.ts") && !out.contains("b.ts"))
            );
        }

        let hit = try_execute_dep_graph_cached(
            &make_dep_opts(&canon, "a.ts", DepDirection::Deps),
            analyzer.as_ref(),
            engine.as_ref(),
        )
        .expect("subsequent Deps call should hit gen-2 rendered_cache");
        assert!(
            hit.text.contains("c.ts") && !hit.text.contains("b.ts"),
            "{}",
            hit.text
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cached_dep_graph_handles_explicit_hidden_and_empty_directories() {
        let root = std::env::temp_dir().join(format!(
            "agy-depgraph-hidden-dir-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join(".hidden")).unwrap();
        fs::create_dir_all(root.join("empty_sub")).unwrap();
        fs::write(root.join("src/index.ts"), "export const ok = true;\n").unwrap();
        fs::write(root.join(".hidden/mod_a.ts"), "import './mod_b';\n").unwrap();
        fs::write(root.join(".hidden/mod_b.ts"), "export const b = 1;\n").unwrap();
        fs::write(root.join("empty_sub/notes.txt"), "not a source file\n").unwrap();

        let canon = canonicalize_best_effort(&root);
        let engine = WorkspaceEngine::new_default();
        let analyzer = DummyImportAnalyzer;

        let warm = try_execute_dep_graph_cached(
            &make_dep_opts(&canon, "src/index.ts", DepDirection::Both),
            &analyzer,
            &engine,
        )
        .expect("cataloged file should be served from cache");
        assert!(!warm.is_error);

        // Tracked normal directory must stay on the cached path (not trigger disk fallback).
        let tracked_dir = try_execute_dep_graph_cached(
            &make_dep_opts(&canon, "src", DepDirection::Both),
            &analyzer,
            &engine,
        )
        .expect("tracked normal directory should be served from cache");
        assert!(!tracked_dir.is_error && tracked_dir.text.contains("src/index.ts"));

        // Hidden directory with a single source file (non-truncated dir_walk) must still fall back.
        fs::create_dir_all(root.join(".single_hidden")).unwrap();
        fs::write(
            root.join(".single_hidden/only.ts"),
            "export const one = 1;\n",
        )
        .unwrap();
        assert!(
            try_execute_dep_graph_cached(
                &make_dep_opts(&canon, ".single_hidden", DepDirection::Both),
                &analyzer,
                &engine,
            )
            .is_none(),
            "single-file hidden directory must fall back to sync disk walk even without truncation"
        );

        // Explicit hidden directory must not falsely report "No supported source files found";
        // returning None triggers `execute_dep_graph_sync` fallback matching uncached behavior.
        let hidden_opts = make_dep_opts(&canon, ".hidden", DepDirection::Both);
        assert!(
            try_execute_dep_graph_cached(&hidden_opts, &analyzer, &engine).is_none(),
            "explicit hidden directory containing source files must fall back to sync disk walk"
        );
        let fallback_out = super::super::execute_dep_graph_sync(hidden_opts, Arc::new(analyzer));
        assert!(
            !fallback_out.is_error
                && fallback_out.text.contains(".hidden/mod_a.ts")
                && fallback_out.text.contains(".hidden/mod_b.ts"),
            "expected hidden directory dependency graph, got:\n{}",
            fallback_out.text
        );

        let empty_out = try_execute_dep_graph_cached(
            &make_dep_opts(&canon, "empty_sub", DepDirection::Both),
            &DummyImportAnalyzer,
            &engine,
        )
        .expect("empty/non-AST directory should return fast ok message");
        assert!(
            empty_out
                .text
                .contains("No supported source files found under the provided path(s)."),
            "{}",
            empty_out.text
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn is_stale_writeback_checks_every_generation_boundary() {
        let st = DepGraphCacheState {
            catalog_generation: 10,
            manifest_generation: 20,
            synced_content_generation: 30,
            rendered_generation: 35,
            ..DepGraphCacheState::default()
        };

        assert!(!st.is_stale_writeback(10, 20, 35));
        assert!(!st.is_stale_writeback(10, 20, 40));

        // Each independent generation check triggers staleness on mismatch or regression.
        assert!(st.is_stale_writeback(9, 20, 40));
        assert!(st.is_stale_writeback(11, 20, 40));
        assert!(st.is_stale_writeback(10, 19, 40));
        assert!(st.is_stale_writeback(10, 21, 40));
        assert!(st.is_stale_writeback(10, 20, 34));

        let synced_higher = DepGraphCacheState {
            catalog_generation: 10,
            manifest_generation: 20,
            synced_content_generation: 31,
            rendered_generation: 25,
            ..DepGraphCacheState::default()
        };
        assert!(!synced_higher.is_stale_writeback(10, 20, 31));
        assert!(synced_higher.is_stale_writeback(10, 20, 30));
    }

    #[test]
    fn prepare_render_generation_and_store_rendered_cover_all_guards() {
        let mut st = DepGraphCacheState {
            catalog_generation: 2,
            manifest_generation: 3,
            synced_content_generation: 5,
            rendered_generation: 4,
            ..DepGraphCacheState::default()
        };
        st.rendered_cache.insert("k".into(), "old".into());

        // `synced_content_generation > content_gen` rejects without wiping cache or bumping gen.
        assert!(!st.prepare_render_generation(4));
        assert_eq!(st.rendered_generation, 4);
        assert_eq!(st.rendered_cache.get("k").map(String::as_str), Some("old"));

        // Advancing past both generations clears stale rendered_cache and updates rendered_generation.
        assert!(st.prepare_render_generation(5));
        assert_eq!(st.rendered_generation, 5);
        assert!(st.rendered_cache.is_empty());

        // Same generation succeeds and preserves existing rendered_cache entries.
        st.store_rendered("k".into(), "gen5".into(), 5, 2, 3);
        assert_eq!(st.rendered_cache.get("k").map(String::as_str), Some("gen5"));
        assert!(st.prepare_render_generation(5));
        assert_eq!(st.rendered_cache.get("k").map(String::as_str), Some("gen5"));

        // Mismatched generation fields in `store_rendered` must drop stale outputs.
        st.store_rendered("bad_cat".into(), "x".into(), 5, 1, 3);
        st.store_rendered("bad_man".into(), "x".into(), 5, 2, 4);
        st.store_rendered("bad_gen".into(), "x".into(), 6, 2, 3);
        assert_eq!(st.rendered_cache.len(), 1);

        // `rendered_generation > content_gen` rejects cleanly.
        assert!(!st.prepare_render_generation(4));
        assert_eq!(st.rendered_generation, 5);

        // Filling up to MAX_RENDERED_GRAPH_CACHE keeps entries; exceeding clears before inserting.
        for i in 0..(MAX_RENDERED_GRAPH_CACHE - 1) {
            st.store_rendered(format!("fill_{i}"), format!("v_{i}"), 5, 2, 3);
        }
        assert_eq!(st.rendered_cache.len(), MAX_RENDERED_GRAPH_CACHE);
        st.store_rendered("overflow".into(), "v_over".into(), 5, 2, 3);
        assert_eq!(st.rendered_cache.len(), 1);
    }

    #[test]
    fn cached_resolver_if_fresh_checks_both_catalog_and_manifest_generations() {
        let (root, canon) = make_staged_fixture("resolver-fresh-gens");
        let engine = WorkspaceEngine::new_default();
        let analyzer = DummyImportAnalyzer;
        let out = try_execute_dep_graph_cached(
            &make_dep_opts(&canon, "a.ts", DepDirection::Deps),
            &analyzer,
            &engine,
        )
        .expect("cached dep graph");
        assert!(!out.is_error, "{}", out.text);

        let repo = engine.get_or_create_repo(&canon);
        let state = repo.read_state();
        let (cat, man) = (state.catalog_generation, state.manifest_generation);
        drop(state);

        let cache_ext = repo.dep_graph_extension(CachedRepoDepGraph::new);
        assert!(cache_ext.cached_resolver_if_fresh(cat, man).is_some());
        assert!(cache_ext.cached_resolver_if_fresh(cat + 1, man).is_none());
        assert!(cache_ext.cached_resolver_if_fresh(cat, man + 1).is_none());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn remove_file_edges_and_apply_recomputed_edges_maintain_all_edge_maps() {
        let mut st = DepGraphCacheState::default();
        let entry_a = CachedFileEntry {
            fingerprint: FileFingerprint {
                len: 10,
                mtime_ns: 1,
            },
            imports: Arc::from([]),
            edges: ResolvedFileEdges {
                locals: BTreeSet::from(["b.ts".to_string()]),
                cycle_locals: BTreeSet::from(["b.ts".to_string()]),
                externals: BTreeSet::from(["pkg-a".to_string()]),
            },
        };
        let entry_c = CachedFileEntry {
            fingerprint: FileFingerprint {
                len: 12,
                mtime_ns: 2,
            },
            imports: Arc::from([]),
            edges: ResolvedFileEdges {
                locals: BTreeSet::from(["b.ts".to_string()]),
                cycle_locals: BTreeSet::new(),
                externals: BTreeSet::new(),
            },
        };
        st.insert_file_edges("a.ts".to_string(), entry_a);
        st.insert_file_edges("c.ts".to_string(), entry_c);
        assert_eq!(
            st.reverse_edges.get("b.ts").map(|s| s.len()),
            Some(2),
            "both a.ts and c.ts should appear in b.ts reverse_edges"
        );

        // Unchanged recomputation is a clean no-op.
        st.apply_recomputed_edges(
            "a.ts",
            ResolvedFileEdges {
                locals: BTreeSet::from(["b.ts".to_string()]),
                cycle_locals: BTreeSet::from(["b.ts".to_string()]),
                externals: BTreeSet::from(["pkg-a".to_string()]),
            },
        );
        assert!(st.forward_edges.contains_key("a.ts"));

        // Clearing edges via `apply_recomputed_edges` removes empty map entries & prunes reverse_edges.
        st.apply_recomputed_edges("a.ts", ResolvedFileEdges::default());
        assert!(!st.forward_edges.contains_key("a.ts"));
        assert!(!st.cycle_forward_edges.contains_key("a.ts"));
        assert!(!st.external_edges.contains_key("a.ts"));
        assert_eq!(
            st.reverse_edges.get("b.ts"),
            Some(&BTreeSet::from(["c.ts".to_string()]))
        );

        // Removing the remaining importer deletes the empty `reverse_edges["b.ts"]` bucket too.
        st.remove_file_edges("c.ts");
        assert!(!st.files.contains_key("c.ts"));
        assert!(!st.forward_edges.contains_key("c.ts"));
        assert!(!st.reverse_edges.contains_key("b.ts"));
    }
}
