//! Incremental dirty-path classification and atomic in-place state application.

use super::ast_cache::FileFingerprint;
use super::catalog::{LoadedFileContent, MAX_WALK_DEPTH, read_and_decode_for_index};
use super::repo::{
    IndexedDecodeKind, IndexedFile, MAX_INDEXED_FILES, RepoHandle, RepoState, abs_lookup_key,
    cmp_dfs_posix, is_agy_transient_file, is_manifest_rel_path, normalize_event_path, symlink_key,
};
use super::repo_watch::in_pruned_directory;
use super::sync::{
    RuleProbe, batch_update_trigrams_on_sync_pool, hold_local_rules, run_on_sync_pool,
};
use crate::ignore_rules::repo_walk_with_overrides;
use crate::paths::rel_posix_under;
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

struct PendingUpdate {
    idx: usize,
    file_id: u32,
    rel_posix: String,
    abs_path: PathBuf,
    new_fp: FileFingerprint,
    load_content: bool,
}

impl PendingUpdate {
    fn new_leaf(
        state: &RepoState,
        abs_path: PathBuf,
        rel: String,
        meta: &std::fs::Metadata,
    ) -> Option<Self> {
        if state.catalog_truncated
            || state.files.len() >= MAX_INDEXED_FILES
            || state.id_to_idx.contains_key(&state.next_file_id)
            || state.lookup_dir_idx(&rel).is_some()
        {
            return None;
        }
        if let Some((parent, _)) = rel.rsplit_once('/') {
            let idx = state.lookup_dir_idx(parent)?;
            if state.dirs[idx].rel_posix != parent {
                return None;
            }
        }
        let idx = state
            .files
            .binary_search_by(|f| cmp_dfs_posix(&f.rel_posix, &rel))
            .err()?;
        Some(Self {
            idx,
            file_id: state.next_file_id,
            load_content: state.content_loaded
                || state.search_scopes.iter().any(|s| s.matches(&rel)),
            rel_posix: rel,
            abs_path,
            new_fp: FileFingerprint::from_metadata(meta),
        })
    }

    /// The parent is already in the catalog, so it has passed the walk's custom directory
    /// predicate. The incremental matcher covers depth, hidden files and nested ignores.
    fn accepted_by_walk(
        &self,
        root: &Path,
        in_git_repo: bool,
        overrides: Arc<crate::ignore_rules::RootIgnore>,
    ) -> Option<bool> {
        let canonical = std::fs::canonicalize(&self.abs_path).ok()?;
        if rel_posix_under(root, &canonical)? != self.rel_posix {
            return None;
        }
        let mut held = Vec::new();
        let mut probes = Vec::new();
        for dir in Path::new(&self.rel_posix).ancestors().skip(1) {
            hold_local_rules(&root.join(dir), in_git_repo, &mut held, &mut probes);
        }
        if probes.iter().any(RuleProbe::blocked) {
            return None;
        }
        let builder =
            repo_walk_with_overrides(root, MAX_WALK_DEPTH, in_git_repo, overrides, |_| {});
        let mut matcher = builder.build_matchers().pop()?;
        let (matched, error) = matcher.matched_with_errors(&self.rel_posix, false);
        let name = self.rel_posix.rsplit('/').next()?;
        error
            .is_none()
            .then(|| !matched.is_ignore() && !is_agy_transient_file(name))
    }
}

impl RepoState {
    /// Insert into both orderings without re-normalizing every path or sorting the catalog.
    /// The caller updates the content, skip lists and postings in the same write transaction.
    fn insert_catalog_file(&mut self, idx: usize, file: IndexedFile) {
        let rank = self
            .lex_order_indices
            .partition_point(|&i| self.files[i].rel_posix < file.rel_posix);
        for pos in self
            .path_to_idx
            .values_mut()
            .chain(self.abs_to_idx.values_mut())
            .chain(self.id_to_idx.values_mut())
            .chain(self.lex_order_indices.iter_mut())
        {
            if *pos >= idx {
                *pos += 1;
            }
        }
        self.path_to_idx.insert(file.rel_posix.clone(), idx);
        self.abs_to_idx.insert(abs_lookup_key(&file.abs_path), idx);
        self.id_to_idx.insert(file.id, idx);
        self.next_file_id = file.id.wrapping_add(1).max(1);
        self.files.insert(idx, file);
        self.lex_order_indices.insert(rank, idx);
        self.lex_rank.push(0);
        for (rank, &i) in self.lex_order_indices.iter().enumerate() {
            self.lex_rank[i] = rank;
        }
    }
}

