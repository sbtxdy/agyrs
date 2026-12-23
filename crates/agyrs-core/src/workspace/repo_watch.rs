//! OS file-watcher lifecycle, dirty event ingestion, write-through queuing, and path keys.

use super::repo::{RepoHandle, overlaps_path};
use super::sync::run_on_sync_pool;
use crate::paths::{
    canonicalize_best_effort, default_ignored_dir, is_output_dir, normalize_lexical,
    rel_posix_under, strip_windows_verbatim, to_posix_path,
};
use notify::event::{CreateKind, ModifyKind, RemoveKind};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use parking_lot::Mutex;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// If dirty paths exceed this threshold between syncs, promote to a full catalog rescan (`full_rescan`).
const DIRTY_PATH_PROMOTE_THRESHOLD: usize = 256;
/// Upper bound on explicit write-through paths tracked for forced content reload during a full rescan.
const MAX_FORCED_REHASH_PATHS: usize = 512;
const MAX_UNREADABLE_RETRY_ATTEMPTS: u8 = 8;

pub(super) fn prunes_directory(path: &Path, overrides: &crate::ignore_rules::RootIgnore) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(default_ignored_dir)
        && !overrides.allows_default_dir(path)
}

pub(super) fn in_pruned_directory(
    path: &Path,
    relative: &str,
    is_directory: bool,
    overrides: &crate::ignore_rules::RootIgnore,
) -> bool {
    relative.split('/').any(default_ignored_dir)
        && path
            .ancestors()
            .take(relative.split('/').count())
            .skip(usize::from(!is_directory))
            .any(|part| prunes_directory(part, overrides))
}

/// A nested repository resets inherited Git rules. Its private excludes
/// live in .git, so check pruning on the worktree, not the metadata path.
fn git_rule_path(root: &Path, path: &Path, overrides: &crate::ignore_rules::RootIgnore) -> bool {
    let named = |p: &Path, name: &str| p.file_name().is_some_and(|s| s.eq_ignore_ascii_case(name));
    let git = if named(path, ".git") {
        Some(path)
    } else {
        let info = if named(path, "exclude") {
            path.parent()
        } else {
            Some(path)
        };
        info.filter(|p| named(p, "info"))
            .and_then(Path::parent)
            .filter(|p| named(p, ".git"))
    };
    git.and_then(Path::parent).is_some_and(|repo| {
        rel_posix_under(root, repo)
            .is_some_and(|rel| rel.is_empty() || !in_pruned_directory(repo, &rel, true, overrides))
    })
}

/// Git can track files even under default-pruned directories. Resolve only these two
/// high-volume prefixes, lazily on the sync pool, never from the OS notification thread.
enum TrackedOutputs {
    Known(BTreeSet<PathBuf>),
    Uncertain,
}

impl TrackedOutputs {
    fn load(root: &Path) -> Self {
        let Some(git_root) = crate::paths::find_git_root(root) else {
            return Self::Known(BTreeSet::new());
        };
        // A linked worktree's index is outside this watch. Do not cache a negative answer.
        if git_root != root
            || !root
                .join(".git")
                .symlink_metadata()
                .is_ok_and(|m| m.is_dir())
            || [
                "GIT_DIR",
                "GIT_WORK_TREE",
                "GIT_INDEX_FILE",
                "GIT_LITERAL_PATHSPECS",
                "GIT_NOGLOB_PATHSPECS",
            ]
            .iter()
            .any(|key| std::env::var_os(key).is_some())
        {
            return Self::Uncertain;
        }
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return Self::Uncertain;
        };
        const LIMIT: usize = 2 * 1024 * 1024;
        let out = runtime.block_on(crate::git::exec_hardened_git_raw_async(
            &[
                "ls-files",
                "--cached",
                "-z",
                "--",
                ":(icase,glob)**/target/**",
                ":(icase,glob)**/node_modules/**",
                ":(icase,glob)**/target",
                ":(icase,glob)**/node_modules",
            ],
            root,
            1_000,
            LIMIT + 1,
            1024,
        ));
        if out.exit_code != Some(0)
            || out.timed_out
            || out.error.is_some()
            || !out.stderr.is_empty()
            || out.stdout.len() > LIMIT
            || (!out.stdout.is_empty() && !out.stdout.ends_with(&[0]))
        {
            return Self::Uncertain;
        }
        let Ok(paths) = std::str::from_utf8(&out.stdout) else {
            return Self::Uncertain;
        };
        Self::Known(
            paths
                .split_terminator('\0')
                .map(|rel| PathBuf::from(rel.to_lowercase()))
                .collect(),
        )
    }

    fn is_empty(&self) -> bool {
        matches!(self, Self::Known(paths) if paths.is_empty())
    }

    fn overlaps(&self, key: &Path) -> bool {
        let Self::Known(paths) = self else {
            return true;
        };
        overlaps_path(paths, key)
    }
}

