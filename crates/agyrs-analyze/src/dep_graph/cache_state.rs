//! Cached dependency-graph state, manifest/disk freshness probes, and per-file AST extraction.

use super::graph::{
    DepGraphView, FullDepGraphSnapshot, ResolvedFileEdges, indirect_ts_edges,
    resolve_imports_to_edges,
};
use super::resolve::ImportResolver;
use agyrs_core::encoding::normalize_crlf_cow;
use agyrs_core::workspace::{
    FileChangeStamp, FileFingerprint, IndexedFile, RepoHandle, RepoState, WorkspaceEngine,
    read_stamped_text_auto_gb,
};
use agyrs_core::{AstAnalyzer, AstBundleRequest, ImportedModule};
use parking_lot::{Mutex, MutexGuard};
use rayon::prelude::*;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::graph::MAX_SOURCE_FILE_BYTES;
pub(super) const MAX_RENDERED_GRAPH_CACHE: usize = 32;
const ROOT_MANIFEST_PROBES: &[&str] = &[
    "Cargo.toml",
    "package.json",
    "pnpm-workspace.yaml",
    "go.mod",
    "tsconfig.json",
    "jsconfig.json",
];

pub(crate) type ManifestFingerprints = Arc<[(PathBuf, Option<(FileFingerprint, FileChangeStamp)>)]>;

#[derive(PartialEq, Eq)]
pub(super) struct CachedFileEntry {
    pub(super) fingerprint: FileFingerprint,
    pub(super) stamp: FileChangeStamp,
    pub(super) catalog_version: u64,
    pub(super) imports: Arc<[ImportedModule]>,
    pub(super) edges: Arc<ResolvedFileEdges>,
}

impl CachedFileEntry {
    pub(super) fn matches_live(
        &self,
        live_fp: FileFingerprint,
        live_stamp: FileChangeStamp,
        catalog_version: u64,
    ) -> bool {
        self.fingerprint == live_fp
            && self.stamp == live_stamp
            && self.catalog_version == catalog_version
    }

    pub(super) fn matches_task(&self, task: &ExtractTask) -> bool {
        self.fingerprint == task.fingerprint
            && self.catalog_version == task.catalog_version
            && (self.stamp == FileChangeStamp::default()
                || task.stamp == FileChangeStamp::default()
                || self.stamp == task.stamp)
    }
}

pub(crate) fn is_dep_graph_manifest_rel(rel_posix: &str) -> bool {
    let file_name = rel_posix.rsplit('/').next().unwrap_or(rel_posix);
    matches!(
        file_name,
        "Cargo.toml" | "package.json" | "pnpm-workspace.yaml" | "go.mod"
    ) || (file_name.ends_with(".json")
        && (file_name.starts_with("tsconfig") || file_name.starts_with("jsconfig")))
}

pub(crate) fn snapshot_manifest_fingerprints(
    root: &Path,
    manifest_paths: &[PathBuf],
) -> ManifestFingerprints {
    let cap = manifest_paths.len() + ROOT_MANIFEST_PROBES.len();
    let mut seen: HashSet<PathBuf> = HashSet::with_capacity(cap);
    let mut out: Vec<(PathBuf, Option<(FileFingerprint, FileChangeStamp)>)> =
        Vec::with_capacity(cap);
    for path in ROOT_MANIFEST_PROBES
        .iter()
        .map(|name| root.join(name))
        .chain(manifest_paths.iter().cloned())
    {
        if seen.insert(path.clone()) {
            let state = FileChangeStamp::probe_regular_file(&path);
            out.push((path, state));
        }
    }
    Arc::from(out)
}

pub(crate) fn are_manifest_fingerprints_stale(
    fps: &[(PathBuf, Option<(FileFingerprint, FileChangeStamp)>)],
) -> bool {
    fps.iter()
        .any(|(path, expected)| FileChangeStamp::probe_regular_file(path) != *expected)
}

pub(super) fn resolver_inputs_stale(
    resolver: &ImportResolver,
    manifests: Option<&ManifestFingerprints>,
    verify_live_disk: bool,
) -> bool {
    resolver.extra_config_files_stale()
        || (verify_live_disk && manifests.is_none_or(|fps| are_manifest_fingerprints_stale(fps)))
}

