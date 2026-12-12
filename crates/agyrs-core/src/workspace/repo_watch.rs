//! OS file-watcher lifecycle, dirty event ingestion, write-through queuing, and path keys.

use super::ast_cache::FileFingerprint;
use super::repo::RepoHandle;
use crate::paths::{
    DEFAULT_IGNORE_DIRS, canonicalize_best_effort, normalize_lexical, rel_posix_under,
    strip_windows_verbatim, to_posix_path,
};
use notify::event::{CreateKind, ModifyKind, RemoveKind};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// If dirty paths exceed this threshold between syncs, promote to a full catalog rescan (`full_rescan`).
const DIRTY_PATH_PROMOTE_THRESHOLD: usize = 256;
/// Upper bound on explicit write-through paths tracked for forced content reload during a full rescan.
const MAX_FORCED_REHASH_PATHS: usize = 512;
const MAX_UNREADABLE_RETRY_ATTEMPTS: u8 = 8;

/// Explicit write-through paths that must bypass `(len, mtime_ns)` reuse on full catalog sync
/// so equal-length same-tick edits are never masked by stale fingerprints.
#[derive(Debug, Default)]
pub(super) struct ForcedRehash {
    pub(super) all: bool,
    pub(super) keys: HashSet<PathBuf>,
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
    pub(super) root_removed: bool,
    pub(super) restart_watcher: bool,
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

/// Live repository watcher handle (`ReadDirectoryChangesW` on Windows).
pub(super) type RepoWatcher = RecommendedWatcher;

impl RepoHandle {
    pub(super) fn has_watcher_or_needs_restart(&self) -> bool {
        self.state.read().watcher_active || self.dirty.lock().restart_watcher
    }

    pub(super) fn take_idle_watcher(&self, idle: Duration) -> Option<RepoWatcher> {
        if self.last_watcher_access.lock().elapsed() < idle {
            return None;
        }
        let watcher = self.watcher.lock().take()?;
        let mut state = self.state.write();
        state.watcher_active = false;
        // Files may be replaced with the same size and mtime while nobody is listening.
        for file in &mut state.files {
            file.fingerprint = FileFingerprint::INVALID;
        }
        state.refresh_decode_skip_indices();
        #[cfg(debug_assertions)]
        state.debug_assert_invariants();
        drop(state);
        self.ast_cache.invalidate_root(&self.root);
        let mut dirty = self.dirty.lock();
        dirty.full_rescan = true;
        dirty.restart_watcher = true;
        dirty.worktree_event_dirty = true;
        dirty.git_meta_dirty = true;
        Some(watcher)
    }

    /// Drops the OS watcher handle (used on eviction or when root disappears).
    pub fn stop_watcher(&self) {
        let mut w = self.watcher.lock();
        *w = None;
        self.state.write().watcher_active = false;
    }

    /// Returns true if the watched root directory was removed on disk.
    pub(super) fn is_root_removed(&self) -> bool {
        self.dirty.lock().root_removed
    }

    /// Marks the repository for a full catalog rescan (e.g. after external git drift).
    pub(super) fn mark_full_rescan(&self) {
        let mut d = self.dirty.lock();
        d.full_rescan = true;
        d.force_rehash_all = true;
        d.forced_rehash_paths.clear();
        d.worktree_event_dirty = true;
        d.git_meta_dirty = true;
        d.dirty_paths.clear();
        d.structural_dirty_paths.clear();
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
            if norm
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| crate::ignore_rules::STANDARD_IGNORE_FILENAMES.contains(&name))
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

    pub(super) fn start_watcher(&self) -> bool {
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
        *self.watcher.lock() = Some(watcher);
        true
    }
}

pub(super) fn handle_notify_event(
    res: notify::Result<Event>,
    root: &Path,
    dirty: &Arc<Mutex<DirtyState>>,
) {
    let Ok(event) = res else {
        let mut d = dirty.lock();
        d.full_rescan = true;
        d.git_meta_dirty = true;
        d.worktree_event_dirty = true;
        return;
    };

    if event.need_rescan() {
        let mut d = dirty.lock();
        d.full_rescan = true;
        d.git_meta_dirty = true;
        d.worktree_event_dirty = true;
        return;
    }

    let is_structural = matches!(
        event.kind,
        EventKind::Create(CreateKind::Folder) | EventKind::Remove(RemoveKind::Folder)
    );
    let is_lifecycle_or_rename = matches!(
        event.kind,
        EventKind::Any
            | EventKind::Create(_)
            | EventKind::Remove(_)
            | EventKind::Modify(ModifyKind::Name(_))
            | EventKind::Other
    );

    let mut d = dirty.lock();
    for raw_path in event.paths {
        let path = strip_windows_verbatim(raw_path);
        let Some(rel_posix) = rel_posix_under(root, &path) else {
            continue;
        };
        if rel_posix.is_empty() {
            if matches!(event.kind, EventKind::Remove(_)) {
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
            if rel_cmp == ".git/info/exclude" {
                d.full_rescan = true;
            }
            d.git_meta_dirty = true;
            continue;
        }

        let file_name = rel_posix.rsplit('/').next().unwrap_or(&rel_posix);
        if is_agy_transient_file(file_name) {
            continue;
        }

        // Any non-`.git` non-transient path change (including tracked files inside `vendor/`,
        // `dist/`, `.github/`, or force-added gitignored files) invalidates worktree diff caches
        // without triggering unnecessary catalog rescans.
        d.worktree_event_dirty = true;

        // Ignore catalog churn under DEFAULT_IGNORE_DIRS (node_modules, target, dist, etc.).
        let ignored_dir_hit = rel_posix
            .split('/')
            .any(|seg| DEFAULT_IGNORE_DIRS.contains(&seg))
            && path
                .ancestors()
                .take_while(|part| *part != root)
                .any(|part| {
                    part.file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| DEFAULT_IGNORE_DIRS.contains(&name))
                        && !d.directory_overrides.allows_default_dir(part)
                });
        if ignored_dir_hit {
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
    #[cfg(windows)]
    {
        PathBuf::from(to_posix_path(&path.to_string_lossy()).to_ascii_lowercase())
    }
    #[cfg(not(windows))]
    {
        PathBuf::from(to_posix_path(&path.to_string_lossy()))
    }
}

pub(super) fn path_is_under_dir(path: &Path, dir: &Path) -> bool {
    let p_lossy = path.to_string_lossy();
    let d_lossy = dir.to_string_lossy();
    let pb = p_lossy.as_bytes();
    let db = d_lossy.as_bytes();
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
    pb.len() == d_len
        || pb[d_len] == b'\\'
        || pb[d_len] == b'/'
        || (d_len > 0 && (db[d_len - 1] == b'\\' || db[d_len - 1] == b'/'))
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
