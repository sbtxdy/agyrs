//! Full catalog diff-merge and RAM content/trigram population on an isolated Rayon pool.

mod revalidate;

pub use revalidate::SyncedCatalog;
pub(super) use revalidate::{ExternalRules, RuleProbe, hold_local_rules};

use super::FileChangeStamp;
use super::SearchContentScope;
use super::ast_cache::FileFingerprint;
use super::catalog::{LoadedFileContent, directory_mtime, read_and_decode_for_index};
use super::disk_cache::{self, CacheDir, DiskCacheEntry, DiskCacheWriteEntry};
use super::repo::{IndexedDecodeKind, IndexedFile, RepoHandle, is_manifest_rel_path};
use super::repo_watch::ForcedRehash;
use super::trigram::{TrigramIndex, extract_unique_trigrams};
use crate::paths::find_git_root;
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};

/// Dedicated Rayon thread pool for workspace content/trigram sync.
pub(super) fn workspace_sync_pool() -> &'static rayon::ThreadPool {
    static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();
    POOL.get_or_init(|| {
        let threads = std::thread::available_parallelism()
            .map(|n| n.get().clamp(2, 16))
            .unwrap_or(4);
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|i| format!("agy-ws-sync-{i}"))
            .build()
            .expect("build workspace sync rayon pool")
    })
}

/// Runs `f` on `workspace_sync_pool()` and blocks the caller via a channel instead of
/// `ThreadPool::install`. Using `install` from a global Rayon worker thread lets that worker
/// work-steal queued tasks from the global pool while holding `sync_lock`, causing a same-thread
/// mutex self-deadlock on low-core machines whenever queued global tasks also call `sync_if_needed`.
pub(super) fn run_on_sync_pool<F, R>(f: F) -> R
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    let pool = workspace_sync_pool();
    if pool.current_thread_index().is_some() {
        return f();
    }
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    pool.spawn(move || {
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        let _ = tx.send(outcome);
    });
    match rx.recv() {
        Ok(Ok(value)) => value,
        Ok(Err(payload)) => std::panic::resume_unwind(payload),
        Err(_) => panic!("workspace sync pool worker terminated before returning result"),
    }
}

/// Runs `TrigramIndex::batch_update_files` on `workspace_sync_pool()` whenever the batch reaches
/// `PARALLEL_BATCH_THRESHOLD`, ensuring lock holders never enter global Rayon work-stealing.
pub(super) fn batch_update_trigrams_on_sync_pool(
    mut tri: TrigramIndex,
    remove_ids: Vec<u32>,
    upsert_entries: Vec<(u32, Option<Vec<u32>>)>,
) -> TrigramIndex {
    if remove_ids.len().saturating_add(upsert_entries.len())
        < TrigramIndex::PARALLEL_BATCH_THRESHOLD
    {
        tri.batch_update_files(&remove_ids, upsert_entries);
        tri
    } else {
        run_on_sync_pool(move || {
            tri.batch_update_files(&remove_ids, upsert_entries);
            tri
        })
    }
}

fn build_trigrams_from_texts_on_sync_pool(text_inputs: Vec<(u32, Arc<str>)>) -> TrigramIndex {
    if text_inputs.is_empty() {
        return TrigramIndex::build_from_files(Vec::new());
    }
    run_on_sync_pool(move || {
        let all_entries: Vec<(u32, Option<Vec<u32>>)> = text_inputs
            .par_iter()
            .map(|(id, text)| (*id, extract_unique_trigrams(text.as_bytes())))
            .collect();
        TrigramIndex::build_from_files(all_entries)
    })
}

/// Conservative memory estimate combining raw UTF-8 text and trigram posting/file-map entries.
pub(super) fn estimate_file_index_bytes(text_len: usize, trigram_count: Option<usize>) -> usize {
    let tri_est = match trigram_count {
        Some(k) => k.saturating_mul(12),
        None => text_len,
    };
    text_len.saturating_add(tri_est)
}

/// Snapshot only the selected catalog entries before releasing the state read lock.
struct LoadTarget {
    idx: usize,
    id: u32,
    abs_path: PathBuf,
    rel_posix: String,
    len: u64,
    cache_eligible: bool,
}

impl LoadTarget {
    fn new(idx: usize, file: &IndexedFile, excluded: &HashSet<u32>) -> Self {
        Self {
            idx,
            id: file.id,
            abs_path: file.abs_path.clone(),
            rel_posix: file.rel_posix.clone(),
            len: file.fingerprint.len,
            cache_eligible: file.decode_kind == IndexedDecodeKind::Unloaded
                && !excluded.contains(&file.id),
        }
    }

    fn cache_candidate(&self) -> Option<(&str, u64)> {
        self.cache_eligible
            .then_some((self.rel_posix.as_str(), self.len))
    }