pub(super) fn probe_live_states(
    candidates: Vec<ExtractTask>,
) -> Vec<(ExtractTask, Option<(FileFingerprint, FileChangeStamp)>)> {
    if candidates.len() >= 64 {
        // Limit concurrent metadata queries on wide pools. Rayon bisects indexed
        // iterators, so a quarter-batch minimum allows at most four chunks.
        // Smaller pools benefit from finer-grained work stealing.
        const MAX_PROBE_CHUNKS: usize = 4;
        let min_len = if rayon::current_num_threads() > MAX_PROBE_CHUNKS {
            candidates.len() / MAX_PROBE_CHUNKS
        } else {
            1
        };
        candidates
            .into_par_iter()
            .with_min_len(min_len)
            .map(|task| {
                let live = FileChangeStamp::probe_regular_file(&task.abs_path);
                (task, live)
            })
            .collect()
    } else {
        candidates
            .into_iter()
            .map(|task| {
                let live = FileChangeStamp::probe_regular_file(&task.abs_path);
                (task, live)
            })
            .collect()
    }
}

pub(super) enum ExtractedOutcome {
    Entry(CachedFileEntry),
    Deleted,
    TransientError,
}

/// Render-only maps travel with the same version of the full graph. Keeping them
/// separate lets pack retain only the edges it reads.
#[derive(Clone, Default)]
pub(super) struct RenderEdges {
    pub(super) cycle_forward_edges: BTreeMap<String, BTreeSet<String>>,
    pub(super) external_edges: BTreeMap<String, BTreeSet<String>>,
}

impl RenderEdges {
    pub(super) fn view<'a>(&'a self, graph: &'a FullDepGraphSnapshot) -> DepGraphView<'a> {
        DepGraphView {
            projects: &graph.projects,
            forward_edges: &graph.forward_edges,
            reverse_edges: &graph.reverse_edges,
            cycle_forward_edges: &self.cycle_forward_edges,
            external_edges: &self.external_edges,
            scanned_files: graph.scanned_files,
        }
    }
}

type SourceRevision = (u64, FileChangeStamp);

/// Indexed file IDs and their handle-verified revisions for one reverse scan.
/// A missing entry requires a live check, including on disk fallback.
pub(crate) type SourceVersions = HashMap<u32, SourceRevision>;

#[derive(Default)]
pub(super) struct DepGraphCacheState {
    pub(super) catalog_generation: u64,
    pub(super) manifest_generation: u64,
    pub(super) synced_content_generation: u64,
    /// Monotonic epoch bumped whenever `resolver` is replaced (even at identical repo
    /// generations, e.g. external `tsconfig` `extends` changes or live file resurrection).
    pub(super) resolver_epoch: u64,
    pub(super) resolver: Option<Arc<ImportResolver>>,
    /// Repo-relative paths transiently pruned from `resolver.known_files` in Step 3 while still
    /// present in `RepoState`; checked outside locks so `Deps` notices if any reappear on disk.
    pub(super) resolver_pruned_files: HashSet<String>,
    /// Live disk fingerprints of tracked manifest/config files captured when `resolver` was built.
    /// Verified on `watcher_active == true` so lagged watcher events never reuse a stale resolver.
    pub(super) manifest_fingerprints: Option<ManifestFingerprints>,
    /// Per-file extracted & resolved edges keyed by repo-relative POSIX path.
    pub(super) files: HashMap<String, CachedFileEntry>,
    /// At most one excluded revision per indexed file in the current catalog.
    /// A full graph must still extract these files, including their imports.
    pub(super) non_test_versions: HashMap<u32, SourceRevision>,
    /// Clone both Arcs under the mutex. Only writers detach shared maps.
    pub(super) graph: Arc<FullDepGraphSnapshot>,
    pub(super) render_edges: Arc<RenderEdges>,
    pub(super) file_list_dirty: bool,
    pub(super) full_graph_built: bool,
    /// Live disk changes can invalidate an in-flight read without advancing any
    /// repository generation or replacing the resolver.
    pub(super) invalidation_epoch: u64,
    /// Rendered response cache cleared immediately whenever `content_generation` changes.
    pub(super) rendered_generation: u64,
    pub(super) rendered_cache: HashMap<String, String>,
}