impl RepoHandle {
    /// Attempts to incrementally apply `dirty_paths`. Returns `true` if a full catalog diff is
    /// required (e.g. directory topology changed, or an addition needs a new parent directory).
    ///
    /// Runs metadata probing and file reading/decoding/trigram extraction OUTSIDE `state.write()`
    /// in parallel, then commits all updates, removals, and sharded trigram deltas atomically
    /// under a single brief write lock.
    #[cfg(test)]
    pub(super) fn apply_incremental_dirty_paths(&self, dirty_paths: &HashSet<PathBuf>) -> bool {
        self.apply_incremental_dirty_paths_with_retries(dirty_paths, dirty_paths, &HashMap::new())
    }

    pub(super) fn apply_incremental_dirty_paths_with_retries(
        &self,
        dirty_paths: &HashSet<PathBuf>,
        structural_dirty_paths: &HashSet<PathBuf>,
        due_attempts: &HashMap<PathBuf, u8>,
    ) -> bool {
        struct PendingRemove {
            file_id: u32,
            rel_posix: String,
            abs_path: PathBuf,
        }

        // Keep both spellings of a case-only rename until checked against the catalog.
        // Updates to the same file are deduplicated by ID below.
        let paths: Vec<_> = dirty_paths
            .iter()
            .map(|raw| {
                let norm = normalize_event_path(raw, &self.root);
                let key = abs_lookup_key(&norm);
                (norm, key)
            })
            .collect();

        let structural_keys: HashSet<PathBuf> = structural_dirty_paths
            .iter()
            .map(|raw_path| abs_lookup_key(&normalize_event_path(raw_path, &self.root)))
            .collect();

        // A child-only event can arrive before notice that a parent became a junction.
        // Check each containing directory once, before reading any indexed bytes.
        let parents: HashSet<_> = paths.iter().filter_map(|(path, _)| path.parent()).collect();
        for parent in parents {
            if parent != self.root {
                match std::fs::canonicalize(parent) {
                    Ok(canonical) if abs_lookup_key(&canonical) == abs_lookup_key(parent) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        // Some backends report only a child removal for a whole subtree.
                        let Some(rel) = rel_posix_under(&self.root, parent) else {
                            return true;
                        };
                        if self.state.read().lookup_dir_idx(&rel).is_some() {
                            return true;
                        }
                    }
                    _ => return true,
                }
            }
        }
        let stat = |(norm, key): (PathBuf, PathBuf)| {
            let meta = std::fs::symlink_metadata(&norm);
            (norm, key, meta)
        };
        let stat_results: Vec<_> = if paths.len() >= 4 {
            run_on_sync_pool(move || paths.into_par_iter().map(stat).collect())
        } else {
            paths.into_iter().map(stat).collect()
        };

        let root_key = abs_lookup_key(&self.root);
        let mut updates: Vec<PendingUpdate> = Vec::with_capacity(stat_results.len());
        let mut removals: Vec<PendingRemove> = Vec::new();
        let mut addition = None;
        let mut dir_mtimes = HashMap::new();
        let overrides = Arc::clone(&self.dirty.lock().directory_overrides);
        let content_loaded;
        let in_git_repo;