    fn load(self) -> (Self, LoadedFileContent) {
        let item = read_and_decode_for_index(&self.abs_path, &self.rel_posix, self.len);
        (self, item)
    }
}

const LOAD_BATCH_MAX_FILES: usize = 512;
const LOAD_BATCH_MAX_BYTES: u64 = 32 * 1024 * 1024;

fn split_load_batches(targets: Vec<LoadTarget>) -> Vec<Vec<LoadTarget>> {
    if targets.is_empty() {
        return Vec::new();
    }
    let mut batches = Vec::new();
    let mut current = Vec::new();
    let mut current_bytes = 0u64;
    for target in targets {
        let len = target.len;
        if !current.is_empty()
            && (current.len() >= LOAD_BATCH_MAX_FILES
                || current_bytes.saturating_add(len) > LOAD_BATCH_MAX_BYTES)
        {
            batches.push(std::mem::take(&mut current));
            current_bytes = 0;
        }
        current_bytes = current_bytes.saturating_add(len);
        current.push(target);
    }
    if !current.is_empty() {
        batches.push(current);
    }
    batches
}

fn load_with_cache(
    batch: Vec<LoadTarget>,
    cache: &mut HashMap<String, DiskCacheEntry>,
    repo: &RepoHandle,
) -> Vec<(LoadTarget, LoadedFileContent)> {
    let reads = &repo.content_read_count;
    if cache.is_empty() {
        reads.fetch_add(batch.len() as u64, Ordering::Relaxed);
        return run_on_sync_pool(move || batch.into_par_iter().map(LoadTarget::load).collect());
    }
    let targets: Vec<_> = batch
        .into_iter()
        .map(|target| {
            let cached = cache.remove(&target.rel_posix).filter(|entry| {
                target.cache_eligible
                    && entry.fingerprint.len == target.len
                    && (entry.text.is_some()
                        || matches!(
                            entry.decode_kind,
                            IndexedDecodeKind::Binary | IndexedDecodeKind::TooLarge
                        ))
            });
            (target, cached)
        })
        .collect();
    let ast_cache = Arc::clone(&repo.ast_cache);
    let token = ast_cache.read_token();
    let (loaded, count) = run_on_sync_pool(move || {
        let count = std::sync::atomic::AtomicU64::new(0);
        let loaded = targets
            .into_par_iter()
            .map(|(target, cached)| {
                if let Some(entry) = cached
                    && ((entry.decode_kind == IndexedDecodeKind::TooLarge
                        && target.len > super::repo::MAX_INDEXED_FILE_BYTES
                        && FileFingerprint::from_path(&target.abs_path) == Some(entry.fingerprint))
                        || FileChangeStamp::for_path(&target.abs_path, entry.fingerprint)
                            == Some(entry.stamp))
                {
                    let item = LoadedFileContent {
                        fingerprint: Some(entry.fingerprint),
                        stamp: entry.stamp,
                        // The on-disk schema does not record the original read time.
                        stamp_stable_at_read: false,
                        decode_kind: entry.decode_kind,
                        trigrams: match (entry.text.as_ref(), entry.derived) {
                            (Some(text), Some(derived)) => derived.restore(
                                &ast_cache,
                                &target.abs_path,
                                text,
                                entry.fingerprint,
                                (token, entry.stamp),
                            ),
                            (Some(text), None) => extract_unique_trigrams(text.as_bytes()),
                            (None, _) => None,
                        },
                        text: entry.text,
                    };
                    (target, item)
                } else {
                    count.fetch_add(1, Ordering::Relaxed);
                    target.load()
                }
            })
            .collect();
        (loaded, count.into_inner())
    });
    reads.fetch_add(count, Ordering::Relaxed);
    loaded
}

enum TrigramPlan {
    None,
    Built(TrigramIndex),
    Incremental {
        remove_ids: Vec<u32>,
        upsert_entries: Vec<(u32, Option<Vec<u32>>)>,
    },
}

struct FullSyncOptions<'a> {
    watcher_active: bool,
    load_content: bool,
    scopes: &'a [SearchContentScope],
    due_attempts: &'a HashMap<PathBuf, u8>,
    forced_rehash: &'a ForcedRehash,
    explicit_cache_dir: Option<&'a Path>,
}

impl RepoHandle {
    /// Walks the repository in parallel and diff-merges into `RepoState`, preserving unchanged
    /// `Arc<str>` texts and trigrams whenever `(len, mtime_ns)` is identical and the path was not
    /// explicitly marked for forced rehash via write-through.
    ///
    /// Phase 1 reads existing metadata/Arc handles under a shared read lock without mutating or
    /// draining the live `RepoState`; Phase 2 atomically commits the finished snapshot in a
    /// single write lock so concurrent readers never observe empty or half-built state.
    #[cfg(test)]
    pub(super) fn full_catalog_sync(&self, watcher_active: bool, load_content: bool) {
        self.full_catalog_sync_with_retries(
            watcher_active,
            load_content,
            &[],
            &HashMap::new(),
            &ForcedRehash::default(),
        );
    }