#[derive(Clone, Copy)]
pub(super) struct GenerationSnapshot {
    pub(super) catalog: u64,
    pub(super) manifest: u64,
    pub(super) content: u64,
}

/// A cache write must still refer to the exact resolver and live file revisions
/// used for the work that ran outside the lock.
#[derive(Clone, Copy)]
pub(super) struct GraphVersion {
    generations: GenerationSnapshot,
    resolver_epoch: u64,
    invalidation_epoch: u64,
    pub(super) file_count: usize,
}

impl GenerationSnapshot {
    pub(super) fn from_state(state: &RepoState) -> Self {
        Self {
            catalog: state.catalog_generation,
            manifest: state.manifest_generation,
            content: state.content_generation,
        }
    }

    pub(super) fn matches_state(self, state: &RepoState) -> bool {
        state.catalog_generation == self.catalog
            && state.manifest_generation == self.manifest
            && state.content_generation == self.content
    }
}

impl DepGraphCacheState {
    pub(super) fn version(&self, generations: GenerationSnapshot) -> GraphVersion {
        GraphVersion {
            generations,
            resolver_epoch: self.resolver_epoch,
            invalidation_epoch: self.invalidation_epoch,
            file_count: self.files.len(),
        }
    }

    pub(super) fn is_stale(&self, version: GraphVersion) -> bool {
        let snap = version.generations;
        self.invalidation_epoch != version.invalidation_epoch
            || self.is_stale_writeback(
                snap.catalog,
                snap.manifest,
                snap.content,
                version.resolver_epoch,
            )
    }

    /// New files may have been populated by another cold reader. Accept disjoint
    /// or equivalent fills, never overwrite a competing live version.
    pub(super) fn accepts_batch(
        &self,
        version: GraphVersion,
        fresh: &[(String, ExtractedOutcome)],
    ) -> bool {
        !self.is_stale(version)
            && (self.files.len() == version.file_count
                || fresh.iter().all(|(rel, outcome)| {
                    self.files.get(rel).is_none_or(|current| {
                        matches!(outcome, ExtractedOutcome::Entry(entry) if current == entry)
                    })
                }))
    }

    pub(super) fn invalidate_graph(&mut self) {
        self.invalidation_epoch = self.invalidation_epoch.wrapping_add(1);
        self.full_graph_built = false;
        self.rendered_cache.clear();
    }

    fn unlink_reverse_edges(&mut self, rel: &str, locals: &BTreeSet<String>) {
        let graph = Arc::make_mut(&mut self.graph);
        for dst in locals {
            if let Some(rev) = graph.reverse_edges.get_mut(dst) {
                rev.remove(rel);
                if rev.is_empty() {
                    graph.reverse_edges.remove(dst);
                }
            }
        }
    }

    fn link_file_edges(&mut self, rel: &str, edges: &ResolvedFileEdges) {
        let graph = Arc::make_mut(&mut self.graph);
        let render = Arc::make_mut(&mut self.render_edges);
        for dst in &edges.locals {
            graph
                .reverse_edges
                .entry(dst.clone())
                .or_default()
                .insert(rel.to_string());
        }
        for (map, targets) in [
            (&mut graph.forward_edges, &edges.locals),
            (&mut render.cycle_forward_edges, &edges.cycle_locals),
            (&mut render.external_edges, &edges.externals),
        ] {
            if targets.is_empty() {
                map.remove(rel);
            } else {
                map.insert(rel.to_string(), targets.clone());
            }
        }
    }

    pub(super) fn remove_file_edges(&mut self, rel: &str) {
        if let Some(old) = self.files.remove(rel) {
            self.invalidate_graph();
            self.file_list_dirty = true;
            Arc::make_mut(&mut self.graph).forward_edges.remove(rel);
            let render = Arc::make_mut(&mut self.render_edges);
            render.cycle_forward_edges.remove(rel);
            render.external_edges.remove(rel);
            self.unlink_reverse_edges(rel, &old.edges.locals);
        }
    }