        // Pass 1: classify under a shared read lock without mutating `state.files`.
        // Deduplicate by ID so alternate spellings cannot create conflicting trigram updates.
        {
            let state = self.state.read();
            content_loaded = state.trigrams.is_some();
            in_git_repo = state.in_git_repo;
            let mut seen_update_ids: HashSet<u32> = HashSet::with_capacity(stat_results.len());
            let mut seen_remove_ids: HashSet<u32> = HashSet::new();

            for (norm, norm_key, result) in stat_results {
                let Some(rel) = rel_posix_under(&self.root, &norm) else {
                    return true;
                };
                let maybe_meta = match result {
                    Ok(meta) => Some(meta),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
                    Err(_) => return true,
                };
                let is_symlink = maybe_meta
                    .as_ref()
                    .is_some_and(|m| m.file_type().is_symlink());
                if is_symlink || (state.has_symlinks && state.traverses_symlink(&symlink_key(&rel)))
                {
                    // Links can be replaced or removed without any descendant event.
                    self.ast_cache.invalidate_path(&norm);
                    return true;
                }
                self.ast_cache.invalidate_canonical_path(&norm);

                let maybe_idx = state.abs_to_idx.get(&norm_key).copied();
                // Explicit invalidations can bypass the watcher filter. Do not require a
                // cataloged parent for a leaf beneath a directory the walk always prunes.
                if maybe_idx.is_none()
                    && in_pruned_directory(
                        &norm,
                        &rel,
                        maybe_meta.as_ref().is_some_and(|meta| meta.is_dir()),
                        &overrides,
                    )
                {
                    continue;
                }
                match maybe_meta {
                    Some(meta) if meta.is_file() => {
                        let Some(idx) = maybe_idx else {
                            if addition.is_some() {
                                return true;
                            }
                            addition = PendingUpdate::new_leaf(&state, norm, rel, &meta);
                            if addition.is_none() {
                                return true;
                            }
                            continue;
                        };
                        let f = &state.files[idx];
                        // A folded lookup may find an entry under its previous spelling.
                        // Rewalk when the in-repo relative casing changed (ignoring drive-letter case).
                        if rel != f.rel_posix {
                            return true;
                        }
                        if seen_remove_ids.contains(&f.id) {
                            return true;
                        }
                        if seen_update_ids.insert(f.id) {
                            updates.push(PendingUpdate {
                                idx,
                                file_id: f.id,
                                rel_posix: f.rel_posix.clone(),
                                abs_path: f.abs_path.clone(),
                                new_fp: FileFingerprint::from_metadata(&meta),
                                load_content: state.content_loaded
                                    || state.search_scopes.iter().any(|s| s.matches(&f.rel_posix)),
                            });
                        }
                    }
                    Some(meta) if meta.is_dir() => {
                        if norm_key == root_key {
                            continue;
                        }
                        let Some(idx) = state.lookup_dir_idx(&rel) else {
                            return true;
                        };
                        if structural_keys.contains(&norm_key) || state.dirs[idx].rel_posix != rel {
                            return true;
                        }
                        dir_mtimes.insert(idx, FileFingerprint::from_metadata(&meta).mtime_ns);
                    }
                    _ => {
                        if let Some(idx) = maybe_idx {
                            let f = &state.files[idx];
                            if seen_update_ids.contains(&f.id) {
                                return true;
                            }
                            if seen_remove_ids.insert(f.id) {
                                removals.push(PendingRemove {
                                    file_id: f.id,
                                    rel_posix: f.rel_posix.clone(),
                                    abs_path: f.abs_path.clone(),
                                });
                            }
                        } else if state.lookup_dir_idx(&rel).is_some() || rel.contains('~') {
                            // Deleted directory must purge `state.dirs` + subtree; a Windows 8.3
                            // short-name delete may not match tracked long names once removed.
                            return true;
                        }
                    }
                }
            }
        }

