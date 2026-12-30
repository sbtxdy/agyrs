//! Cached dependency graph refresh and query execution.

#[cfg(test)]
use super::snapshot_tests;
use super::{
    AstAnalyzer, BTreeMap, BTreeSet, BuiltDependencyGraph, CachedDepsContext, CachedGraphQuery,
    CachedGraphResult, CachedRepoDepGraph, DepDirection, DepGraphOpts, ExtractTask,
    FileChangeStamp, FocusResolveOutcome, GenerationSnapshot, HashMap, HashSet, ImportResolver,
    ImportedModule, Instant, MAX_SCAN_FILES, MAX_SOURCE_FILE_BYTES, Path, PathBuf, RepoHandle,
    Report, ResolvedFileEdges, WorkspaceEngine, extract_dirty_tasks, is_dep_graph_manifest_rel,
    is_dep_graph_source_path, is_posix_path_in_dir, is_test_path, partition_test_importers,
    probe_live_states, render_dep_graph, resolve_focus_paths, resolve_imports_to_edges,
    resolver_inputs_stale, snapshot_manifest_fingerprints, walk_repo_files,
};
use crate::dep_graph::{MAX_FOCUS_FILES, ReverseDependents, empty_focus_report, graph};

use rayon::prelude::*;
use std::sync::Arc;
// The test inventory already synchronized its exact root. A second sync on
// unwatched roots would repeat the entire disk walk within the same request.
pub(crate) fn execute_on_synced_repo(
    opts: &DepGraphOpts,
    ast_analyzer: &dyn AstAnalyzer,
    engine: &WorkspaceEngine,
    repo: &RepoHandle,
    query: CachedGraphQuery,
) -> Option<CachedGraphResult> {
    #[cfg(test)]
    let _ = crate::diff_impact::run_post_sync_test_hook(repo.root());

    let state = repo.read_state();
    if !state.has_healthy_catalog() {
        return None;
    }

    let is_reverse = matches!(query, CachedGraphQuery::Reverse { .. });
    let mut reverse_result = ReverseDependents::default();

    // Step 1: Resolve & validate focus paths strictly against disk + live catalog, falling
    // back to a direct disk walk when an explicit hidden/ignored directory has source files.
    let (focus_files, focus_truncated) = if matches!(query, CachedGraphQuery::FullSnapshot) {
        (Vec::new(), false)
    } else {
        let mut found_outside_catalog = false;
        let focus_cap = if matches!(query, CachedGraphQuery::Reverse { .. }) {
            MAX_SCAN_FILES
        } else {
            MAX_FOCUS_FILES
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
                    return (!is_reverse)
                        .then(|| CachedGraphResult::Render(empty_focus_report(opts, false)));
                }
                (files, truncated)
            }
            FocusResolveOutcome::Done(_out) => return None,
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

    let (focus_set, render_key) = if matches!(query, CachedGraphQuery::Render { .. }) {
        let key = format!(
            "{:?}|{}|{}|{}|{}|{:?}|{:?}|{}|{:?}",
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
            && matches!(query, CachedGraphQuery::Render { .. })
            && cache.rendered_generation == snap.content
            && cache.catalog_generation == snap.catalog
            && cache.manifest_generation == snap.manifest
            && let Some(cached_out) = cache.rendered_cache.get(&render_key).cloned()
        {
            drop(cache);
            return Some(CachedGraphResult::Render(Report::complete(cached_out)));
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
            || prev_resolver
                .as_ref()
                .is_none_or(|prev| prev.has_workspace_patterns())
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
                let resolver = ImportResolver::build(&opts.root, known_files);
                if !resolver.cacheable {
                    // Retry on the disk path without publishing unverified edges.
                    return None;
                }
                (Arc::new(resolver), Some(fps))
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
    if opts.direction == DepDirection::Deps
        && matches!(
            query,
            CachedGraphQuery::Render {
                expand_projects: false
            }
        )
    {
        drop(cache);
        return execute_cached_deps(CachedDepsContext {
            opts,
            ast_analyzer,
            engine,
            repo,
            cache_ext: &cache_ext,
            snap,
            focus_files,
            focus_set,
            focus_truncated,
            verify_live_disk,
            watcher_active,
            render_key,
        });
    }

    let version = cache.version(snap);
    if cache.is_stale(version) {
        return None;
    }

    // Step 3: Incrementally update ONLY dirty or unextracted files required by `opts.direction`.
    // Strict invariant: NEVER hold `state` or `cache` across `rayon::par_iter()`, preventing
    // global-pool work-stealing self-deadlocks when concurrent requests hit the same repository.
    let resolver = Arc::clone(cache.resolver.as_ref()?);

    let mut direct_tests = !cache.full_graph_built
        && !resolver.has_scoped_ts_paths()
        && verify_live_disk
        && matches!(query, CachedGraphQuery::Reverse { direct_tests: true });
    let need_full_sync = !cache.full_graph_built
        || cache.synced_content_generation != snap.content
        || verify_live_disk;
    let mut incomplete_sync = false;
    let mut disk_drift_detected = false;

    let cache = if need_full_sync {
        // Drop `cache` BEFORE reading `repo.read_state()` so locks are never nested.
        drop(cache);

        let (candidates, supported_count, mut supported_truncated) = {
            let token = engine.ast_cache().read_token();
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
                tasks.push(ExtractTask::from_indexed(f, token));
            }
            (tasks, count, truncated)
        };

        let mut missing_on_disk = 0usize;
        let (dirty_tasks, deleted_rels, resurrected_rels, maybe_ready_guard) = if verify_live_disk {
            // Probe live disk fingerprints and change stamps OUTSIDE both locks so lagged OS
            // watcher events and same-size/same-mtime rewrites cannot bypass Step 3.
            let probed = probe_live_states(candidates);
            if is_reverse {
                // Validate text already used for ranking. Later readers must
                // still check for writes that follow this graph probe.
                reverse_result.verified.reserve(probed.len());
                for (task, live) in &probed {
                    if task.file.stamp != FileChangeStamp::default()
                        && task.file.text.is_some()
                        && *live == Some((task.file.fingerprint, task.file.stamp))
                    {
                        reverse_result
                            .verified
                            .insert(task.file.id, task.revision());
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
                        if guard.files.contains_key(&task.file.rel_posix)
                            || resolver.contains_known_file(&task.file.rel_posix)
                        {
                            deleted.push(task.file.rel_posix);
                        }
                    }
                    Some((fp, stamp)) => {
                        supported_truncated |= fp.len > MAX_SOURCE_FILE_BYTES;
                        disk_drift_detected |= task.catalog_drift(fp, stamp);
                        if !resolver.contains_known_file(&task.file.rel_posix) {
                            resurrected.push(task.file.rel_posix.clone());
                        }
                        match guard.files.get(&task.file.rel_posix) {
                            Some(e) if e.matches_live(fp, stamp, task.file.version) => {
                                if !e.stamp_stable_at_read {
                                    dirty.push(task);
                                }
                            }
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
                    guard.non_test_versions.get(&task.file.id) != Some(&task.revision())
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

        let ready = if let Some(guard) = maybe_ready_guard {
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
        // must not mark the graph complete for pack or other readers.
        if direct_tests && is_reverse {
            let graph = Arc::clone(&ready.graph);
            drop(ready);
            reverse_result.distances =
                graph::reverse_distances(&focus_files, &graph.reverse_edges, &graph.projects, 1);
            // Only a file with a local import can be a transitive dependent.
            reverse_result.other_sources = graph
                .forward_edges
                .keys()
                .filter(|path| !reverse_result.distances.contains_key(*path))
                .cloned()
                .collect();
            reverse_result.scan_truncated = focus_truncated || incomplete_sync;
            return Some(CachedGraphResult::Reverse(reverse_result));
        }

        cache_ext.publish_snapshot(
            ready,
            snap,
            supported_count.saturating_sub(missing_on_disk),
            supported_truncated || incomplete_sync,
            !incomplete_sync,
        )?
    } else {
        cache
    };

    if verify_live_disk
        && !disk_drift_detected
        && !extra_configs_stale
        && !incomplete_sync
        && matches!(query, CachedGraphQuery::Render { .. })
        && cache.rendered_generation == snap.content
        && cache.catalog_generation == snap.catalog
        && cache.manifest_generation == snap.manifest
        && let Some(cached_out) = cache.rendered_cache.get(&render_key).cloned()
    {
        drop(cache);
        return Some(CachedGraphResult::Render(Report::complete(cached_out)));
    }

    // All sinks read one immutable publication, including the companion maps
    // needed for cycle detection and external imports.
    let version = cache.version(snap);
    let graph = Arc::clone(&cache.graph);
    let render_edges = Arc::clone(&cache.render_edges);
    drop(cache);

    #[cfg(test)]
    snapshot_tests::after_snapshot();

    match query {
        CachedGraphQuery::Reverse { .. } => {
            drop(render_edges);
            reverse_result.distances = graph::reverse_distances(
                &focus_files,
                &graph.reverse_edges,
                &graph.projects,
                opts.depth,
            );
            reverse_result.scan_truncated = graph.scan_truncated || focus_truncated;
            Some(CachedGraphResult::Reverse(reverse_result))
        }
        CachedGraphQuery::FullSnapshot => Some(CachedGraphResult::FullSnapshot(graph)),
        CachedGraphQuery::Render { .. } => {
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
            Some(CachedGraphResult::Render(output))
        }
    }
}

/// Executes the dependency-only query against an already synchronized repository cache.
///
/// Keeping this traversal separate from full-graph synchronization makes the two paths'
/// invariants explicit. The dependency-only path may parse a bounded frontier, while the
/// full-graph path below must publish a complete immutable snapshot.
fn execute_cached_deps(ctx: CachedDepsContext<'_>) -> Option<CachedGraphResult> {
    let CachedDepsContext {
        opts,
        ast_analyzer,
        engine,
        repo,
        cache_ext,
        snap,
        focus_files,
        focus_set,
        focus_truncated,
        verify_live_disk,
        watcher_active,
        render_key,
    } = ctx;
    let cache = cache_ext.inner.lock();
    let mut version = cache.version(snap);
    if cache.is_stale(version) {
        return None;
    }
    let resolver = Arc::clone(cache.resolver.as_ref()?);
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
            let token = engine.ast_cache().read_token();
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
                candidate_tasks.push(ExtractTask::from_indexed(f, token));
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
                        deleted.push(task.file.rel_posix);
                    }
                    Some((fp, stamp)) => {
                        disk_drift_detected |= task.catalog_drift(fp, stamp);
                        match cache.files.get(&task.file.rel_posix) {
                            Some(e) if e.matches_live(fp, stamp, task.file.version) => {
                                if !e.stamp_stable_at_read {
                                    dirty.push(task);
                                }
                            }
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
                    Some((
                        rel,
                        entry.fingerprint.len,
                        Arc::clone(&entry.edges),
                        Arc::clone(&entry.imports),
                    ))
                })
                .collect()
        };

        // Walk only the captured frontier. Do not hold the cache while filtering
        // tests, following dependencies, or constructing the query's subgraph.
        let mut next_frontier = Vec::new();
        for (rel, len, edges, imports) in batch {
            if resolver.needs_ts_project(&rel, &imports) {
                return execute_on_synced_repo(
                    opts,
                    ast_analyzer,
                    engine,
                    repo,
                    CachedGraphQuery::Render {
                        expand_projects: true,
                    },
                );
            }
            scan_truncated |= len > MAX_SOURCE_FILE_BYTES;
            for dst in &edges.locals {
                if !parsed.contains(dst) && (!opts.exclude_tests || !is_test_path(Path::new(dst))) {
                    next_frontier.push(dst.clone());
                }
            }
            if opts.include_external && focus_set.contains(&rel) && !edges.externals.is_empty() {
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
                    crate::workspace_io::regular_file_fingerprint(&repo.root().join(dst)).is_none()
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
        projects: Default::default(),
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
    Some(CachedGraphResult::Render(output))
}
