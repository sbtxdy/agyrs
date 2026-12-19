//! Incremental per-repository dependency graph backed by `WorkspaceEngine`.
//!
//! Caches `ImportResolver` and per-file resolved edges across calls. Editing a single source
//! file re-parses and re-resolves ONLY that file (<0.5 ms), while manifest/catalog changes
//! rebuild `ImportResolver` and re-resolve from `FileAstCache` with zero Tree-sitter re-parsing.

pub(crate) use super::cache_state::CachedRepoDepGraph;
use super::cache_state::{
    ExtractTask, GenerationSnapshot, extract_dirty_tasks, is_dep_graph_manifest_rel,
    partition_test_importers, probe_live_states, resolver_inputs_stale,
    snapshot_manifest_fingerprints,
};
use super::format::render_dep_graph;
use super::graph::{
    BuiltDependencyGraph, FullDepGraphSnapshot, MAX_SOURCE_FILE_BYTES, ResolvedFileEdges,
    resolve_imports_to_edges,
};
use super::resolve::ImportResolver;
use super::{
    DepDirection, DepGraphOpts, FocusResolveOutcome, MAX_SCAN_FILES, is_dep_graph_source_path,
    resolve_focus_paths,
};
use crate::workspace_io::{Report, is_posix_path_in_dir, walk_repo_files};
use agyrs_core::lang::is_test_path;
use agyrs_core::paths::canonicalize_best_effort;
use agyrs_core::workspace::{FileChangeStamp, RepoHandle, WorkspaceEngine};
use agyrs_core::{AstAnalyzer, ImportedModule, ToolOutput};
use rayon::prelude::*;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

#[cfg(test)]
mod snapshot_tests;

pub(super) enum CachedGraphSink<'a> {
    Render,
    Reverse {
        reached: &'a mut super::ReverseDependents,
        direct_tests: bool,
    },
    FullSnapshot(&'a mut Option<Arc<FullDepGraphSnapshot>>),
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
    execute_on_synced_repo(opts, ast_analyzer, engine, &repo, sink)
}