        // A single new leaf under a cataloged parent can use exactly the walk's matcher.
        // Mixed replacements need a coherent snapshot before any old fingerprint is changed.
        let mut insertion = None;
        if let Some(new) = addition {
            if !updates.is_empty() || !removals.is_empty() {
                return true;
            }
            let Some(accepted) = new.accepted_by_walk(&self.root, in_git_repo, overrides) else {
                return true;
            };
            if accepted {
                if let Some((parent, _)) = new.rel_posix.rsplit_once('/') {
                    let Some(idx) = self.state.read().lookup_dir_idx(parent) else {
                        return true;
                    };
                    let Ok(meta) = self.root.join(parent).symlink_metadata() else {
                        return true;
                    };
                    if !meta.is_dir() || meta.file_type().is_symlink() {
                        return true;
                    }
                    dir_mtimes.insert(idx, FileFingerprint::from_metadata(&meta).mtime_ns);
                }
                insertion = Some((
                    new.idx,
                    IndexedFile {
                        id: new.file_id,
                        rel_posix: new.rel_posix.clone(),
                        abs_path: new.abs_path.clone(),
                        fingerprint: new.new_fp,
                        stamp: Default::default(),
                        stamp_stable_at_read: false,
                        version: 0,
                        decode_kind: IndexedDecodeKind::Unloaded,
                        text: None,
                    },
                ));
                updates.push(new);
            }
        }

        // Pass 2: read, decode, and extract trigrams in parallel OUTSIDE `state.write()`.
        // Move the existing paths onto the pool and keep one result slot per update.
        let load = |update: &PendingUpdate| {
            update.load_content.then(|| {
                read_and_decode_for_index(&update.abs_path, &update.rel_posix, update.new_fp.len)
            })
        };
        let (updates, loaded_by_pos): (_, Vec<Option<LoadedFileContent>>) =
            if !content_loaded || !updates.iter().any(|update| update.load_content) {
                (updates, Vec::new())
            } else if updates.len() == 1 {
                let loaded = load(&updates[0]);
                (updates, vec![loaded])
            } else {
                run_on_sync_pool(move || {
                    let loaded = updates.par_iter().map(load).collect();
                    (updates, loaded)
                })
            };

