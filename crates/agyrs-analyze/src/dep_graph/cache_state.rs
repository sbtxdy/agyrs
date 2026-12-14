//! Cached dependency-graph state, manifest/disk freshness probes, and per-file AST extraction.

use super::graph::{ResolvedFileEdges, resolve_imports_to_edges};
use super::resolve::ImportResolver;
use agyrs_core::encoding::normalize_crlf_cow;
use agyrs_core::workspace::{
    FileChangeStamp, FileFingerprint, IndexedFile, RepoHandle, RepoState, WorkspaceEngine,
    read_stamped_text_auto_gb,
};
use agyrs_core::{AstAnalyzer, AstBundleRequest, ImportedModule};
use parking_lot::Mutex;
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

pub(super) struct CachedFileEntry {
    pub(super) fingerprint: FileFingerprint,
    pub(super) stamp: FileChangeStamp,
    pub(super) catalog_version: u64,
    pub(super) imports: Arc<[ImportedModule]>,
    pub(super) edges: ResolvedFileEdges,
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

pub(super) fn probe_live_states(
    candidates: Vec<ExtractTask>,
) -> Vec<(ExtractTask, Option<(FileFingerprint, FileChangeStamp)>)> {
    if candidates.len() >= 64 {
        candidates
            .into_par_iter()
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
    /// True once all supported files (up to `MAX_SCAN_FILES`) are loaded into the maps below.
    pub(super) full_graph_built: bool,
    pub(super) supported_count: usize,
    pub(super) supported_truncated: bool,
    pub(super) forward_edges: BTreeMap<String, BTreeSet<String>>,
    pub(super) cycle_forward_edges: BTreeMap<String, BTreeSet<String>>,
    pub(super) reverse_edges: BTreeMap<String, BTreeSet<String>>,
    pub(super) external_edges: BTreeMap<String, BTreeSet<String>>,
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
    fn unlink_reverse_edges(&mut self, rel: &str, locals: &BTreeSet<String>) {
        for dst in locals {
            if let Some(rev) = self.reverse_edges.get_mut(dst) {
                rev.remove(rel);
                if rev.is_empty() {
                    self.reverse_edges.remove(dst);
                }
            }
        }
    }

    fn link_file_edges(&mut self, rel: &str, edges: &ResolvedFileEdges) {
        if edges.locals.is_empty() {
            self.forward_edges.remove(rel);
        } else {
            for dst in &edges.locals {
                self.reverse_edges
                    .entry(dst.clone())
                    .or_default()
                    .insert(rel.to_string());
            }
            self.forward_edges
                .insert(rel.to_string(), edges.locals.clone());
        }
        if edges.cycle_locals.is_empty() {
            self.cycle_forward_edges.remove(rel);
        } else {
            self.cycle_forward_edges
                .insert(rel.to_string(), edges.cycle_locals.clone());
        }
        if edges.externals.is_empty() {
            self.external_edges.remove(rel);
        } else {
            self.external_edges
                .insert(rel.to_string(), edges.externals.clone());
        }
    }

    pub(super) fn remove_file_edges(&mut self, rel: &str) {
        if let Some(old) = self.files.remove(rel) {
            self.forward_edges.remove(rel);
            self.cycle_forward_edges.remove(rel);
            self.external_edges.remove(rel);
            self.unlink_reverse_edges(rel, &old.edges.locals);
        }
    }

    pub(super) fn insert_file_edges(&mut self, rel: String, entry: CachedFileEntry) {
        self.remove_file_edges(&rel);
        self.link_file_edges(&rel, &entry.edges);
        self.files.insert(rel, entry);
    }

    pub(super) fn apply_recomputed_edges(&mut self, rel: &str, new_edges: ResolvedFileEdges) {
        if !self
            .files
            .get(rel)
            .is_some_and(|old| old.edges != new_edges)
        {
            return;
        }
        if let Some((key, mut entry)) = self.files.remove_entry(rel) {
            self.unlink_reverse_edges(&key, &entry.edges.locals);
            self.link_file_edges(&key, &new_edges);
            entry.edges = new_edges;
            self.files.insert(key, entry);
        }
    }

    pub(super) fn has_advanced_past(&self, snap: GenerationSnapshot) -> bool {
        self.catalog_generation > snap.catalog
            || self.manifest_generation > snap.manifest
            || self.synced_content_generation > snap.content
            || self.rendered_generation > snap.content
    }

    pub(super) fn has_resolver_advanced_past(&self, snap: GenerationSnapshot) -> bool {
        self.catalog_generation > snap.catalog || self.manifest_generation > snap.manifest
    }

    pub(super) fn has_fresh_resolver_for(
        &self,
        snap: GenerationSnapshot,
        extra_configs_stale: bool,
        prev_resolver: Option<&Arc<ImportResolver>>,
    ) -> bool {
        let same_stale_resolver = extra_configs_stale
            && prev_resolver.is_some_and(|prev| {
                self.resolver
                    .as_ref()
                    .is_some_and(|curr| Arc::ptr_eq(curr, prev))
            });
        self.catalog_generation == snap.catalog
            && self.manifest_generation == snap.manifest
            && self.resolver.is_some()
            && !same_stale_resolver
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
            self.rendered_cache.clear();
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
    pub(super) fn from_indexed(f: &IndexedFile) -> Self {
        Self {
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
                edges: ResolvedFileEdges::default(),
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
            edges,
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
            forward_edges: st.forward_edges.clone(),
            cycle_forward_edges: st.cycle_forward_edges.clone(),
            reverse_edges: st.reverse_edges.clone(),
            external_edges: st.external_edges.clone(),
            rendered_cache_len: st.rendered_cache.len(),
        }
    }
}