/// Explicit write-through paths that must bypass `(len, mtime_ns)` reuse on full catalog sync
/// so equal-length same-tick edits are never masked by stale fingerprints.
#[derive(Debug, Default)]
pub(super) struct ForcedRehash {
    pub(super) all: bool,
    pub(super) keys: HashSet<PathBuf>,
    /// Entries without resident content may still have a cached parse from before the gap.
    pub(super) after_idle: bool,
}

impl ForcedRehash {
    pub(super) fn matches_path(&self, abs_path: &Path) -> bool {
        self.all
            || (!self.keys.is_empty()
                && abs_lookup_key(abs_path)
                    .ancestors()
                    .any(|p| self.keys.contains(p)))
    }
}

#[derive(Default)]
pub(super) struct DirtyState {
    pub(super) directory_overrides: Arc<crate::ignore_rules::RootIgnore>,
    pub(super) full_rescan: bool,
    pub(super) dirty_paths: HashSet<PathBuf>,
    /// Dirty paths from create/remove/rename or write-through events; a tracked directory in this
    /// set promotes to `full_rescan` so same-name recreation/rename never leaves ghost files.
    pub(super) structural_dirty_paths: HashSet<PathBuf>,
    /// Normalized lookup keys (`abs_lookup_key`) of explicit write-through files that must reload
    /// from disk during a full catalog rescan even if `(len, mtime_ns)` matches.
    pub(super) forced_rehash_paths: HashSet<PathBuf>,
    /// Bounded overflow fallback for `forced_rehash_paths`.
    pub(super) force_rehash_all: bool,
    pub(super) pending_unreadable: HashMap<PathBuf, (PathBuf, Instant, u8)>,
    pub(super) git_meta_dirty: bool,
    pub(super) worktree_event_dirty: bool,
    tracked_outputs: Option<TrackedOutputs>,
    output_index_generation: u64,
    pending_outputs: HashSet<PathBuf>,
    pending_outputs_overflow: bool,
    pub(super) root_removed: bool,
    pub(super) restart_watcher: bool,
}

impl DirtyState {
    pub(super) fn has_pending_outputs(&self) -> bool {
        !self.pending_outputs.is_empty()
    }

    fn mark_full_rescan(&mut self) {
        self.forget_tracked_outputs();
        self.full_rescan = true;
        self.force_rehash_all = true;
        self.forced_rehash_paths.clear();
        self.worktree_event_dirty = true;
        self.git_meta_dirty = true;
        self.dirty_paths.clear();
        self.structural_dirty_paths.clear();
    }

    fn forget_tracked_outputs(&mut self) {
        self.output_index_generation = self.output_index_generation.wrapping_add(1);
        self.tracked_outputs = None;
    }