    #[cfg(test)]
    pub(super) fn full_catalog_sync_with_cache_dir(
        &self,
        watcher_active: bool,
        load_content: bool,
        scopes: &[SearchContentScope],
        due_attempts: &HashMap<PathBuf, u8>,
        explicit_cache_dir: Option<&Path>,
    ) {
        let forced = ForcedRehash::default();
        self.full_catalog_sync_inner(FullSyncOptions {
            watcher_active,
            load_content,
            scopes,
            due_attempts,
            forced_rehash: &forced,
            explicit_cache_dir,
        });
    }

    fn full_catalog_sync_inner(&self, opts: FullSyncOptions<'_>) -> bool {
        let FullSyncOptions {
            watcher_active,
            load_content,
            scopes,
            due_attempts,
            forced_rehash,
            explicit_cache_dir,
        } = opts;
        let root_before = self.catalog_root_identity(watcher_active);
        self.full_sync_count.fetch_add(1, Ordering::Relaxed);
        let git_root = find_git_root(&self.root);
        let in_git_repo = git_root.is_some();
        let root_mtime_ns = directory_mtime(&self.root).unwrap_or_default();
        let (mut walked, external_rules, rule_probes) =
            self.walk_for_sync(watcher_active, git_root);
        let walked_directories = std::iter::once((self.root.clone(), root_mtime_ns))
            .chain(
                walked
                    .dirs
                    .iter()
                    .map(|dir| (dir.abs_path.clone(), dir.mtime_ns)),
            )
            .collect();

        // Phase 1: read-only snapshot (cloning lightweight metadata & `Arc<str>` handles only).
        let (
            was_initialized,
            mut next_file_id,
            mut next_file_version,
            prev_file_count,
            has_old_trigrams,
            resident_bytes,
            mut old_by_rel,
        ) = {
            let state = self.state.read();
            let mut map: HashMap<String, (IndexedFile, Option<usize>)> =
                HashMap::with_capacity(state.files.len());
            for f in &state.files {
                let tri_count = state
                    .trigrams
                    .as_ref()
                    .map(|tri| tri.file_trigram_count(f.id));
                map.insert(f.rel_posix.clone(), (f.clone(), tri_count));
            }
            let index_bytes = state
                .trigrams
                .as_ref()
                .map_or(0, TrigramIndex::approx_bytes);
            (
                state.initialized,
                state.next_file_id,
                state.next_file_version,
                state.files.len(),
                state.trigrams.is_some(),
                state.content_bytes.saturating_add(index_bytes),
                map,
            )
        };

        // Only full loads can publish. Scoped reads wait for the final set of load targets.
        let cache_dir = if load_content && scopes.is_empty() {
            self.disk_cache_dir(explicit_cache_dir, true)
        } else {
            None
        };
        let extending = was_initialized
            && load_content
            && scopes.is_empty()
            && !self.state.read().content_loaded;
        let mut cached_by_rel = if let Some(dir) = &cache_dir
            && (!was_initialized || extending)
        {
            dir.load(&self.root)
        } else {
            HashMap::new()
        };
        let loaded_disk_cache_count = cached_by_rel.len();

        // A full rescan can race a watcher or follow a lost event. Verify retained
        // postings independently of the event stream and avoid reading new scopes.
        let after_idle = forced_rehash.after_idle;
        if (load_content && has_old_trigrams) || after_idle {
            let (checked, files, reads) = run_on_sync_pool(move || {
                let reads = revalidate::retained_files(&walked.files, &mut old_by_rel, after_idle);
                (old_by_rel, walked.files, reads)
            });
            self.content_read_count.fetch_add(reads, Ordering::Relaxed);
            old_by_rel = checked;
            walked.files = files;
        }

        let mut excluded = self.state.read().disk_cache_exclusions.clone();
        let mut prev_manifest_changed = !was_initialized;
        let mut prev_content_changed = !was_initialized;
        let mut prev_catalog_changed = !was_initialized;
        let mut new_files: Vec<IndexedFile> = Vec::with_capacity(walked.files.len());
        let mut reused_with_text_count = 0usize;
        let reads_before = self.content_read_count.load(Ordering::Relaxed);
        let mut to_load_indices: Vec<usize> = Vec::new();
        let mut removed_ids: Vec<u32> = Vec::new();
        let mut changed_ids_for_tri: Vec<u32> = Vec::new();
        let mut kept_content_bytes = 0usize;
        let mut kept_budget_bytes = 0usize;

        for wf in walked.files {
            let force_reload = forced_rehash.matches_path(&wf.abs_path);
            if let Some((mut old, tri_count)) = old_by_rel.remove(&wf.rel_posix) {
                if extending && old.decode_kind != IndexedDecodeKind::Unloaded {
                    // Release duplicate disk texts before building additional postings.
                    cached_by_rel.remove(&wf.rel_posix);
                }
                if old.fingerprint == wf.fingerprint && !force_reload {
                    let (decode_kind, text) = if load_content {
                        if let Some(ref t) = old.text {
                            reused_with_text_count += 1;
                            kept_content_bytes += t.len();
                            kept_budget_bytes = kept_budget_bytes
                                .saturating_add(estimate_file_index_bytes(t.len(), tri_count));
                            (old.decode_kind, old.text)
                        } else {
                            if matches!(
                                old.decode_kind,
                                IndexedDecodeKind::Unloaded | IndexedDecodeKind::Unreadable
                            ) {
                                to_load_indices.push(new_files.len());
                            }
                            (old.decode_kind, None)
                        }
                    } else {
                        (IndexedDecodeKind::Unloaded, None)
                    };
                    old.rel_posix = wf.rel_posix;
                    old.abs_path = wf.abs_path;
                    old.decode_kind = decode_kind;
                    old.text = text;
                    new_files.push(old);
                } else {
                    self.ast_cache.invalidate_canonical_path(&wf.abs_path);
                    excluded.insert(old.id);
                    prev_content_changed = true;
                    if is_manifest_rel_path(&wf.rel_posix) {
                        prev_manifest_changed = true;
                    }
                    changed_ids_for_tri.push(old.id);
                    let version = next_file_version;
                    next_file_version = next_file_version.wrapping_add(1).max(1);
                    let idx = new_files.len();
                    new_files.push(IndexedFile {
                        id: old.id,
                        rel_posix: wf.rel_posix,
                        abs_path: wf.abs_path,
                        fingerprint: wf.fingerprint,
                        stamp: FileChangeStamp::default(),
                        stamp_stable_at_read: false,
                        version,
                        decode_kind: IndexedDecodeKind::Unloaded,
                        text: None,
                    });
                    if load_content {
                        to_load_indices.push(idx);
                    }
                }
            } else {
                prev_catalog_changed = true;
                prev_content_changed = true;
                if is_manifest_rel_path(&wf.rel_posix) {
                    prev_manifest_changed = true;
                }
                let id = next_file_id;
                if was_initialized || force_reload {
                    excluded.insert(id);
                }
                next_file_id = next_file_id.wrapping_add(1).max(1);
                let version = next_file_version;
                next_file_version = next_file_version.wrapping_add(1).max(1);
                let idx = new_files.len();
                new_files.push(IndexedFile {
                    id,
                    rel_posix: wf.rel_posix,
                    abs_path: wf.abs_path,
                    fingerprint: wf.fingerprint,
                    stamp: FileChangeStamp::default(),
                    stamp_stable_at_read: false,
                    version,
                    decode_kind: IndexedDecodeKind::Unloaded,
                    text: None,
                });
                if load_content {
                    to_load_indices.push(idx);
                }
            }
        }

        let mut resolved_paths: Vec<PathBuf> = Vec::new();
        let mut still_unreadable: Vec<PathBuf> = Vec::new();

        for (rel_posix, (removed, _)) in old_by_rel {
            prev_catalog_changed = true;
            prev_content_changed = true;
            if is_manifest_rel_path(&rel_posix) {
                prev_manifest_changed = true;
            }
            self.ast_cache.invalidate_canonical_path(&removed.abs_path);
            excluded.remove(&removed.id);
            removed_ids.push(removed.id);
            resolved_paths.push(removed.abs_path);
        }

        // Load only newly added or modified files in parallel when content is requested.
        let mut content_partial = false;
        let mut total_content_bytes = if load_content { kept_content_bytes } else { 0 };
        let mut estimated_budget_bytes = if load_content { kept_budget_bytes } else { 0 };
        let mut trigram_plan = TrigramPlan::None;

        if load_content {
            if estimated_budget_bytes > self.max_content_bytes {
                content_partial = true;
            } else {
                let load_targets: Vec<_> = to_load_indices
                    .iter()
                    .filter(|&&idx| {
                        scopes.is_empty()
                            || scopes.iter().any(|s| s.matches(&new_files[idx].rel_posix))
                    })
                    .map(|&idx| LoadTarget::new(idx, &new_files[idx], &excluded))
                    .collect();
                prev_content_changed |= !load_targets.is_empty();
                if !scopes.is_empty() {
                    // The old index stays resident until commit. Its allocated postings
                    // can exceed the per-file estimate for the retained content.
                    cached_by_rel = self.scoped_cache(
                        explicit_cache_dir,
                        load_targets.iter().filter_map(LoadTarget::cache_candidate),
                        estimated_budget_bytes.max(resident_bytes),
                    );
                }

                let mut fresh_tri_entries: Vec<(u32, Option<Vec<u32>>)> = Vec::new();
                for batch in split_load_batches(load_targets) {
                    if content_partial {
                        break;
                    }
                    let loaded = load_with_cache(batch, &mut cached_by_rel, self);
                    for (target, item) in loaded {
                        let f = &mut new_files[target.idx];
                        if item.decode_kind == IndexedDecodeKind::Unreadable {
                            f.fingerprint = FileFingerprint::INVALID;
                            f.decode_kind = IndexedDecodeKind::Unreadable;
                            f.text = None;
                            still_unreadable.push(target.abs_path);
                            continue;
                        }
                        resolved_paths.push(target.abs_path);
                        if let Some(fp) = item.fingerprint {
                            f.fingerprint = fp;
                        }
                        f.decode_kind = item.decode_kind;
                        f.stamp = item.stamp;
                        f.stamp_stable_at_read = item.stamp_stable_at_read;
                        if let Some(text) = item.text {
                            let file_budget = estimate_file_index_bytes(
                                text.len(),
                                item.trigrams.as_ref().map(Vec::len),
                            );
                            if estimated_budget_bytes.saturating_add(file_budget)
                                <= self.max_content_bytes
                            {
                                estimated_budget_bytes += file_budget;
                                total_content_bytes += text.len();
                                f.text = Some(text);
                                fresh_tri_entries.push((f.id, item.trigrams));
                            } else {
                                content_partial = true;
                                f.text = None;
                                f.decode_kind = IndexedDecodeKind::Unloaded;
                                break;
                            }
                        }
                    }
                }

                if !content_partial {
                    let mutated_count =
                        removed_ids.len() + changed_ids_for_tri.len() + fresh_tri_entries.len();
                    if !has_old_trigrams && reused_with_text_count == 0 {
                        // First-time content load: reuse `fresh_tri_entries` directly (zero duplicate extraction).
                        let tri = run_on_sync_pool(move || {
                            TrigramIndex::build_from_files(fresh_tri_entries)
                        });
                        if total_content_bytes.saturating_add(tri.approx_bytes())
                            > self.max_content_bytes
                        {
                            content_partial = true;
                        } else {
                            trigram_plan = TrigramPlan::Built(tri);
                        }
                    } else if has_old_trigrams
                        && (mutated_count == 0
                            || (mutated_count <= 64
                                && fresh_tri_entries.len() <= new_files.len() / 2))
                    {
                        let upsert_ids: HashSet<u32> =
                            fresh_tri_entries.iter().map(|(id, _)| *id).collect();
                        let remove_ids: Vec<u32> = removed_ids
                            .into_iter()
                            .chain(
                                changed_ids_for_tri
                                    .into_iter()
                                    .filter(|id| !upsert_ids.contains(id)),
                            )
                            .collect();
                        trigram_plan = TrigramPlan::Incremental {
                            remove_ids,
                            upsert_entries: fresh_tri_entries,
                        };
                    } else {
                        // Majority changed: rebuild from cached text in parallel on the isolated pool.
                        let text_inputs: Vec<(u32, Arc<str>)> = new_files
                            .iter()
                            .filter_map(|f| Some((f.id, Arc::clone(f.text.as_ref()?))))
                            .collect();
                        let tri = build_trigrams_from_texts_on_sync_pool(text_inputs);
                        if total_content_bytes.saturating_add(tri.approx_bytes())
                            > self.max_content_bytes
                        {
                            content_partial = true;
                        } else {
                            trigram_plan = TrigramPlan::Built(tri);
                        }
                    }
                }
            }
        }

        let folded_dirs = {
            let mut folded = HashMap::with_capacity(walked.dirs.len());
            for (idx, dir) in walked.dirs.iter().enumerate() {
                folded.entry(dir.rel_posix.to_lowercase()).or_insert(idx);
            }
            folded
        };

        if !self.catalog_root_matches(root_before, watcher_active) {
            return false;
        }
        // Phase 2: single atomic write lock committing catalog, texts, lookups, and trigrams.
        {
            let mut state = self.state.write();
            let final_trigrams = if content_partial {
                None
            } else {
                match trigram_plan {
                    TrigramPlan::None => None,
                    TrigramPlan::Built(tri) => Some(tri),
                    TrigramPlan::Incremental {
                        remove_ids,
                        upsert_entries,
                    } => {
                        let tri = if let Some(existing) = state.trigrams.take() {
                            batch_update_trigrams_on_sync_pool(existing, remove_ids, upsert_entries)
                        } else {
                            let text_inputs: Vec<(u32, Arc<str>)> = new_files
                                .iter()
                                .filter_map(|f| Some((f.id, Arc::clone(f.text.as_ref()?))))
                                .collect();
                            build_trigrams_from_texts_on_sync_pool(text_inputs)
                        };
                        if total_content_bytes.saturating_add(tri.approx_bytes())
                            > self.max_content_bytes
                        {
                            content_partial = true;
                            None
                        } else {
                            Some(tri)
                        }
                    }
                }
            };

            if content_partial {
                for f in &mut new_files {
                    f.text = None;
                    f.decode_kind = IndexedDecodeKind::Unloaded;
                }
                total_content_bytes = 0;
            }

            let catalog_changed_by_len = was_initialized && prev_file_count != new_files.len();
            let can_keep_lookups = was_initialized
                && !prev_catalog_changed
                && !catalog_changed_by_len
                && state.files.len() == new_files.len()
                && state
                    .files
                    .iter()
                    .zip(new_files.iter())
                    .all(|(old, new)| old.id == new.id && old.rel_posix == new.rel_posix);
            let walk_errors_changed = state.unreachable_dirs != walked.unreachable_dirs
                || state.skipped_errors != walked.skipped_errors
                || state.unreachable_dir_samples != walked.unreachable_dir_samples
                || state.skipped_samples != walked.skipped_samples;
            let layout_changed = state.symlink_paths != walked.symlink_paths
                || state.catalog_truncated != walked.truncated
                || state
                    .dirs
                    .iter()
                    .map(|d| &d.rel_posix)
                    .ne(walked.dirs.iter().map(|d| &d.rel_posix));
            state.in_git_repo = in_git_repo;
            state.initialized = true;
            state.watcher_active = watcher_active;
            state.has_symlinks = !walked.symlink_paths.is_empty();
            state.symlink_paths = walked.symlink_paths;
            state.catalog_truncated = walked.truncated;
            state.unreachable_dirs = walked.unreachable_dirs;
            state.unreachable_dir_samples = walked.unreachable_dir_samples;
            state.skipped_errors = walked.skipped_errors;
            state.skipped_samples = walked.skipped_samples;
            state.next_file_id = next_file_id;
            state.next_file_version = next_file_version;
            state.disk_cache_exclusions = excluded;
            state.files = new_files;
            state.dirs = walked.dirs;
            state.walked_directories = walked_directories;
            state.external_rules = external_rules;
            state.rule_probes = rule_probes;
            state.folded_dirs = folded_dirs;
            if !can_keep_lookups {
                // `walk_workspace_catalog` already sorted `files` and `dirs` in DFS order.
                state.rebuild_lookups_sorted();
            } else {
                state.refresh_decode_skip_indices();
            }
            state.content_loaded = load_content && !content_partial && scopes.is_empty();
            state.search_scopes = if load_content && !content_partial {
                scopes.to_vec()
            } else {
                Vec::new()
            };
            if load_content {
                state.content_partial = content_partial;
            }
            state.content_bytes = total_content_bytes;
            state.trigrams = final_trigrams;
            if prev_catalog_changed
                || catalog_changed_by_len
                || walk_errors_changed
                || layout_changed
            {
                state.catalog_generation += 1;
            }
            if prev_content_changed
                || prev_catalog_changed
                || catalog_changed_by_len
                || has_old_trigrams != state.trigrams.is_some()
            {
                state.content_generation += 1;
            }
            if prev_manifest_changed {
                state.manifest_generation += 1;
            }
            #[cfg(debug_assertions)]
            state.debug_assert_invariants();
        }
        // Waiting for readers and updating postings can outlast the root.
        // Recheck outside state.write(), still under sync_lock, before saving
        // the snapshot or allowing another sync to reuse it.
        if !self.catalog_root_matches(root_before, watcher_active) {
            return false;
        }
        self.sync_unreadable_retries(
            watcher_active && load_content && !content_partial,
            &resolved_paths,
            &still_unreadable,
            due_attempts,
        );

        if let Some(dir) = cache_dir
            && load_content
            && scopes.is_empty()
        {
            let all_matched_disk = !was_initialized
                && loaded_disk_cache_count > 0
                && cached_by_rel.is_empty()
                && loaded_disk_cache_count == self.state.read().files.len()
                && reads_before == self.content_read_count.load(Ordering::Relaxed);
            let should_write = !all_matched_disk
                && (self
                    .state
                    .read()
                    .disk_snapshot_dirty
                    .load(Ordering::Acquire)
                    || prev_content_changed
                    || prev_catalog_changed
                    || extending
                    || (!was_initialized && loaded_disk_cache_count == 0));
            if should_write {
                self.save_healthy_cache(dir, explicit_cache_dir.is_some());
            }
        }
        true
    }