// The test inventory already synchronized its exact root. A second sync on
// unwatched roots would repeat the entire disk walk within the same request.
pub(super) fn execute_on_synced_repo(
    opts: &DepGraphOpts,
    ast_analyzer: &dyn AstAnalyzer,
    engine: &WorkspaceEngine,
    repo: &RepoHandle,
    mut sink: CachedGraphSink<'_>,
) -> Option<ToolOutput> {
    #[cfg(test)]
    let _ = crate::diff_impact::run_post_sync_test_hook(repo.root());

    let state = repo.read_state();
    if !state.has_healthy_catalog() {
        return None;
    }

    // Step 1: Resolve & validate focus paths strictly against disk + live catalog, falling
    // back to a direct disk walk when an explicit hidden/ignored directory has source files.
    let (focus_files, focus_truncated) = if matches!(sink, CachedGraphSink::FullSnapshot(_)) {
        (Vec::new(), false)
    } else {
        let mut found_outside_catalog = false;
        let focus_cap = if matches!(sink, CachedGraphSink::Reverse { .. }) {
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
                    let dir_walk =
                        walk_repo_files(canon, &opts.root, 1, opts.deadline, |p, rel| {
                            is_dep_graph_source_path(p, ast_analyzer)
                                && (!opts.exclude_tests || !is_test_path(Path::new(rel)))
                        });
                    if !dir_walk.files.is_empty() || dir_walk.truncated {
                        *outside_catalog = true;
                    }
                }
                matches
            },
        ) {
            FocusResolveOutcome::Ready { files, truncated } => {
                if found_outside_catalog {
                    return None;
                }
                if files.is_empty() {
                    return Some(super::empty_focus_output(opts, false));
                }
                (files, truncated)
            }
            FocusResolveOutcome::Done(out) => return Some(out),
            FocusResolveOutcome::Fallback => return None,
        }
    };

    // Capture generation snapshot and drop `state` BEFORE acquiring `cache_ext.inner` so
    // `RepoHandle::state` and `DepGraphCacheState::inner` are NEVER held simultaneously
    // (eliminating lock-order inversion with write-preferring `parking_lot::RwLock`).
    let snap = GenerationSnapshot::from_state(&state);
    let watcher_active = state.watcher_active;
    let verify_live_disk = watcher_active || FileChangeStamp::has_probe();
    drop(state);

    let (focus_set, render_key) = if matches!(sink, CachedGraphSink::Render) {
        let key = format!(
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
        (focus_files.iter().cloned().collect(), key)
    } else {
        (HashSet::new(), String::new())
    };
    let cache_ext = repo.dep_graph_extension(CachedRepoDepGraph::new);
    // A concurrent publisher can have read an older external config even when
    // all repository generations match. Re-probe its inputs once, then let the
    // disk path handle continued churn. Never adopt an unchecked resolver.
    let mut attempts = 0;
    let (cache, extra_configs_stale) = loop {
        if attempts == 2 {
            return None;
        }
        attempts += 1;

        let cache = cache_ext.inner.lock();
        if cache.has_advanced_past(snap) {
            return None;
        }
        let prev_epoch = cache.resolver_epoch;
        let prev_resolver = cache.resolver.clone();
        let prev_manifest_fps = cache.manifest_fingerprints.clone();
        let pruned: Vec<_> = cache.resolver_pruned_files.iter().cloned().collect();
        drop(cache);

        let extra_configs_stale = prev_resolver.as_ref().is_some_and(|resolver| {
            resolver_inputs_stale(resolver, prev_manifest_fps.as_ref(), verify_live_disk)
                || pruned.iter().any(|rel| {
                    FileChangeStamp::probe_regular_file(&repo.root().join(rel)).is_some()
                })
        });
        let mut cache = cache_ext.inner.lock();
        if cache.has_advanced_past(snap) {
            return None;
        }
        if cache.resolver_changed_since(prev_epoch, prev_resolver.as_ref()) {
            continue;
        }

        // Fast path: when `!verify_live_disk`, `sync_if_needed` already stat-verified every file on
        // disk and no native change-stamp probe is active, so matching generations prove
        // `rendered_cache` is fresh. Otherwise verify live disk states in Step 3 first.
        if !verify_live_disk
            && !extra_configs_stale
            && matches!(sink, CachedGraphSink::Render)
            && cache.rendered_generation == snap.content
            && cache.catalog_generation == snap.catalog
            && cache.manifest_generation == snap.manifest
            && let Some(cached_out) = cache.rendered_cache.get(&render_key).cloned()
        {
            drop(cache);
            return Some(Report::complete(cached_out).into_output());
        }
        if !cache.prepare_render_generation(snap.content) {
            return None;
        }

        // Step 2: Incrementally refresh ImportResolver & existing file edges when catalog/manifests change.
        // All disk manifest loads and parallel edge re-resolution happen outside BOTH locks; generations
        // and edges are committed atomically together so concurrent readers never observe half-updated
        // edges paired with advanced generations.
        let need_resolver_rebuild = extra_configs_stale
            || cache.resolver.is_none()
            || cache.catalog_generation != snap.catalog
            || cache.manifest_generation != snap.manifest;
        if !need_resolver_rebuild {
            break (cache, extra_configs_stale);
        }
        let manifest_changed = extra_configs_stale
            || cache.resolver.is_none()
            || cache.manifest_generation != snap.manifest;
        drop(cache);

        let (known_files, manifest_paths): (HashSet<String>, Vec<PathBuf>) = {
            let state = repo.read_state();
            if !snap.matches_state(&state) || !state.has_healthy_catalog() {
                return None;
            }
            let mut known = HashSet::with_capacity(state.files.len());
            let mut manifests = Vec::new();
            for f in &state.files {
                known.insert(f.rel_posix.clone());
                if manifest_changed && is_dep_graph_manifest_rel(&f.rel_posix) {
                    manifests.push(f.abs_path.clone());
                }
            }
            (known, manifests)
        };

        let (new_resolver, new_manifest_fps) =
            if !manifest_changed && let Some(prev) = prev_resolver.as_ref() {
                (
                    Arc::new(prev.with_updated_known_files(known_files)),
                    prev_manifest_fps,
                )
            } else {
                let fps = snapshot_manifest_fingerprints(repo.root(), &manifest_paths);
                (
                    Arc::new(ImportResolver::build(&opts.root, known_files)),
                    Some(fps),
                )
            };

        #[cfg(test)]
        if let Some(hook) = snapshot_tests::AFTER_RESOLVER_BUILD.take() {
            hook();
        }

        // Snapshot existing cached imports under lock WITHOUT advancing generations yet.
        let items: Vec<_> = {
            let guard = cache_ext.inner.lock();
            if guard.has_advanced_past(snap) {
                return None;
            }
            if guard.resolver_changed_since(prev_epoch, prev_resolver.as_ref()) {
                continue;
            }
            guard
                .files
                .iter()
                .filter(|(rel, _)| new_resolver.contains_known_file(rel))
                .map(|(rel, entry)| (rel.clone(), Arc::clone(&entry.imports)))
                .collect()
        };

        let recomputed: Vec<(String, Arc<[ImportedModule]>, ResolvedFileEdges)> =
            if items.len() >= 16 {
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

        if resolver_inputs_stale(&new_resolver, new_manifest_fps.as_ref(), verify_live_disk) {
            continue;
        }
        #[cfg(test)]
        if let Some(hook) = snapshot_tests::BEFORE_RESOLVER_PUBLISH.take() {
            hook();
        }
        let mut guard = cache_ext.inner.lock();
        if guard.has_advanced_past(snap) {
            return None;
        }
        if guard.resolver_changed_since(prev_epoch, prev_resolver.as_ref()) {
            continue;
        }
        let removed: Vec<String> = guard
            .files
            .keys()
            .filter(|rel| !new_resolver.contains_known_file(rel))
            .cloned()
            .collect();
        for rel in removed {
            guard.remove_file_edges(&rel);
        }
        let mut recomputed_map: HashMap<String, (Arc<[ImportedModule]>, ResolvedFileEdges)> =
            recomputed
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
        guard.resolver_epoch = guard.resolver_epoch.wrapping_add(1);
        guard.resolver_pruned_files.clear();
        guard.manifest_fingerprints = new_manifest_fps;
        guard.non_test_versions.clear();
        guard.catalog_generation = snap.catalog;
        guard.manifest_generation = snap.manifest;
        guard.invalidate_graph();
        break (guard, extra_configs_stale);
    };
    let mut version = cache.version(snap);
    if cache.is_stale(version) {
        return None;
    }

    // Step 3: Incrementally update ONLY dirty or unextracted files required by `opts.direction`.
    // Strict invariant: NEVER hold `state` or `cache` across `rayon::par_iter()`, preventing
    // global-pool work-stealing self-deadlocks when concurrent requests hit the same repository.
    let resolver = Arc::clone(cache.resolver.as_ref()?);

    if opts.direction == DepDirection::Deps {
        drop(cache);
        let mut scan_truncated = false;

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
        let mut disk_drift_detected = false;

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
                if !snap.matches_state(&state) {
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
                    candidate_tasks.push(ExtractTask::from_indexed(f));
                }
            }
            if batch_rels.is_empty() {
                break;
            }

            let (dirty_tasks, deleted_rels): (Vec<ExtractTask>, Vec<String>) = if verify_live_disk {
                // Probe live disk fingerprints and change stamps OUTSIDE both locks so `Deps`
                // catches lagged OS watcher events and same-size/same-mtime external rewrites.
                let probed = probe_live_states(candidate_tasks);
                let mut cache = cache_ext.inner.lock();
                if cache.is_stale(version) {
                    return None;
                }
                let mut dirty = Vec::new();
                let mut deleted = Vec::new();
                for (mut task, live) in probed {
                    match live {
                        None => {
                            disk_drift_detected = true;
                            deleted.push(task.rel_path);
                        }
                        Some((fp, stamp)) => {
                            if fp != task.fingerprint
                                || (task.stamp != FileChangeStamp::default() && stamp != task.stamp)
                            {
                                disk_drift_detected = true;
                            }
                            match cache.files.get(&task.rel_path) {
                                Some(e) if e.matches_live(fp, stamp, task.catalog_version) => {}
                                Some(e) => {
                                    if e.fingerprint == fp {
                                        task.force_disk_reparse = true;
                                    }
                                    dirty.push(task);
                                }
                                None => {
                                    dirty.push(task);
                                }
                            }
                        }
                    }
                }
                if disk_drift_detected || !dirty.is_empty() || !deleted.is_empty() {
                    cache.rendered_cache.clear();
                }
                (dirty, deleted)
            } else {
                let cache = cache_ext.inner.lock();
                if cache.is_stale(version) {
                    return None;
                }
                (cache.filter_dirty_tasks(candidate_tasks), Vec::new())
            };

            let fresh =
                extract_dirty_tasks(&dirty_tasks, ast_analyzer, resolver.as_ref(), repo, engine);

            scanned_files += batch_rels.len().saturating_sub(deleted_rels.len());
            let batch: Vec<_> = {
                let mut cache = cache_ext.inner.lock();
                if !cache.accepts_batch(version, &fresh)
                    || (!deleted_rels.is_empty() && cache.files.len() != version.file_count)
                {
                    return None;
                }
                for del in &deleted_rels {
                    cache.remove_file_edges(del);
                }
                let (transient, deleted_in_fresh) = cache.apply_extracted_entries(fresh);
                if deleted_in_fresh {
                    // A target vanished during extraction. The disk fallback
                    // re-resolves its incoming edges against current files.
                    cache.invalidate_graph();
                    return None;
                }
                had_transient_read_error |= transient;
                if disk_drift_detected || transient {
                    cache.invalidate_graph();
                }
                version = cache.version(snap);
                batch_rels
                    .into_iter()
                    .filter_map(|rel| {
                        let entry = cache.files.get(&rel)?;
                        Some((rel, entry.fingerprint.len, Arc::clone(&entry.edges)))
                    })
                    .collect()
            };

            // Walk only the captured frontier. Do not hold the cache while filtering
            // tests, following dependencies, or constructing the query's subgraph.
            let mut next_frontier = Vec::new();
            for (rel, len, edges) in batch {
                scan_truncated |= len > MAX_SOURCE_FILE_BYTES;
                for dst in &edges.locals {
                    if !parsed.contains(dst)
                        && (!opts.exclude_tests || !is_test_path(Path::new(dst)))
                    {
                        next_frontier.push(dst.clone());
                    }
                }
                if opts.include_external && focus_set.contains(&rel) && !edges.externals.is_empty()
                {
                    sub_external.insert(rel.clone(), edges.externals.clone());
                }
                if opts.detect_cycles && !edges.cycle_locals.is_empty() {
                    sub_cycle_forward.insert(rel.clone(), edges.cycle_locals.clone());
                }
                if !edges.locals.is_empty() {
                    sub_forward.insert(rel, edges.locals.clone());
                }
            }
            if !deleted_rels.is_empty() {
                for targets in sub_forward.values_mut() {
                    for del in &deleted_rels {
                        targets.remove(del);
                    }
                }
                sub_forward.retain(|_, targets| !targets.is_empty());
                for targets in sub_cycle_forward.values_mut() {
                    for del in &deleted_rels {
                        targets.remove(del);
                    }
                }
                sub_cycle_forward.retain(|_, targets| !targets.is_empty());
            }
            frontier = next_frontier;
        }

        if watcher_active && (!sub_forward.is_empty() || !sub_cycle_forward.is_empty()) {
            let unprobed_targets: Vec<String> = sub_forward
                .values()
                .chain(sub_cycle_forward.values())
                .flat_map(|targets| targets.iter())
                .filter(|dst| !parsed.contains(*dst))
                .cloned()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            if !unprobed_targets.is_empty() {
                let deleted_leaves: Vec<String> = unprobed_targets
                    .into_iter()
                    .filter(|dst| {
                        crate::workspace_io::regular_file_fingerprint(&repo.root().join(dst))
                            .is_none()
                    })
                    .collect();
                if !deleted_leaves.is_empty() {
                    disk_drift_detected = true;
                    for targets in sub_forward.values_mut() {
                        for del in &deleted_leaves {
                            targets.remove(del);
                        }
                    }
                    sub_forward.retain(|_, targets| !targets.is_empty());
                    for targets in sub_cycle_forward.values_mut() {
                        for del in &deleted_leaves {
                            targets.remove(del);
                        }
                    }
                    sub_cycle_forward.retain(|_, targets| !targets.is_empty());
                    let mut cache = cache_ext.inner.lock();
                    if !cache.is_stale(version) && cache.files.len() == version.file_count {
                        for del in &deleted_leaves {
                            cache.remove_file_edges(del);
                        }
                        cache.invalidate_graph();
                    }
                }
            }
        }

        scan_truncated |= had_transient_read_error;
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
        if output.coverage.complete() && !had_transient_read_error && !disk_drift_detected {
            cache_ext.store_rendered_if_current(version, render_key, output.text.clone());
        }
        return Some(output.into_output());
    }

    let mut direct_tests = !cache.full_graph_built
        && verify_live_disk
        && matches!(
            sink,
            CachedGraphSink::Reverse {
                direct_tests: true,
                ..
            }
        );
    let need_full_sync = !cache.full_graph_built
        || cache.synced_content_generation != snap.content
        || verify_live_disk;
    let mut incomplete_sync = false;
    let mut disk_drift_detected = false;

    let cache = if need_full_sync {
        // Drop `cache` BEFORE reading `repo.read_state()` so locks are never nested.
        drop(cache);

        let (candidates, supported_count, mut supported_truncated) = {
            let state = repo.read_state();
            if !snap.matches_state(&state) {
                return None;
            }
            if !state.content_loaded || state.content_partial {
                direct_tests = false;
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
                if direct_tests
                    && (f.decode_kind == agyrs_core::workspace::IndexedDecodeKind::NonUtf8Auto
                        || f.stamp == FileChangeStamp::default())
                {
                    direct_tests = false;
                }
                truncated |= !verify_live_disk && f.fingerprint.len > MAX_SOURCE_FILE_BYTES;
                tasks.push(ExtractTask::from_indexed(f));
            }
            (tasks, count, truncated)
        };

        let mut missing_on_disk = 0usize;
        let (dirty_tasks, deleted_rels, resurrected_rels, maybe_ready_guard) = if verify_live_disk {
            // Probe live disk fingerprints and change stamps OUTSIDE both locks so lagged OS
            // watcher events and same-size/same-mtime rewrites cannot bypass Step 3.
            let probed = probe_live_states(candidates);
            if let CachedGraphSink::Reverse { reached, .. } = &mut sink {
                // Validate text already used for ranking. Later readers must
                // still check for writes that follow this graph probe.
                reached.verified.reserve(probed.len());
                for (task, live) in &probed {
                    if task.stamp != FileChangeStamp::default()
                        && task.ram_text.is_some()
                        && *live == Some((task.fingerprint, task.stamp))
                    {
                        reached.verified.insert(task.file_id, task.revision());
                    }
                }
            }
            let mut guard = cache_ext.inner.lock();
            if guard.is_stale(version) {
                return None;
            }
            let mut dirty = Vec::new();
            let mut deleted = Vec::new();
            let mut resurrected = Vec::new();
            for (mut task, live) in probed {
                match live {
                    None => {
                        disk_drift_detected = true;
                        missing_on_disk += 1;
                        if guard.files.contains_key(&task.rel_path)
                            || resolver.contains_known_file(&task.rel_path)
                        {
                            deleted.push(task.rel_path);
                        }
                    }
                    Some((fp, stamp)) => {
                        supported_truncated |= fp.len > MAX_SOURCE_FILE_BYTES;
                        if fp != task.fingerprint
                            || (task.stamp != FileChangeStamp::default() && stamp != task.stamp)
                        {
                            disk_drift_detected = true;
                        }
                        if !resolver.contains_known_file(&task.rel_path) {
                            resurrected.push(task.rel_path.clone());
                        }
                        match guard.files.get(&task.rel_path) {
                            Some(e) if e.matches_live(fp, stamp, task.catalog_version) => {}
                            Some(e) => {
                                // Always replace a stale entry, even if the filter would now skip it.
                                direct_tests = false;
                                if e.fingerprint == fp {
                                    task.force_disk_reparse = true;
                                }
                                dirty.push(task);
                            }
                            None => {
                                dirty.push(task);
                            }
                        }
                    }
                }
            }
            // Wait for every live probe: one stale file can require a full graph.
            if disk_drift_detected || supported_truncated || !resurrected.is_empty() {
                direct_tests = false;
            }
            if direct_tests {
                dirty.retain(|task| {
                    guard.non_test_versions.get(&task.file_id) != Some(&task.revision())
                });
            }
            if disk_drift_detected
                || !dirty.is_empty()
                || !deleted.is_empty()
                || !resurrected.is_empty()
            {
                guard.rendered_cache.clear();
            }
            if dirty.is_empty() && deleted.is_empty() && resurrected.is_empty() {
                (dirty, deleted, resurrected, Some(guard))
            } else {
                drop(guard);
                (dirty, deleted, resurrected, None)
            }
        } else {
            let guard = cache_ext.inner.lock();
            if guard.is_stale(version) {
                return None;
            }
            let dirty = guard.filter_dirty_tasks(candidates);
            if dirty.is_empty() {
                (dirty, Vec::new(), Vec::new(), Some(guard))
            } else {
                drop(guard);
                (dirty, Vec::new(), Vec::new(), None)
            }
        };

        let mut ready = if let Some(guard) = maybe_ready_guard {
            guard
        } else {
            let (effective_resolver, reresolved_importers) = if !deleted_rels.is_empty()
                || !resurrected_rels.is_empty()
            {
                let deleted_set: HashSet<&str> = deleted_rels.iter().map(String::as_str).collect();
                let mut updated_known = resolver.known_files().clone();
                for del in &deleted_rels {
                    updated_known.remove(del);
                }
                for res in &resurrected_rels {
                    updated_known.insert(res.clone());
                }
                let new_res = Arc::new(resolver.with_updated_known_files(updated_known));
                let importer_items: Vec<(String, Arc<[ImportedModule]>)> = {
                    let guard = cache_ext.inner.lock();
                    if guard.is_stale(version) {
                        return None;
                    }
                    if !resurrected_rels.is_empty() {
                        guard
                            .files
                            .iter()
                            .filter(|(rel, _)| !deleted_set.contains(rel.as_str()))
                            .map(|(rel, e)| (rel.clone(), Arc::clone(&e.imports)))
                            .collect()
                    } else {
                        let mut seen = HashSet::new();
                        let mut items = Vec::new();
                        for del in &deleted_rels {
                            if let Some(importers) = guard.graph.reverse_edges.get(del) {
                                for imp in importers {
                                    if !deleted_set.contains(imp.as_str())
                                        && seen.insert(imp.clone())
                                        && let Some(e) = guard.files.get(imp)
                                    {
                                        items.push((imp.clone(), Arc::clone(&e.imports)));
                                    }
                                }
                            }
                        }
                        items
                    }
                };
                let recomputed: Vec<(String, Arc<[ImportedModule]>, ResolvedFileEdges)> =
                    importer_items
                        .into_iter()
                        .map(|(rel, imports)| {
                            let edges =
                                resolve_imports_to_edges(&rel, &imports, new_res.as_ref(), true);
                            (rel, imports, edges)
                        })
                        .collect();
                (Some(new_res), Some(recomputed))
            } else {
                (None, None)
            };

            let (dirty_tasks, non_tests) = if direct_tests {
                #[cfg(test)]
                snapshot_tests::TEST_FILTER_SCANS.set(dirty_tasks.len());
                partition_test_importers(dirty_tasks)
            } else {
                (dirty_tasks, Vec::new())
            };
            let active_resolver = effective_resolver.as_ref().unwrap_or(&resolver);
            let fresh = extract_dirty_tasks(
                &dirty_tasks,
                ast_analyzer,
                active_resolver.as_ref(),
                repo,
                engine,
            );
            let mut reacquired = cache_ext.inner.lock();
            if !reacquired.accepts_batch(version, &fresh)
                || (effective_resolver.is_some() && version.file_count != reacquired.files.len())
            {
                return None;
            }
            for del in &deleted_rels {
                reacquired.remove_file_edges(del);
            }
            let mut dropped_stale_importer = false;
            if let Some(recomputed) = reresolved_importers {
                for (rel, snap_imports, new_edges) in recomputed {
                    if reacquired
                        .files
                        .get(&rel)
                        .is_some_and(|e| Arc::ptr_eq(&e.imports, &snap_imports))
                    {
                        reacquired.apply_recomputed_edges(&rel, new_edges);
                    } else if reacquired.files.contains_key(&rel) {
                        reacquired.remove_file_edges(&rel);
                        dropped_stale_importer = true;
                    }
                }
            }
            if !deleted_rels.is_empty() {
                let stale_importers: Vec<String> = deleted_rels
                    .iter()
                    .filter_map(|del| reacquired.graph.reverse_edges.get(del))
                    .flat_map(|importers| importers.iter().cloned())
                    .collect();
                for imp in stale_importers {
                    reacquired.remove_file_edges(&imp);
                    dropped_stale_importer = true;
                }
            }
            if let Some(new_res) = effective_resolver {
                reacquired.resolver = Some(new_res);
                reacquired.resolver_epoch = reacquired.resolver_epoch.wrapping_add(1);
                for del in &deleted_rels {
                    reacquired.resolver_pruned_files.insert(del.clone());
                }
                for res in &resurrected_rels {
                    reacquired.resolver_pruned_files.remove(res);
                }
            }
            let (transient, deleted_in_fresh) = reacquired.apply_extracted_entries(fresh);
            if deleted_in_fresh {
                reacquired.invalidate_graph();
                return None;
            }
            reacquired.non_test_versions.extend(non_tests);
            incomplete_sync = transient || dropped_stale_importer;
            if disk_drift_detected
                || incomplete_sync
                || !deleted_rels.is_empty()
                || !resurrected_rels.is_empty()
            {
                reacquired.invalidate_graph();
            }
            reacquired
        };

        // Reuse individual file edges just like a forward query. A partial fill
        // must not mark the graph complete for pack, repo-map or other readers.
        if direct_tests && let CachedGraphSink::Reverse { reached, .. } = sink {
            let graph = Arc::clone(&ready.graph);
            drop(ready);
            reached.distances =
                super::graph::reverse_distances(&focus_files, &graph.reverse_edges, 1);
            // Only a file with a local import can be a transitive dependent.
            reached.other_sources = graph
                .forward_edges
                .keys()
                .filter(|path| !reached.distances.contains_key(*path))
                .cloned()
                .collect();
            reached.scan_truncated = focus_truncated || incomplete_sync;
            return Some(ToolOutput::ok(""));
        }

        // Publish the sorted file list and coverage together. While the lock is
        // released, replacements bump the epoch and new cold fills grow the map.
        if ready.file_list_dirty {
            let before_sort = ready.version(snap);
            let mut files: Vec<_> = ready.files.keys().cloned().collect();
            drop(ready);
            files.sort_unstable();
            ready = cache_ext.inner.lock();
            if ready.is_stale(before_sort) || ready.files.len() != before_sort.file_count {
                return None;
            }
            if ready.file_list_dirty {
                Arc::make_mut(&mut ready.graph).all_files = files;
                ready.file_list_dirty = false;
            }
        }
        ready.finish_full_sync(
            snap.content,
            supported_count.saturating_sub(missing_on_disk),
            supported_truncated || incomplete_sync,
            !incomplete_sync,
        );
        ready
    } else {
        cache
    };

    if verify_live_disk
        && !disk_drift_detected
        && !extra_configs_stale
        && !incomplete_sync
        && matches!(sink, CachedGraphSink::Render)
        && cache.rendered_generation == snap.content
        && cache.catalog_generation == snap.catalog
        && cache.manifest_generation == snap.manifest
        && let Some(cached_out) = cache.rendered_cache.get(&render_key).cloned()
    {
        drop(cache);
        return Some(Report::complete(cached_out).into_output());
    }

    // All sinks read one immutable publication, including the companion maps
    // needed for cycle detection and external imports.
    let version = cache.version(snap);
    let graph = Arc::clone(&cache.graph);
    let render_edges = Arc::clone(&cache.render_edges);
    drop(cache);

    #[cfg(test)]
    snapshot_tests::after_snapshot();

    match sink {
        CachedGraphSink::Reverse { reached, .. } => {
            drop(render_edges);
            reached.distances =
                super::graph::reverse_distances(&focus_files, &graph.reverse_edges, opts.depth);
            reached.scan_truncated = graph.scan_truncated || focus_truncated;
            return Some(ToolOutput::ok(""));
        }
        CachedGraphSink::FullSnapshot(slot) => {
            *slot = Some(graph);
            return Some(ToolOutput::ok(""));
        }
        CachedGraphSink::Render => {}
    }

    let output = render_dep_graph(
        opts,
        &focus_files,
        &focus_set,
        focus_truncated,
        graph.scan_truncated,
        render_edges.view(&graph),
    );
    if output.coverage.complete() && !incomplete_sync && !disk_drift_detected {
        cache_ext.store_rendered_if_current(version, render_key, output.text.clone());
    }
    Some(output.into_output())
}