    fn note_worktree_event(&mut self, rel: &str, known_file: bool) {
        if self.worktree_event_dirty {
            return;
        }
        let directories = if known_file {
            rel.rsplit_once('/').map_or("", |(parent, _)| parent)
        } else {
            rel
        };
        if !directories.split('/').any(is_output_dir) {
            self.worktree_event_dirty = true;
            return;
        }
        if self
            .tracked_outputs
            .as_ref()
            .is_some_and(TrackedOutputs::is_empty)
        {
            return;
        }
        let key = PathBuf::from(rel.to_lowercase());
        if let Some(tracked) = &self.tracked_outputs {
            self.worktree_event_dirty = tracked.overlaps(&key);
        } else if self.pending_outputs.len() < DIRTY_PATH_PROMOTE_THRESHOLD {
            self.pending_outputs.insert(key);
        } else {
            self.pending_outputs_overflow = true;
        }
    }
}

fn unreadable_retry_delay(prev_attempts: u8) -> Duration {
    match prev_attempts {
        0 => Duration::ZERO,
        1 => Duration::from_millis(50),
        2 => Duration::from_millis(200),
        3 => Duration::from_millis(500),
        4 => Duration::from_secs(1),
        5 => Duration::from_secs(2),
        _ => Duration::from_secs(5),
    }
}

/// The registration lives until idle collection, eviction or a backend change.
pub(super) struct RepoWatcher {
    _watcher: RecommendedWatcher,
    identity: (u32, u64),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CatalogRootIdentity {
    FileId((u32, u64)),
    Unsupported,
}

fn unsupported_file_id(err: &std::io::Error) -> bool {
    const ERROR_INVALID_FUNCTION: i32 = 1;
    const ERROR_NOT_SUPPORTED: i32 = 50;
    const ERROR_CALL_NOT_IMPLEMENTED: i32 = 120;
    matches!(
        err.raw_os_error(),
        Some(ERROR_INVALID_FUNCTION | ERROR_NOT_SUPPORTED | ERROR_CALL_NOT_IMPLEMENTED)
    )
}

impl RepoHandle {
    // Directory links can change without replacing the directory. Only compare
    // the volume and file ID of the target that notify actually follows.
    fn root_identity(&self) -> std::io::Result<(u32, u64)> {
        #[cfg(test)]
        (self.on_root_probe)(self)?;
        let id = agyrs_win32::win32::file_identity_and_links(&self.root, true)?;
        Ok((id.volume_serial, id.file_index))
    }

    /// Serialize classification with normal dirty draining, but release the callback mutex
    /// for Git I/O. A concurrent index replacement makes the entire batch uncertain.
    pub(super) fn lock_dirty_for_sync(&self) -> parking_lot::MutexGuard<'_, DirtyState> {
        let mut d = self.dirty.lock();
        if d.pending_outputs.is_empty() {
            return d;
        }
        if !d.worktree_event_dirty {
            let generation = d.output_index_generation;
            drop(d);
            let root = self.root.clone();
            let tracked = run_on_sync_pool(move || TrackedOutputs::load(&root));
            d = self.dirty.lock();
            if generation == d.output_index_generation {
                let hit = d.pending_outputs.iter().any(|p| tracked.overlaps(p))
                    || (d.pending_outputs_overflow && !tracked.is_empty());
                d.worktree_event_dirty |= hit;
                d.tracked_outputs = Some(tracked);
            } else {
                d.worktree_event_dirty = true;
            }
        }
        d.pending_outputs.clear();
        d.pending_outputs_overflow = false;
        d
    }

    pub(super) fn has_watcher_or_needs_restart(&self) -> bool {
        self.state.read().watcher_active || self.dirty.lock().restart_watcher
    }

    pub(super) fn take_idle_watcher(&self, idle: Duration) -> Option<RepoWatcher> {
        if self.last_watcher_access.lock().elapsed() < idle {
            return None;
        }
        let watcher = self.take_watcher()?;
        // Keep the pre-gap fingerprints and change stamps for the watch-before-walk restart.
        let mut dirty = self.dirty.lock();
        dirty.forget_tracked_outputs();
        dirty.full_rescan = true;
        dirty.restart_watcher = true;
        dirty.worktree_event_dirty = true;
        dirty.git_meta_dirty = true;
        Some(watcher)
    }