    fn save_healthy_cache(&self, dir: CacheDir, synchronous: bool) {
        let dirty;
        let write_entries: Option<Vec<DiskCacheWriteEntry>> = {
            let state = self.state.read();
            dirty = Arc::clone(&state.disk_snapshot_dirty);
            if state.has_full_healthy_content()
                && state.content_bytes <= disk_cache::MAX_REPO_CACHE_BYTES
            {
                Some(
                    state
                        .files
                        .iter()
                        .map(|f| DiskCacheWriteEntry {
                            rel_posix: f.rel_posix.clone(),
                            fingerprint: f.fingerprint,
                            stamp: f.stamp,
                            decode_kind: f.decode_kind,
                            text: f.text.clone(),
                        })
                        .collect(),
                )
            } else {
                None
            }
        };
        if let Some(entries) = write_entries {
            disk_cache::save_repo_cache(dir, &self.root, entries, synchronous, dirty);
        }
    }

    /// Extends an initialized catalog's content index, retaining previously loaded files.
    pub(super) fn populate_content_and_trigrams(&self, scopes: &[SearchContentScope]) {
        self.populate_with_cache(scopes, None);
    }

    pub(super) fn populate_with_cache(
        &self,
        scopes: &[SearchContentScope],
        explicit_cache_dir: Option<&Path>,
    ) {
        let (targets, catalog_file_count, previous_bytes, previous_index_bytes) = {
            let state = self.state.read();
            if state.is_content_ready_for(&[]) {
                return;
            }
            let targets: Vec<_> = state
                .files
                .iter()
                .enumerate()
                .filter(|(_, f)| {
                    f.decode_kind == IndexedDecodeKind::Unloaded
                        && (scopes.is_empty() || scopes.iter().any(|s| s.matches(&f.rel_posix)))
                })
                .map(|(idx, f)| LoadTarget::new(idx, f, &state.disk_cache_exclusions))
                .collect();
            (
                targets,
                state.files.len(),
                state.content_bytes,
                state.trigrams.as_ref().map(TrigramIndex::approx_bytes),
            )
        };

        let mut total_bytes = previous_bytes;
        let mut estimated_budget_bytes =
            previous_bytes.saturating_add(previous_index_bytes.unwrap_or(0));
        let (cache_dir, mut cache) = if scopes.is_empty() {
            let dir = self.disk_cache_dir(explicit_cache_dir, true);
            let cache = dir
                .as_ref()
                .map(|dir| dir.load(&self.root))
                .unwrap_or_default();
            (dir, cache)
        } else {
            let cache = self.scoped_cache(
                explicit_cache_dir,
                targets.iter().filter_map(LoadTarget::cache_candidate),
                estimated_budget_bytes,
            );
            (None, cache)
        };
        let cached_count = cache.len();
        let reads_before = self.content_read_count.load(Ordering::Relaxed);
        let target_count = targets.len();
        let mut partial = false;
        let mut loaded_updates = Vec::with_capacity(target_count);
        let mut tri_entries: Vec<(u32, Option<Vec<u32>>)> = Vec::with_capacity(target_count);
        let mut resolved_paths: Vec<PathBuf> = Vec::new();
        let mut still_unreadable: Vec<PathBuf> = Vec::new();

        for batch in split_load_batches(targets) {
            if partial {
                break;
            }
            let loaded = load_with_cache(batch, &mut cache, self);
            for (target, mut item) in loaded {
                let idx = target.idx;
                let id = target.id;
                if item.decode_kind == IndexedDecodeKind::Unreadable {
                    item.fingerprint = Some(FileFingerprint::INVALID);
                    loaded_updates.push((idx, id, item));
                    still_unreadable.push(target.abs_path);
                    continue;
                }
                resolved_paths.push(target.abs_path);
                if let Some(ref text) = item.text {
                    let file_budget =
                        estimate_file_index_bytes(text.len(), item.trigrams.as_ref().map(Vec::len));
                    if estimated_budget_bytes.saturating_add(file_budget) <= self.max_content_bytes
                    {
                        estimated_budget_bytes += file_budget;
                        total_bytes += text.len();
                        tri_entries.push((id, item.trigrams.take()));
                    } else {
                        partial = true;
                        loaded_updates.clear();
                        tri_entries.clear();
                        total_bytes = 0;
                        break;
                    }
                }
                loaded_updates.push((idx, id, item));
            }
        }

        let new_index = if !partial && previous_index_bytes.is_none() {
            let entries = std::mem::take(&mut tri_entries);
            Some(run_on_sync_pool(move || {
                TrigramIndex::build_from_files(entries)
            }))
        } else {
            None
        };
        if self.watcher_root_changed() {
            self.rescan_replaced_root(true, scopes);
            return;
        }
        let watcher_active = {
            let mut state = self.state.write();
            if partial {
                state.clear_content(true);
                #[cfg(debug_assertions)]
                state.debug_assert_invariants();
                return;
            }
            let index = if let Some(index) = new_index {
                index
            } else {
                let Some(existing) = state.trigrams.take() else {
                    // Never publish truncated postings as complete coverage.
                    state.clear_content(false);
                    #[cfg(debug_assertions)]
                    state.debug_assert_invariants();
                    return;
                };
                if tri_entries.is_empty() {
                    existing
                } else {
                    run_on_sync_pool(move || existing.extend_new_files(tri_entries))
                }
            };
            if total_bytes.saturating_add(index.approx_bytes()) > self.max_content_bytes {
                state.clear_content(true);
                #[cfg(debug_assertions)]
                state.debug_assert_invariants();
                return;
            }
            let mut applied_bytes = previous_bytes;
            for (idx, id, item) in loaded_updates {
                let Some(file) = state.files.get_mut(idx) else {
                    continue;
                };
                if file.id != id {
                    continue;
                }
                if let Some(fp) = item.fingerprint {
                    file.fingerprint = fp;
                }
                file.decode_kind = item.decode_kind;
                file.stamp = item.stamp;
                file.stamp_stable_at_read = item.stamp_stable_at_read;
                if let Some(ref t) = item.text {
                    applied_bytes += t.len();
                }
                file.text = item.text;
            }
            state.refresh_decode_skip_indices();
            state.content_bytes = applied_bytes;
            state.content_partial = false;
            state.content_loaded = scopes.is_empty();
            state.search_scopes = scopes.to_vec();
            state.trigrams = Some(index);
            if previous_index_bytes.is_none() || target_count != 0 {
                state.content_generation += 1;
            }
            #[cfg(debug_assertions)]
            state.debug_assert_invariants();
            state.watcher_active
        };
        if self.watcher_root_changed() {
            self.rescan_replaced_root(true, scopes);
            return;
        }
        self.sync_unreadable_retries(
            watcher_active,
            &resolved_paths,
            &still_unreadable,
            &HashMap::new(),
        );
        if let Some(dir) = cache_dir
            && (self
                .state
                .read()
                .disk_snapshot_dirty
                .load(Ordering::Acquire)
                || cached_count != catalog_file_count
                || !cache.is_empty()
                || self.content_read_count.load(Ordering::Relaxed) != reads_before)
        {
            self.save_healthy_cache(dir, explicit_cache_dir.is_some());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_target(idx: usize, len: u64) -> LoadTarget {
        LoadTarget {
            idx,
            id: idx as u32 + 1,
            abs_path: PathBuf::from(format!("f_{idx}.rs")),
            rel_posix: format!("f_{idx}.rs"),
            len,
            cache_eligible: true,
        }
    }

    #[test]
    fn split_load_batches_respects_file_count_and_byte_ceilings() {
        assert!(split_load_batches(Vec::new()).is_empty());

        let many: Vec<_> = (0..(LOAD_BATCH_MAX_FILES + 5))
            .map(|i| dummy_target(i, 64))
            .collect();
        let many_batches = split_load_batches(many);
        assert_eq!(many_batches.len(), 2);
        assert_eq!(many_batches[0].len(), LOAD_BATCH_MAX_FILES);
        assert_eq!(many_batches[1].len(), 5);
        assert!(
            many_batches
                .iter()
                .flatten()
                .map(|target| target.idx)
                .eq(0..LOAD_BATCH_MAX_FILES + 5)
        );

        let ten_mib = 10 * 1024 * 1024;
        let heavy = vec![
            dummy_target(0, ten_mib),
            dummy_target(1, ten_mib),
            dummy_target(2, ten_mib),
            dummy_target(3, ten_mib),
        ];
        let heavy_batches = split_load_batches(heavy);
        assert_eq!(heavy_batches.len(), 2);
        assert_eq!(heavy_batches[0].len(), 3);
        assert_eq!(heavy_batches[1].len(), 1);

        let single_oversized = vec![
            dummy_target(0, LOAD_BATCH_MAX_BYTES + 1024),
            dummy_target(1, 128),
        ];
        let single_batches = split_load_batches(single_oversized);
        assert_eq!(single_batches.len(), 2);
        assert_eq!(single_batches[0].len(), 1);
        assert_eq!(single_batches[1].len(), 1);
    }
}