    pub(super) fn insert_file_edges(&mut self, rel: String, entry: CachedFileEntry) {
        if let Some(old) = self.files.get(&rel) {
            // Simultaneous cold reads can finish the same file in either order.
            if old == &entry {
                return;
            }
            let old_edges = Arc::clone(&old.edges);
            self.invalidate_graph();
            self.unlink_reverse_edges(&rel, &old_edges.locals);
        } else {
            self.file_list_dirty = true;
            if self.full_graph_built {
                self.invalidate_graph();
            }
        }
        self.link_file_edges(&rel, &entry.edges);
        self.files.insert(rel, entry);
    }

    pub(super) fn apply_recomputed_edges(&mut self, rel: &str, new_edges: ResolvedFileEdges) {
        let Some(entry) = self.files.get_mut(rel) else {
            return;
        };
        if *entry.edges == new_edges {
            return;
        }
        let new_edges = Arc::new(new_edges);
        let old = std::mem::replace(&mut entry.edges, Arc::clone(&new_edges));
        self.invalidate_graph();
        self.unlink_reverse_edges(rel, &old.locals);
        self.link_file_edges(rel, &new_edges);
    }

    pub(super) fn finish_full_sync(
        &mut self,
        content: u64,
        scanned_files: usize,
        scan_truncated: bool,
        complete: bool,
    ) {
        if self.graph.scanned_files != scanned_files || self.graph.scan_truncated != scan_truncated
        {
            if self.full_graph_built {
                self.invalidate_graph();
            }
            let graph = Arc::make_mut(&mut self.graph);
            graph.scanned_files = scanned_files;
            graph.scan_truncated = scan_truncated;
        }
        self.full_graph_built = complete;
        if complete {
            self.non_test_versions.clear();
            self.synced_content_generation = content;
        }
    }

    pub(super) fn has_advanced_past(&self, snap: GenerationSnapshot) -> bool {
        self.catalog_generation > snap.catalog
            || self.manifest_generation > snap.manifest
            || self.synced_content_generation > snap.content
            || self.rendered_generation > snap.content
    }

    pub(super) fn resolver_changed_since(
        &self,
        epoch: u64,
        previous: Option<&Arc<ImportResolver>>,
    ) -> bool {
        self.resolver_epoch != epoch
            || match (previous, &self.resolver) {
                (None, None) => false,
                (Some(prev), Some(current)) => !Arc::ptr_eq(prev, current),
                _ => true,
            }
    }

    pub(super) fn filter_dirty_tasks(&self, candidates: Vec<ExtractTask>) -> Vec<ExtractTask> {
        candidates
            .into_iter()
            .filter_map(|mut t| match self.files.get(&t.rel_path) {
                Some(e) if e.matches_task(&t) => None,
                Some(e) => {
                    if e.fingerprint == t.fingerprint {
                        t.force_disk_reparse = true;
                    }
                    Some(t)
                }
                None => Some(t),
            })
            .collect()
    }

    pub(super) fn apply_extracted_entries(
        &mut self,
        fresh: Vec<(String, ExtractedOutcome)>,
    ) -> (bool, bool) {
        let mut had_transient_read_error = false;
        let mut had_deleted = false;
        for (rel, outcome) in fresh {
            match outcome {
                ExtractedOutcome::Entry(entry) => {
                    self.insert_file_edges(rel, entry);
                }
                ExtractedOutcome::Deleted => {
                    self.remove_file_edges(&rel);
                    had_deleted = true;
                }
                ExtractedOutcome::TransientError => {
                    had_transient_read_error = true;
                }
            }
        }
        (had_transient_read_error, had_deleted)
    }

    pub(super) fn is_stale_writeback(
        &self,
        catalog_gen: u64,
        manifest_gen: u64,
        content_gen: u64,
        resolver_epoch: u64,
    ) -> bool {
        self.catalog_generation != catalog_gen
            || self.manifest_generation != manifest_gen
            || self.resolver_epoch != resolver_epoch
            || self.synced_content_generation > content_gen
            || self.rendered_generation > content_gen
    }

