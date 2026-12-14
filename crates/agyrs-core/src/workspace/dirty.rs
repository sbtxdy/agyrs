//! Incremental dirty-path classification and atomic in-place state application.

use super::ast_cache::FileFingerprint;
use super::catalog::{LoadedFileContent, read_and_decode_for_index};
use super::repo::{
    IndexedDecodeKind, RepoHandle, abs_lookup_key, is_manifest_rel_path, normalize_event_path,
};
use super::sync::{
    LoadTarget, batch_update_trigrams_on_sync_pool, load_targets_on_sync_pool, run_on_sync_pool,
};
use crate::paths::rel_posix_under;
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::Ordering;

impl RepoHandle {
    /// Attempts to incrementally apply `dirty_paths`. Returns `true` if a full catalog diff is
    /// required (e.g. a brand-new file or directory appeared/disappeared that must be filtered
    /// through `.gitignore` rules or reflected in `state.dirs`).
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
        struct PendingUpdate {
            idx: usize,
            file_id: u32,
            rel_posix: String,
            abs_path: PathBuf,
            new_fp: FileFingerprint,
            load_content: bool,
        }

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

        // Stat dirty paths in parallel using `symlink_metadata` so symlinks/junctions are never
        // silently followed and indexed as regular files or directories.
        let stat_results: Vec<(PathBuf, PathBuf, Option<std::fs::Metadata>)> = if paths.len() >= 4 {
            run_on_sync_pool(move || {
                paths
                    .into_par_iter()
                    .map(|(norm, key)| {
                        let meta = std::fs::symlink_metadata(&norm).ok();
                        (norm, key, meta)
                    })
                    .collect()
            })
        } else {
            paths
                .into_iter()
                .map(|(norm, key)| {
                    let meta = std::fs::symlink_metadata(&norm).ok();
                    (norm, key, meta)
                })
                .collect()
        };

        let root_key = abs_lookup_key(&self.root);
        let mut updates: Vec<PendingUpdate> = Vec::with_capacity(stat_results.len());
        let mut removals: Vec<PendingRemove> = Vec::new();
        let content_loaded;
        let has_symlinks;

        // Pass 1: classify under a shared read lock without mutating `state.files`.
        // Deduplicate by `file_id` (not just lexical path) so 8.3 short paths or symlink aliases
        // targeting the same file never emit duplicate/conflicting trigram updates.
        {
            let state = self.state.read();
            content_loaded = state.trigrams.is_some();
            has_symlinks = state.has_symlinks;
            let mut seen_update_ids: HashSet<u32> = HashSet::with_capacity(stat_results.len());
            let mut seen_remove_ids: HashSet<u32> = HashSet::new();

            for (norm, norm_key, maybe_meta) in stat_results {
                let is_symlink = maybe_meta
                    .as_ref()
                    .is_some_and(|m| m.file_type().is_symlink());
                if has_symlinks || is_symlink {
                    self.ast_cache.invalidate_path(&norm);
                } else {
                    self.ast_cache.invalidate_canonical_path(&norm);
                }
                if is_symlink {
                    // Symlink or NTFS junction appeared or replaced a tracked entry: promote to
                    // full catalog sync so `has_symlinks` is set and symlinked entries are never
                    // indexed as regular files (matching `walk_workspace_catalog`).
                    return true;
                }

                let maybe_idx = state.lookup_abs_idx(&norm);
                match maybe_meta {
                    Some(meta) if meta.is_file() => {
                        let Some(idx) = maybe_idx else {
                            // Unknown new file -> full catalog diff honors `.gitignore` 100%.
                            return true;
                        };
                        let f = &state.files[idx];
                        // A folded lookup may find an entry under its previous spelling.
                        // Rewalk when the in-repo relative casing changed (ignoring drive-letter case).
                        let rel_case_changed =
                            rel_posix_under(&self.root, &norm).is_none_or(|rel| rel != f.rel_posix);
                        if f.abs_path != norm
                            && norm_key == abs_lookup_key(&f.abs_path)
                            && rel_case_changed
                        {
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
                        if norm_key != root_key
                            && (structural_keys.contains(&norm_key)
                                || !state
                                    .dirs
                                    .iter()
                                    .any(|d| abs_lookup_key(&d.abs_path) == norm_key))
                        {
                            return true;
                        }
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
                        } else if state
                            .dirs
                            .iter()
                            .any(|d| abs_lookup_key(&d.abs_path) == norm_key)
                        {
                            // Deleted directory must purge `state.dirs` + subtree.
                            return true;
                        }
                    }
                }
            }
        }

        // Pass 2: read, decode, and extract trigrams in parallel OUTSIDE `state.write()`.
        let loaded_by_pos: Vec<Option<LoadedFileContent>> = if content_loaded && !updates.is_empty()
        {
            if updates.len() == 1 {
                let u = &updates[0];
                vec![
                    u.load_content.then(|| {
                        read_and_decode_for_index(&u.abs_path, &u.rel_posix, u.new_fp.len)
                    }),
                ]
            } else {
                let targets: Vec<LoadTarget> = updates
                    .iter()
                    .enumerate()
                    .filter(|(_, u)| u.load_content)
                    .map(|(pos, u)| (pos, u.abs_path.clone(), u.rel_posix.clone(), u.new_fp.len))
                    .collect();
                let mut slots: Vec<Option<LoadedFileContent>> =
                    (0..updates.len()).map(|_| None).collect();
                for (pos, loaded) in load_targets_on_sync_pool(targets) {
                    slots[pos] = Some(loaded);
                }
                slots
            }
        } else {
            Vec::new()
        };

        // Pass 3: single brief write lock committing all updates, removals, and sharded trigrams.
        let mut resolved_paths: Vec<PathBuf> = Vec::new();
        let mut still_unreadable: Vec<PathBuf> = Vec::new();
        let schedule_retries = {
            let mut state = self.state.write();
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

            if budget_exceeded {
                state.clear_content(true);
            } else if !tri_remove_ids.is_empty() || !tri_upserts.is_empty() {
                let content_bytes = state.content_bytes;
                let over_after_tri = if let Some(tri) = state.trigrams.take() {
                    let tri = batch_update_trigrams_on_sync_pool(tri, tri_remove_ids, tri_upserts);
                    let over =
                        content_bytes.saturating_add(tri.approx_bytes()) > self.max_content_bytes;
                    if !over {
                        state.trigrams = Some(tri);
                    }
                    over
                } else {
                    false
                };
                if over_after_tri {
                    state.clear_content(true);
                }
            }

            if content_changed && !removed_any {
                state.refresh_decode_skip_indices();
            }
            if removed_any {
                state.catalog_generation += 1;
            }
            if content_changed {
                state.content_generation += 1;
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

        self.sync_unreadable_retries(
            schedule_retries,
            &resolved_paths,
            &still_unreadable,
            due_attempts,
        );
        false
    }
}