        if self.watcher_root_changed() {
            return true;
        }
        // Pass 3: single brief write lock committing all updates, removals, and sharded trigrams.
        let mut resolved_paths: Vec<PathBuf> = Vec::new();
        let mut still_unreadable: Vec<PathBuf> = Vec::new();
        let schedule_retries = {
            let mut state = self.state.write();
            for (idx, mtime_ns) in dir_mtimes {
                state.dirs[idx].mtime_ns = mtime_ns;
            }
            if let Some((idx, file)) = insertion {
                state.insert_catalog_file(idx, file);
                state.catalog_generation += 1;
            }
            let mut removed_any = false;
            let mut content_changed = false;
            let mut manifest_changed = false;
            let mut tri_remove_ids: Vec<u32> = Vec::with_capacity(removals.len());
            let mut tri_upserts: Vec<(u32, Option<Vec<u32>>)> = Vec::with_capacity(updates.len());
            let mut budget_exceeded = false;

            let mut loaded_iter = loaded_by_pos.into_iter();
            for upd in updates {
                let loaded = loaded_iter.next().flatten();
                let Some(file) = state.files.get_mut(upd.idx) else {
                    continue;
                };
                if file.id != upd.file_id {
                    continue;
                }
                let old_bytes = file.text.as_ref().map_or(0, |t| t.len());
                file.stamp = Default::default();
                file.stamp_stable_at_read = false;
                let version = state.next_file_version;
                state.next_file_version = version.wrapping_add(1).max(1);
                state.files[upd.idx].version = version;
                state.disk_cache_exclusions.insert(upd.file_id);
                content_changed = true;
                if is_manifest_rel_path(&upd.rel_posix) {
                    manifest_changed = true;
                }

                if upd.load_content && !budget_exceeded {
                    let loaded = loaded.unwrap_or_else(|| {
                        read_and_decode_for_index(&upd.abs_path, &upd.rel_posix, upd.new_fp.len)
                    });
                    state.content_bytes = state.content_bytes.saturating_sub(old_bytes);
                    if loaded.decode_kind == IndexedDecodeKind::Unreadable {
                        // Never commit `new_fp` on a transient read/lock failure so the next
                        // sync retries reading the file once the lock clears.
                        state.files[upd.idx].fingerprint = FileFingerprint::INVALID;
                        state.files[upd.idx].decode_kind = IndexedDecodeKind::Unreadable;
                        state.files[upd.idx].text = None;
                        tri_remove_ids.push(upd.file_id);
                        still_unreadable.push(upd.abs_path);
                        continue;
                    }
                    resolved_paths.push(upd.abs_path);
                    state.files[upd.idx].fingerprint = loaded.fingerprint.unwrap_or(upd.new_fp);
                    state.files[upd.idx].stamp = loaded.stamp;
                    state.files[upd.idx].stamp_stable_at_read = loaded.stamp_stable_at_read;
                    state.files[upd.idx].decode_kind = loaded.decode_kind;
                    if let Some(text) = loaded.text {
                        let file_tri_est = loaded
                            .trigrams
                            .as_ref()
                            .map_or(0, |v| v.len().saturating_mul(12));
                        if state
                            .content_bytes
                            .saturating_add(text.len())
                            .saturating_add(file_tri_est)
                            <= self.max_content_bytes
                        {
                            state.content_bytes = state.content_bytes.saturating_add(text.len());
                            state.files[upd.idx].text = Some(text);
                            tri_upserts.push((upd.file_id, loaded.trigrams));
                        } else {
                            budget_exceeded = true;
                        }
                    } else {
                        state.files[upd.idx].text = None;
                        tri_remove_ids.push(upd.file_id);
                    }
                } else {
                    resolved_paths.push(upd.abs_path);
                    state.files[upd.idx].fingerprint = upd.new_fp;
                    state.files[upd.idx].text = None;
                    state.files[upd.idx].decode_kind = IndexedDecodeKind::Unloaded;
                }
            }

            if !removals.is_empty() {
                let mut remove_id_set: HashSet<u32> = HashSet::with_capacity(removals.len());
                for rem in removals {
                    remove_id_set.insert(rem.file_id);
                    state.disk_cache_exclusions.remove(&rem.file_id);
                    if is_manifest_rel_path(&rem.rel_posix) {
                        manifest_changed = true;
                    }
                    tri_remove_ids.push(rem.file_id);
                    resolved_paths.push(rem.abs_path);
                }
                let before_len = state.files.len();
                let mut freed_bytes = 0usize;
                state.files.retain(|f| {
                    if remove_id_set.contains(&f.id) {
                        if let Some(ref t) = f.text {
                            freed_bytes += t.len();
                        }
                        false
                    } else {
                        true
                    }
                });
                if state.files.len() != before_len {
                    state.content_bytes = state.content_bytes.saturating_sub(freed_bytes);
                    removed_any = true;
                    content_changed = true;
                    // `retain` preserves DFS order; rebuild hash maps once outside the loop.
                    state.rebuild_lookups_sorted();
                }
            }

            if !budget_exceeded
                && (!tri_remove_ids.is_empty() || !tri_upserts.is_empty())
                && let Some(tri) = state.trigrams.take()
            {
                let content_bytes = state.content_bytes;
                let tri = batch_update_trigrams_on_sync_pool(tri, tri_remove_ids, tri_upserts);
                budget_exceeded =
                    content_bytes.saturating_add(tri.approx_bytes()) > self.max_content_bytes;
                if !budget_exceeded {
                    state.trigrams = Some(tri);
                }
            }

            if budget_exceeded {
                state.clear_content(true);
            } else if content_changed {
                if !removed_any {
                    state.refresh_decode_skip_indices();
                }
                state.content_generation += 1;
            }
            if removed_any {
                state.catalog_generation += 1;
            }
            if manifest_changed {
                state.manifest_generation += 1;
            }
            if content_changed || removed_any {
                state.disk_snapshot_dirty.store(true, Ordering::Release);
                self.incremental_sync_count.fetch_add(1, Ordering::Relaxed);
            }
            #[cfg(debug_assertions)]
            state.debug_assert_invariants();
            state.watcher_active && state.trigrams.is_some()
        };

        if self.watcher_root_changed() {
            return true;
        }
        self.sync_unreadable_retries(
            schedule_retries,
            &resolved_paths,
            &still_unreadable,
            due_attempts,
        );
        false
    }
}