    pub(super) fn prepare_render_generation(&mut self, content_gen: u64) -> bool {
        if self.rendered_generation > content_gen || self.synced_content_generation > content_gen {
            return false;
        }
        if self.rendered_generation < content_gen {
            self.invalidate_graph();
            self.rendered_generation = content_gen;
        }
        true
    }

    pub(super) fn store_rendered(
        &mut self,
        render_key: String,
        output: String,
        content_gen: u64,
        catalog_gen: u64,
        manifest_gen: u64,
        resolver_epoch: u64,
    ) {
        if self.rendered_generation == content_gen
            && self.synced_content_generation <= content_gen
            && self.catalog_generation == catalog_gen
            && self.manifest_generation == manifest_gen
            && self.resolver_epoch == resolver_epoch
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
    pub(super) inner: Mutex<DepGraphCacheState>,
    pub(crate) calls: Mutex<super::call_cache::CallCache>,
}

impl CachedRepoDepGraph {
    pub(crate) fn new() -> Self {
        Self {
            inner: Mutex::new(DepGraphCacheState::default()),
            calls: Mutex::default(),
        }
    }

    /// Publish sorted file names, project-scoped edges and coverage at one
    /// version. Sorting and propagation may both walk the entire repository.
    pub(super) fn publish_snapshot<'a>(
        &'a self,
        mut state: MutexGuard<'a, DepGraphCacheState>,
        snap: GenerationSnapshot,
        scanned_files: usize,
        truncated: bool,
        complete: bool,
    ) -> Option<MutexGuard<'a, DepGraphCacheState>> {
        let resolver = Arc::clone(state.resolver.as_ref()?);
        let reassign = !state.full_graph_built && resolver.has_scoped_ts_paths();
        if state.file_list_dirty || reassign {
            let version = state.version(snap);
            let mut paths = state
                .file_list_dirty
                .then(|| state.files.keys().cloned().collect::<Vec<_>>());
            let inputs = reassign.then(|| {
                state
                    .files
                    .iter()
                    .filter(|(_, file)| !file.imports.is_empty())
                    .map(|(rel, file)| {
                        (
                            rel.clone(),
                            Arc::clone(&file.edges),
                            Arc::clone(&file.imports),
                        )
                    })
                    .collect::<Vec<_>>()
            });
            drop(state);
            if let Some(files) = &mut paths {
                files.sort_unstable();
            }
            let projects = inputs.map(|inputs| {
                indirect_ts_edges(
                    &resolver,
                    inputs.iter().map(|(rel, edges, imports)| {
                        let pending = if resolver.has_ts_alias(imports) {
                            imports.as_ref()
                        } else {
                            &[]
                        };
                        (rel.as_str(), edges.as_ref(), pending)
                    }),
                )
            });
            state = self.inner.lock();
            if state.is_stale(version) || state.files.len() != version.file_count {
                return None;
            }
            if state.file_list_dirty
                && let Some(files) = paths
            {
                Arc::make_mut(&mut state.graph).all_files = files;
                state.file_list_dirty = false;
            }
            if let Some(projects) = projects {
                for (rel, edges) in projects.updates {
                    state.apply_recomputed_edges(&rel, edges);
                }
                if !projects.scopes.is_empty() || !state.graph.projects.is_empty() {
                    Arc::make_mut(&mut state.graph).projects = projects.scopes;
                }
            }
        }
        if !resolver.has_scoped_ts_paths() && !state.graph.projects.is_empty() {
            Arc::make_mut(&mut state.graph).projects = Default::default();
        }
        state.finish_full_sync(snap.content, scanned_files, truncated, complete);
        Some(state)
    }

    pub(super) fn store_rendered_if_current(
        &self,
        version: GraphVersion,
        key: String,
        text: String,
    ) {
        let snap = version.generations;
        let mut state = self.inner.lock();
        if state.invalidation_epoch == version.invalidation_epoch
            && state.files.len() == version.file_count
        {
            state.store_rendered(
                key,
                text,
                snap.content,
                snap.catalog,
                snap.manifest,
                version.resolver_epoch,
            );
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
        self.cached_resolver_with_manifests_if_fresh(catalog_gen, manifest_gen)
            .map(|(resolver, _)| resolver)
    }

    pub(crate) fn cached_resolver_with_manifests_if_fresh(
        &self,
        catalog_gen: u64,
        manifest_gen: u64,
    ) -> Option<(Arc<ImportResolver>, ManifestFingerprints)> {
        let (resolver, manifests) = {
            let guard = self.inner.lock();
            if guard.catalog_generation != catalog_gen || guard.manifest_generation != manifest_gen
            {
                return None;
            }
            (
                guard.resolver.clone()?,
                guard.manifest_fingerprints.clone()?,
            )
        };
        if resolver.extra_config_files_stale() || are_manifest_fingerprints_stale(&manifests) {
            None
        } else {
            Some((resolver, manifests))
        }
    }
}