    /// Takes the OS watcher handle without dropping it under the registry lock.
    pub(super) fn take_watcher(&self) -> Option<RepoWatcher> {
        let watcher = self.watcher.lock().take()?;
        self.state.write().watcher_active = false;
        Some(watcher)
    }

    /// Drops the OS watcher handle (used on eviction or when root disappears).
    pub fn stop_watcher(&self) {
        let watcher = self.watcher.lock().take();
        self.state.write().watcher_active = false;
        drop(watcher);
    }

    /// Returns true if the watched root directory was removed on disk.
    pub(super) fn is_root_removed(&self) -> bool {
        let dirty = self.dirty.lock();
        dirty.root_removed
    }

    /// Marks the repository for a full catalog rescan (e.g. after external git drift).
    pub(super) fn mark_full_rescan(&self) {
        self.dirty.lock().mark_full_rescan();
    }

    /// Synchronously records write-through dirty paths right after `apply_edits` commits on disk.
    ///
    /// Invalidating AST cache and enqueueing dirty paths synchronously takes ~0.01 ms (zero disk
    /// re-read or trigram churn inside `apply_edits`) while guaranteeing zero race window for the
    /// immediately following read/search/graph call, which drains these paths before serving.
    pub fn apply_write_through(&self, committed_paths: &[PathBuf]) {
        if committed_paths.is_empty() {
            return;
        }
        let mut saw_root = false;
        let normalized: Vec<PathBuf> = committed_paths
            .iter()
            .map(|p| {
                let norm = normalize_event_path(p, &self.root);
                if path_is_under_dir(&self.root, &norm) {
                    saw_root = true;
                } else {
                    self.ast_cache.invalidate_canonical_path(&norm);
                }
                norm
            })
            .collect();
        if saw_root {
            self.ast_cache.invalidate_root(&self.root);
        }
        self.enqueue_write_through_normalized(normalized);
    }

    pub(super) fn apply_write_through_pre_normalized(&self, normalized: Vec<PathBuf>) {
        if normalized.is_empty() {
            return;
        }
        self.enqueue_write_through_normalized(normalized);
    }