#[cfg(test)]
mod tests {
    use super::super::cache_state::{
        CachedFileEntry, DepGraphCacheState, MAX_RENDERED_GRAPH_CACHE,
    };
    use super::*;
    use agyrs_core::OutlineSymbol;
    use agyrs_core::workspace::FileFingerprint;
    use parking_lot::Mutex;
    use std::fs;
    use std::time::Duration;

    pub(super) struct DummyImportAnalyzer;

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
                        alias: None,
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

    pub(super) fn make_dep_opts(
        canon_root: &Path,
        raw_path: &str,
        direction: DepDirection,
    ) -> DepGraphOpts {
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
    fn empty_focus_distinguishes_an_exhausted_walk_from_a_complete_scan() {
        let workspace = crate::tests::TempDirGuard::new("dep-empty");
        workspace.write("docs/readme.md", "no sources here\n");
        let root = canonicalize_best_effort(workspace.path());
        let opts = make_dep_opts(&root, "docs", DepDirection::Both);
        let engine = WorkspaceEngine::new_default();
        let warm = try_execute_dep_graph_cached(&opts, &DummyImportAnalyzer, &engine).unwrap();
        let cold = super::super::execute_disk_graph(opts, &DummyImportAnalyzer, None);
        assert_eq!(cold, warm);
        assert_eq!(cold.structured_content.unwrap()["complete"], true);

        workspace.write("docs/a.ts", "export const a = 1;\n");
        let mut expired = make_dep_opts(&root, "docs", DepDirection::Both);
        expired.deadline = Instant::now();
        let out = super::super::execute_disk_graph(expired, &DummyImportAnalyzer, None);
        assert!(
            !out.is_error && out.text.contains("scan capped"),
            "{}",
            out.text
        );
        let meta = out.structured_content.unwrap();
        assert_eq!(meta["complete"], false);
        assert_eq!(meta["scan_complete"], false);
        assert_eq!(meta["reasons"], serde_json::json!(["scan_limit"]));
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
                st.graph
                    .forward_edges
                    .get("a.ts")
                    .is_some_and(|s| s.contains("c.ts") && !s.contains("b.ts"))
            );
            assert!(
                st.graph
                    .reverse_edges
                    .get("c.ts")
                    .is_some_and(|r| r.contains("a.ts"))
            );
            assert!(!st.graph.reverse_edges.contains_key("b.ts"));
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
                st.graph
                    .forward_edges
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
        st.store_rendered("k".to_string(), "gen-2-output".to_string(), 2, 1, 1, 0);

        assert!(!st.prepare_render_generation(1));
        assert_eq!(st.rendered_generation, 2);
        st.store_rendered(
            "k".to_string(),
            "stale-gen-1-output".to_string(),
            1,
            1,
            1,
            0,
        );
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
        assert_eq!(hit.structured_content, fresh_deps.structured_content);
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
            resolver_epoch: 7,
            rendered_generation: 35,
            ..DepGraphCacheState::default()
        };