pub(super) struct ExtractTask {
    pub(super) file_id: u32,
    pub(super) rel_path: String,
    pub(super) abs_path: PathBuf,
    pub(super) fingerprint: FileFingerprint,
    pub(super) stamp: FileChangeStamp,
    pub(super) catalog_version: u64,
    pub(super) ram_text: Option<Arc<str>>,
    /// Set when a stamp or catalog version changed under an identical `(len, mtime)` fingerprint,
    /// forcing `FileAstCache` invalidation and a fresh read/reparse.
    pub(super) force_disk_reparse: bool,
}

impl ExtractTask {
    pub(super) fn revision(&self) -> SourceRevision {
        (self.catalog_version, self.stamp)
    }

    pub(super) fn from_indexed(f: &IndexedFile) -> Self {
        Self {
            file_id: f.id,
            rel_path: f.rel_posix.clone(),
            abs_path: f.abs_path.clone(),
            fingerprint: f.fingerprint,
            stamp: f.stamp,
            catalog_version: f.version,
            ram_text: f.text.clone(),
            force_disk_reparse: false,
        }
    }
}

pub(super) fn partition_test_importers(
    tasks: Vec<ExtractTask>,
) -> (Vec<ExtractTask>, Vec<(u32, SourceRevision)>) {
    use crate::test_source::rust_source_has_tests;
    use agyrs_core::lang::test_base;
    use rayon::iter::Either;

    tasks.into_par_iter().partition_map(|task| {
        // Match the affected-tests candidate scan. Unknown Rust text still
        // needs normal extraction, even for a file without a test name.
        if test_base(Path::new(&task.rel_path)).is_some()
            || task.rel_path.ends_with(".rs")
                && task.ram_text.as_deref().is_none_or(rust_source_has_tests)
        {
            Either::Left(task)
        } else {
            Either::Right((task.file_id, task.revision()))
        }
    })
}