    fn enqueue_write_through_normalized(&self, normalized: Vec<PathBuf>) {
        let mut d = self.dirty.lock();
        d.worktree_event_dirty = true;
        for norm in normalized {
            if path_is_under_dir(&self.root, &norm) {
                d.forget_tracked_outputs();
                d.force_rehash_all = true;
                d.forced_rehash_paths.clear();
                d.full_rescan = true;
                d.git_meta_dirty = true;
                d.dirty_paths.clear();
                d.structural_dirty_paths.clear();
                continue;
            }
            if !d.force_rehash_all {
                d.forced_rehash_paths.insert(abs_lookup_key(&norm));
                if d.forced_rehash_paths.len() > MAX_FORCED_REHASH_PATHS {
                    d.force_rehash_all = true;
                    d.forced_rehash_paths.clear();
                }
            }
            if d.full_rescan {
                continue;
            }
            if git_rule_path(&self.root, &norm, &d.directory_overrides)
                || norm
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|name| {
                        crate::ignore_rules::STANDARD_IGNORE_FILENAMES.contains(&name)
                    })
            {
                d.full_rescan = true;
                d.dirty_paths.clear();
                d.structural_dirty_paths.clear();
                continue;
            }
            d.structural_dirty_paths.insert(norm.clone());
            d.dirty_paths.insert(norm);
            if d.dirty_paths.len() > DIRTY_PATH_PROMOTE_THRESHOLD {
                d.full_rescan = true;
                d.dirty_paths.clear();
                d.structural_dirty_paths.clear();
            }
        }
    }

    pub(super) fn sync_unreadable_retries(
        &self,
        schedule_retries: bool,
        resolved_paths: &[PathBuf],
        still_unreadable: &[PathBuf],
        due_attempts: &HashMap<PathBuf, u8>,
    ) {
        if resolved_paths.is_empty() && still_unreadable.is_empty() {
            return;
        }
        let existing_unreadable: Vec<(PathBuf, PathBuf)> = if schedule_retries {
            still_unreadable
                .iter()
                .filter(|p| p.symlink_metadata().is_ok())
                .map(|p| (abs_lookup_key(p), p.clone()))
                .collect()
        } else {
            Vec::new()
        };

        let mut d = self.dirty.lock();
        for p in resolved_paths {
            d.pending_unreadable.remove(&abs_lookup_key(p));
        }
        if !schedule_retries {
            for p in still_unreadable {
                d.pending_unreadable.remove(&abs_lookup_key(p));
            }
            return;
        }
        let now = Instant::now();
        for (key, abs_path) in existing_unreadable {
            let prev = due_attempts
                .get(&key)
                .copied()
                .unwrap_or_else(|| d.pending_unreadable.get(&key).map_or(0, |(_, _, n)| *n));
            if prev >= MAX_UNREADABLE_RETRY_ATTEMPTS {
                d.pending_unreadable.remove(&key);
                continue;
            }
            let delay = unreadable_retry_delay(prev);
            d.pending_unreadable
                .insert(key, (abs_path, now + delay, prev.saturating_add(1)));
        }
    }

    #[cfg(test)]
    pub(super) fn pending_unreadable_count(&self) -> usize {
        self.dirty.lock().pending_unreadable.len()
    }

    #[cfg(test)]
    pub(super) fn expire_pending_unreadable_for_test(&self) {
        let past = Instant::now() - Duration::from_secs(1);
        for (_, retry_after, _) in self.dirty.lock().pending_unreadable.values_mut() {
            *retry_after = past;
        }
    }

    #[cfg(test)]
    pub(super) fn deliver_notify_event_for_test(&self, event: Event) {
        handle_notify_event(Ok(event), &self.root, &self.dirty);
    }

    // Keep the original registration identity across the detached walk, even
    // if another caller stops the watcher before the catalog is committed.
    pub(super) fn catalog_root_identity(&self, watched: bool) -> Option<CatalogRootIdentity> {
        if watched {
            return self
                .watcher
                .lock()
                .as_ref()
                .map(|watch| CatalogRootIdentity::FileId(watch.identity));
        }
        if self.is_ephemeral() {
            return None;
        }
        match self.root_identity() {
            Ok(id) => Some(CatalogRootIdentity::FileId(id)),
            // Only unmonitored walks can proceed without an ID. Enumerate the
            // directory independently since metadata() may require the same API.
            Err(err) if unsupported_file_id(&err) && self.root.read_dir().is_ok() => {
                Some(CatalogRootIdentity::Unsupported)
            }
            Err(_) => None,
        }
    }

    pub(super) fn catalog_root_matches(
        &self,
        expected: Option<CatalogRootIdentity>,
        watched: bool,
    ) -> bool {
        self.is_ephemeral()
            || (expected.is_some()
                && self.catalog_root_identity(false) == expected
                && (!watched || self.catalog_root_identity(true) == expected))
    }

    pub(super) fn watcher_root_changed(&self) -> bool {
        let expected = self.catalog_root_identity(true);
        expected.is_some() && self.catalog_root_identity(false) != expected
    }

    // Called under sync_lock. Drop the old watcher before draining its last
    // notifications and invalidate parses even for paths outside the catalog.
    pub(super) fn discard_replaced_watcher(&self) {
        self.stop_watcher();
        self.ast_cache.invalidate_root(&self.root);
        let mut dirty = self.dirty.lock();
        dirty.mark_full_rescan();
        dirty.pending_unreadable.clear();
        dirty.restart_watcher = true;
    }

    pub(super) fn start_watcher(&self) -> bool {
        let Ok(identity) = self.root_identity() else {
            return false;
        };
        let dirty = Arc::clone(&self.dirty);
        let root_for_cb = self.root.clone();
        let watcher_res = notify::recommended_watcher(move |res: notify::Result<Event>| {
            handle_notify_event(res, &root_for_cb, &dirty);
        });
        let Ok(mut watcher) = watcher_res else {
            return false;
        };
        if watcher.watch(&self.root, RecursiveMode::Recursive).is_err() {
            return false;
        }
        // The path can be rebound while notify opens its own directory handle.
        if self.root_identity().ok() != Some(identity) {
            return false;
        }
        *self.watcher.lock() = Some(RepoWatcher {
            _watcher: watcher,
            identity,
        });
        true
    }
}