        assert!(!st.is_stale_writeback(10, 20, 35, 7));
        assert!(!st.is_stale_writeback(10, 20, 40, 7));

        // Each independent generation or resolver_epoch check triggers staleness on mismatch.
        assert!(st.is_stale_writeback(9, 20, 40, 7));
        assert!(st.is_stale_writeback(11, 20, 40, 7));
        assert!(st.is_stale_writeback(10, 19, 40, 7));
        assert!(st.is_stale_writeback(10, 21, 40, 7));
        assert!(st.is_stale_writeback(10, 20, 34, 7));
        assert!(st.is_stale_writeback(10, 20, 40, 6));
        assert!(st.is_stale_writeback(10, 20, 40, 8));

        let synced_higher = DepGraphCacheState {
            catalog_generation: 10,
            manifest_generation: 20,
            synced_content_generation: 31,
            resolver_epoch: 7,
            rendered_generation: 25,
            ..DepGraphCacheState::default()
        };
        assert!(!synced_higher.is_stale_writeback(10, 20, 31, 7));
        assert!(synced_higher.is_stale_writeback(10, 20, 30, 7));
    }

    #[test]
    fn prepare_render_generation_and_store_rendered_cover_all_guards() {
        let mut st = DepGraphCacheState {
            catalog_generation: 2,
            manifest_generation: 3,
            synced_content_generation: 5,
            resolver_epoch: 4,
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

        // Same generation and resolver_epoch succeeds and preserves existing rendered_cache entries.
        st.store_rendered("k".into(), "gen5".into(), 5, 2, 3, 4);
        assert_eq!(st.rendered_cache.get("k").map(String::as_str), Some("gen5"));
        assert!(st.prepare_render_generation(5));
        assert_eq!(st.rendered_cache.get("k").map(String::as_str), Some("gen5"));

        // Mismatched generation or resolver_epoch fields in `store_rendered` must drop stale outputs.
        st.store_rendered("bad_cat".into(), "x".into(), 5, 1, 3, 4);
        st.store_rendered("bad_man".into(), "x".into(), 5, 2, 4, 4);
        st.store_rendered("bad_gen".into(), "x".into(), 6, 2, 3, 4);
        st.store_rendered("bad_epoch".into(), "x".into(), 5, 2, 3, 3);
        assert_eq!(st.rendered_cache.len(), 1);

        // `rendered_generation > content_gen` rejects cleanly.
        assert!(!st.prepare_render_generation(4));
        assert_eq!(st.rendered_generation, 5);

        // Filling up to MAX_RENDERED_GRAPH_CACHE keeps entries; exceeding clears before inserting.
        for i in 0..(MAX_RENDERED_GRAPH_CACHE - 1) {
            st.store_rendered(format!("fill_{i}"), format!("v_{i}"), 5, 2, 3, 4);
        }
        assert_eq!(st.rendered_cache.len(), MAX_RENDERED_GRAPH_CACHE);
        st.store_rendered("overflow".into(), "v_over".into(), 5, 2, 3, 4);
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

        // A manifest can appear before the watcher advances either generation.
        fs::write(canon.join("tsconfig.json"), "{}").unwrap();
        assert!(cache_ext.cached_resolver_if_fresh(cat, man).is_none());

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
            stamp: FileChangeStamp::default(),
            catalog_version: 1,
            imports: Arc::from([]),
            edges: Arc::new(ResolvedFileEdges {
                locals: BTreeSet::from(["b.ts".to_string()]),
                cycle_locals: BTreeSet::from(["b.ts".to_string()]),
                externals: BTreeSet::from(["pkg-a".to_string()]),
            }),
        };
        let entry_c = CachedFileEntry {
            fingerprint: FileFingerprint {
                len: 12,
                mtime_ns: 2,
            },
            stamp: FileChangeStamp::default(),
            catalog_version: 1,
            imports: Arc::from([]),
            edges: Arc::new(ResolvedFileEdges {
                locals: BTreeSet::from(["b.ts".to_string()]),
                cycle_locals: BTreeSet::new(),
                externals: BTreeSet::new(),
            }),
        };
        st.insert_file_edges("a.ts".to_string(), entry_a);
        st.insert_file_edges("c.ts".to_string(), entry_c);
        assert_eq!(
            st.graph.reverse_edges.get("b.ts").map(|s| s.len()),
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
        assert!(st.graph.forward_edges.contains_key("a.ts"));

        // Clearing edges via `apply_recomputed_edges` removes empty map entries & prunes reverse_edges.
        st.apply_recomputed_edges("a.ts", ResolvedFileEdges::default());
        assert!(!st.graph.forward_edges.contains_key("a.ts"));
        assert!(!st.render_edges.cycle_forward_edges.contains_key("a.ts"));
        assert!(!st.render_edges.external_edges.contains_key("a.ts"));
        assert_eq!(
            st.graph.reverse_edges.get("b.ts"),
            Some(&BTreeSet::from(["c.ts".to_string()]))
        );

        // Removing the remaining importer deletes the empty `reverse_edges["b.ts"]` bucket too.
        st.remove_file_edges("c.ts");
        assert!(!st.files.contains_key("c.ts"));
        assert!(!st.graph.forward_edges.contains_key("c.ts"));
        assert!(!st.graph.reverse_edges.contains_key("b.ts"));
    }

    #[test]
    fn concurrent_same_generation_resolver_rebuild_rejects_stale_writeback() {
        let parent = crate::tests::TempDirGuard::new("dep-same-gen-resolver-race");
        parent.write("repo/tsconfig.json", r#"{"extends":"../base.json"}"#);
        parent.write("repo/app.ts", "import '@app/target';\n");
        parent.write("repo/v1/target.ts", "export const v = 1;\n");
        parent.write("repo/v2/target.ts", "export const v = 2;\n");
        let base_cfg = parent.path().join("base.json");
        let write_base = |dir: &str| {
            fs::write(
                &base_cfg,
                format!(
                    r#"{{"compilerOptions":{{"baseUrl":".","paths":{{"@app/*":["{dir}/*"]}}}}}}"#
                ),
            )
            .expect("write external base config");
        };
        write_base("v1");
        let before_mtime = fs::metadata(&base_cfg).unwrap().modified().unwrap();

        let canon_repo = canonicalize_best_effort(&parent.path().join("repo"));
        let engine = Arc::new(WorkspaceEngine::new_default());
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        let analyzer = Arc::new(StagedImportAnalyzer::new(
            "@app/target",
            entered_tx,
            resume_rx,
        ));

        let stale_thread = {
            let (root, engine, analyzer) = (
                canon_repo.clone(),
                Arc::clone(&engine),
                Arc::clone(&analyzer),
            );
            std::thread::spawn(move || {
                try_execute_dep_graph_cached(
                    &make_dep_opts(&root, "app.ts", DepDirection::Deps),
                    analyzer.as_ref(),
                    engine.as_ref(),
                )
            })
        };
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("stale thread should pause during extraction under resolver v1");

        let repo = engine.get_or_create_repo(&canon_repo);
        let cache_ext = repo.dep_graph_extension(CachedRepoDepGraph::new);
        let (cat_before, man_before, cont_before) = {
            let st = repo.read_state();
            (
                st.catalog_generation,
                st.manifest_generation,
                st.content_generation,
            )
        };
        let epoch_before = cache_ext.inner.lock().resolver_epoch;

        // Same-size, same-mtime edit to an external extended config keeps repo generations fixed.
        write_base("v2");
        fs::File::options()
            .write(true)
            .open(&base_cfg)
            .unwrap()
            .set_modified(before_mtime)
            .unwrap();

        let fresh = try_execute_dep_graph_cached(
            &make_dep_opts(&canon_repo, "app.ts", DepDirection::Deps),
            analyzer.as_ref(),
            engine.as_ref(),
        )
        .expect("fresh thread should rebuild resolver and resolve v2");
        assert!(
            !fresh.is_error
                && fresh.text.contains("v2/target.ts")
                && !fresh.text.contains("v1/target.ts"),
            "{}",
            fresh.text
        );

        {
            let st = repo.read_state();
            assert_eq!(st.catalog_generation, cat_before);
            assert_eq!(st.manifest_generation, man_before);
            assert_eq!(st.content_generation, cont_before);
        }
        let epoch_after = cache_ext.inner.lock().resolver_epoch;
        assert!(
            epoch_after > epoch_before,
            "resolver_epoch should advance on same-generation external config rebuild"
        );

        resume_tx.send(()).expect("resume stale thread");
        assert!(
            stale_thread.join().expect("join stale thread").is_none(),
            "stale thread must abort writeback after resolver_epoch advanced"
        );

        let st = cache_ext.inner.lock();
        assert_eq!(st.resolver_epoch, epoch_after);
        assert!(
            st.graph
                .forward_edges
                .get("app.ts")
                .is_some_and(
                    |edges| edges.contains("v2/target.ts") && !edges.contains("v1/target.ts")
                ),
            "stale writeback must not poison forward_edges: {:?}",
            st.graph.forward_edges
        );
        assert!(
            st.rendered_cache
                .values()
                .all(|rendered| !rendered.contains("v1/target.ts")),
            "stale writeback must not poison rendered_cache"
        );
    }

    #[test]
    fn pruned_file_reappearing_on_disk_invalidates_deps_resolver() {
        let (root, canon) = make_staged_fixture("dep-pruned-resurrect-deps");
        let engine = WorkspaceEngine::new_default();
        let analyzer = DummyImportAnalyzer;

        let initial = try_execute_dep_graph_cached(
            &make_dep_opts(&canon, "a.ts", DepDirection::Both),
            &analyzer,
            &engine,
        )
        .expect("initial Both");
        assert!(initial.text.contains("b.ts"), "{}", initial.text);

        // Simulate Step 3 having pruned a transiently missing `b.ts` from `resolver` while
        // `RepoState` generations remained unchanged, then `b.ts` reappearing on disk.
        let repo = engine.get_or_create_repo(&canon);
        let cache_ext = repo.dep_graph_extension(CachedRepoDepGraph::new);
        {
            let mut st = cache_ext.inner.lock();
            let mut known = st.resolver.as_ref().unwrap().known_files().clone();
            known.remove("b.ts");
            let pruned = Arc::new(
                st.resolver
                    .as_ref()
                    .unwrap()
                    .with_updated_known_files(known),
            );
            st.resolver = Some(pruned);
            st.resolver_epoch = st.resolver_epoch.wrapping_add(1);
            st.resolver_pruned_files.insert("b.ts".to_string());
            st.apply_recomputed_edges("a.ts", ResolvedFileEdges::default());
            st.rendered_cache.clear();
        }

        let recovered = try_execute_dep_graph_cached(
            &make_dep_opts(&canon, "a.ts", DepDirection::Deps),
            &analyzer,
            &engine,
        )
        .expect("Deps after b.ts reappeared");
        assert!(
            recovered.text.contains("b.ts"),
            "Deps must rebuild resolver when transiently pruned file reappears:\n{}",
            recovered.text
        );
        assert!(
            cache_ext.inner.lock().resolver_pruned_files.is_empty(),
            "rebuilt resolver should clear resolver_pruned_files"
        );

        let _ = fs::remove_dir_all(&root);
    }
}