fn extract_one_cached(
    task: &ExtractTask,
    ast_analyzer: &dyn AstAnalyzer,
    resolver: &ImportResolver,
    repo: &RepoHandle,
    engine: &WorkspaceEngine,
) -> (String, ExtractedOutcome) {
    const WANT_IMPORTS: AstBundleRequest = AstBundleRequest {
        symbols: false,
        noise_spans: false,
        imports: true,
    };

    // Always verify live disk metadata (and native change stamp when registered) before
    // consulting `FileAstCache` or `task.ram_text`.
    let Some((live_fp, live_stamp)) = FileChangeStamp::probe_regular_file(&task.abs_path) else {
        return (task.rel_path.clone(), ExtractedOutcome::Deleted);
    };

    let ram_stamp_stale = task.stamp != FileChangeStamp::default() && live_stamp != task.stamp;
    if ram_stamp_stale {
        repo.apply_write_through(std::slice::from_ref(&task.abs_path));
    }
    let must_reparse = task.force_disk_reparse || ram_stamp_stale;
    if must_reparse {
        engine.ast_cache().invalidate_path(&task.abs_path);
    }

    let (effective_fp, effective_stamp, imports_arc): (
        FileFingerprint,
        FileChangeStamp,
        Arc<[ImportedModule]>,
    ) = if !must_reparse
        && let Some(cached_imports) = engine
            .ast_cache()
            .get_cached_bundle_canonical(&task.abs_path, live_fp, WANT_IMPORTS)
            .and_then(|b| b.imports)
    {
        (live_fp, live_stamp, cached_imports)
    } else if !ram_stamp_stale
        && live_fp == task.fingerprint
        && (live_stamp == FileChangeStamp::default() || task.stamp == live_stamp)
        && live_fp.len <= MAX_SOURCE_FILE_BYTES
        && let Some(ref text) = task.ram_text
    {
        let norm = normalize_crlf_cow(text.as_ref());
        let imports = engine
            .ast_cache()
            .get_or_compute_bundle_canonical(
                &task.abs_path,
                live_fp,
                &norm,
                ast_analyzer,
                WANT_IMPORTS,
            )
            .imports
            .unwrap_or_else(|| Arc::from([]));
        (live_fp, live_stamp, imports)
    } else if live_fp.len <= MAX_SOURCE_FILE_BYTES {
        // Disk is newer than `RepoState` (or RAM text is absent): read directly from disk
        // with handle-bound metadata and stamp so stale fingerprints are never cached.
        let Some((raw, read_fp, read_stamp)) =
            read_stamped_text_auto_gb(&task.abs_path, MAX_SOURCE_FILE_BYTES)
        else {
            if FileChangeStamp::probe_regular_file(&task.abs_path).is_none() {
                return (task.rel_path.clone(), ExtractedOutcome::Deleted);
            }
            // Transient disk read failure (e.g. Windows sharing violation): do not cache
            // empty edges under a valid fingerprint.
            return (task.rel_path.clone(), ExtractedOutcome::TransientError);
        };

        let norm = normalize_crlf_cow(&raw);
        let imports = engine
            .ast_cache()
            .get_or_compute_bundle_canonical(
                &task.abs_path,
                read_fp,
                &norm,
                ast_analyzer,
                WANT_IMPORTS,
            )
            .imports
            .unwrap_or_else(|| Arc::from([]));
        (read_fp, read_stamp, imports)
    } else {
        return (
            task.rel_path.clone(),
            ExtractedOutcome::Entry(CachedFileEntry {
                fingerprint: live_fp,
                stamp: live_stamp,
                catalog_version: task.catalog_version,
                imports: Arc::from([]),
                edges: Arc::default(),
            }),
        );
    };

    let edges = resolve_imports_to_edges(&task.rel_path, &imports_arc, resolver, true);

    (
        task.rel_path.clone(),
        ExtractedOutcome::Entry(CachedFileEntry {
            fingerprint: effective_fp,
            stamp: effective_stamp,
            catalog_version: task.catalog_version,
            imports: imports_arc,
            edges: Arc::new(edges),
        }),
    )
}

pub(super) fn extract_dirty_tasks(
    dirty_tasks: &[ExtractTask],
    ast_analyzer: &dyn AstAnalyzer,
    resolver: &ImportResolver,
    repo: &RepoHandle,
    engine: &WorkspaceEngine,
) -> Vec<(String, ExtractedOutcome)> {
    if dirty_tasks.is_empty() {
        Vec::new()
    } else if dirty_tasks.len() >= 4 {
        dirty_tasks
            .par_iter()
            .map(|t| extract_one_cached(t, ast_analyzer, resolver, repo, engine))
            .collect()
    } else {
        dirty_tasks
            .iter()
            .map(|t| extract_one_cached(t, ast_analyzer, resolver, repo, engine))
            .collect()
    }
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
            forward_edges: st.graph.forward_edges.clone(),
            cycle_forward_edges: st.render_edges.cycle_forward_edges.clone(),
            reverse_edges: st.graph.reverse_edges.clone(),
            external_edges: st.render_edges.external_edges.clone(),
            rendered_cache_len: st.rendered_cache.len(),
        }
    }
}