pub(super) fn handle_notify_event(
    res: notify::Result<Event>,
    root: &Path,
    dirty: &Arc<Mutex<DirtyState>>,
) {
    let mut dirty = dirty.lock();
    match res {
        Ok(event) if !event.need_rescan() => {
            record_paths(event.kind, event.paths, root, &mut dirty)
        }
        _ => dirty.mark_full_rescan(),
    }
}

fn record_paths(
    kind: EventKind,
    paths: impl IntoIterator<Item = PathBuf>,
    root: &Path,
    d: &mut DirtyState,
) {
    let is_structural = matches!(
        kind,
        EventKind::Create(CreateKind::Folder) | EventKind::Remove(RemoveKind::Folder)
    );
    let known_file = matches!(
        kind,
        EventKind::Create(CreateKind::File)
            | EventKind::Remove(RemoveKind::File)
            | EventKind::Modify(ModifyKind::Data(_))
    );
    let is_lifecycle_or_rename = matches!(
        kind,
        EventKind::Any
            | EventKind::Create(_)
            | EventKind::Remove(_)
            | EventKind::Modify(ModifyKind::Name(_))
            | EventKind::Other
    );

    for raw_path in paths {
        let path = strip_windows_verbatim(raw_path);
        let Some(rel_posix) = rel_posix_under(root, &path) else {
            continue;
        };
        if rel_posix.is_empty() {
            if matches!(kind, EventKind::Remove(_)) {
                d.root_removed = true;
                d.full_rescan = true;
            }
            continue;
        }

        let first_seg = rel_posix.split('/').next().unwrap_or("");
        if first_seg.eq_ignore_ascii_case(".git") {
            let rel_cmp = rel_posix.to_ascii_lowercase();
            if rel_cmp.starts_with(".git/objects") || rel_cmp.starts_with(".git/logs") {
                continue;
            }
            if git_rule_path(root, &path, &d.directory_overrides) {
                d.full_rescan = true;
            }
            if matches!(
                rel_cmp.as_str(),
                ".git" | ".git/index" | ".git/config" | ".git/config.worktree"
            ) || rel_cmp.starts_with(".git/sharedindex.")
            {
                d.forget_tracked_outputs();
            }
            d.git_meta_dirty = true;
            continue;
        }

        let file_name = rel_posix.rsplit('/').next().unwrap_or(&rel_posix);
        if is_agy_transient_file(file_name) {
            continue;
        }

        // Diff visibility and catalog membership are independent. `dist/` and `vendor/`
        // still invalidate worktree diffs even when the walk prunes the entire directory.
        d.note_worktree_event(&rel_posix, known_file);

        if git_rule_path(root, &path, &d.directory_overrides) {
            d.full_rescan = true;
            continue;
        }

        // The walk prunes directories only. Leave ambiguous leaf events to the stat pass:
        // a regular file or a symlink can also be called `target` or `vendor`.
        if in_pruned_directory(&path, &rel_posix, is_structural, &d.directory_overrides) {
            continue;
        }

        if crate::ignore_rules::STANDARD_IGNORE_FILENAMES.contains(&file_name) {
            d.full_rescan = true;
            continue;
        }

        if is_structural {
            d.full_rescan = true;
            continue;
        }

        if !d.full_rescan {
            if is_lifecycle_or_rename {
                d.structural_dirty_paths.insert(path.clone());
            }
            d.dirty_paths.insert(path);
            if d.dirty_paths.len() > DIRTY_PATH_PROMOTE_THRESHOLD {
                d.full_rescan = true;
                d.dirty_paths.clear();
                d.structural_dirty_paths.clear();
            }
        }
    }
}

pub(super) fn abs_lookup_key(path: &Path) -> PathBuf {
    platform_path_key(normalize_lexical(&strip_windows_verbatim(
        path.to_path_buf(),
    )))
}

pub(super) fn platform_path_key(path: PathBuf) -> PathBuf {
    PathBuf::from(to_posix_path(&path.to_string_lossy()).to_ascii_lowercase())
}

pub(super) fn path_is_under_dir(path: &Path, dir: &Path) -> bool {
    let p_lossy = path.to_string_lossy();
    let d_lossy = dir.to_string_lossy();
    let pb = p_lossy.as_bytes();
    let db = d_lossy.as_bytes();
    if pb.is_ascii() && db.is_ascii() {
        let mut d_len = db.len();
        while d_len > 0 && (db[d_len - 1] == b'\\' || db[d_len - 1] == b'/') {
            if d_len == 3 && db[1] == b':' {
                break;
            }
            d_len -= 1;
        }
        if pb.len() < d_len {
            return false;
        }
        for i in 0..d_len {
            let a = if pb[i] == b'/' {
                b'\\'
            } else {
                pb[i].to_ascii_lowercase()
            };
            let b = if db[i] == b'/' {
                b'\\'
            } else {
                db[i].to_ascii_lowercase()
            };
            if a != b {
                return false;
            }
        }
        return pb.len() == d_len
            || pb[d_len] == b'\\'
            || pb[d_len] == b'/'
            || (d_len > 0 && (db[d_len - 1] == b'\\' || db[d_len - 1] == b'/'));
    }

    let p_norm = p_lossy.to_lowercase().replace('/', "\\");
    let d_norm = d_lossy.to_lowercase().replace('/', "\\");
    let pb = p_norm.as_bytes();
    let db = d_norm.as_bytes();
    let mut d_len = db.len();
    while d_len > 0 && db[d_len - 1] == b'\\' {
        if d_len == 3 && db[1] == b':' {
            break;
        }
        d_len -= 1;
    }
    pb.len() >= d_len
        && pb[..d_len] == db[..d_len]
        && (pb.len() == d_len || pb[d_len] == b'\\' || (d_len > 0 && db[d_len - 1] == b'\\'))
}

pub(super) fn normalize_event_path(path: &Path, root: &Path) -> PathBuf {
    let lex = normalize_lexical(&strip_windows_verbatim(path.to_path_buf()));
    if rel_posix_under(root, &lex).is_some() {
        return lex;
    }
    canonicalize_best_effort(&lex)
}

/// Checks whether `root` resides inside the OS temporary directory.
/// On Windows, holding an OS `ReadDirectoryChangesW` handle on short-lived temp dirs
/// can cause `fs.rmSync` in test harnesses to hit `EBUSY`; those directories use fast
/// stat-diff sync instead of an open watcher handle.
pub(super) fn is_ephemeral_temp_dir(root: &Path) -> bool {
    let temp_root = canonicalize_best_effort(&std::env::temp_dir());
    let norm_root = canonicalize_best_effort(root);
    path_is_under_dir(&norm_root, &temp_root)
}

pub fn is_agy_transient_file(name: &str) -> bool {
    name.starts_with(".agy-lock-")
        || (name.starts_with('.')
            && (name.contains(".agy-tmp-")
                || name.contains(".agy-bak-")
                || name.contains(".agy-rb-")
                || name.contains(".agy-link-")))
}

pub(super) fn is_manifest_rel_path(rel_posix: &str) -> bool {
    let file_name = rel_posix.rsplit('/').next().unwrap_or(rel_posix);
    matches!(
        file_name,
        "Cargo.toml" | "package.json" | "pnpm-workspace.yaml" | "go.mod"
    ) || (file_name.ends_with(".json")
        && (file_name.starts_with("tsconfig") || file_name.starts_with("jsconfig")))
}

#[cfg(test)]
#[path = "repo_watch_tests.rs"]
mod tests;
