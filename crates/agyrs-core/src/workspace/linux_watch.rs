//! Linux shared single-instance `inotify` watcher with directory pruning and automatic
//! low-frequency polling fallback on `ENOSPC` / `EMFILE` watch-limit exhaustion.
//!
//! Cross-platform pruning and error-classification helpers are always compiled and unit-tested
//! on every OS; the shared `INotifyWatcher` + single-thread fallback poller activates on Linux.

use crate::paths::DEFAULT_IGNORE_DIRS;
use ignore::WalkBuilder;
use std::path::{Path, PathBuf};

/// Maximum non-ignored directories registered per repository on the shared Linux `inotify`
/// instance before automatically degrading that repository to the pruned polling fallback.
pub(super) const MAX_LINUX_WATCH_DIRS_PER_REPO: usize = 4_096;

/// Returned when a repository contains more non-ignored directories than the configured watch cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct WatchDirCapExceeded;

/// Active backend mode for a Linux repository watch lease.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LinuxWatchMode {
    SharedInotify,
    PollingFallback,
}

/// Returns `true` for directory basenames that should never consume an `inotify` watch descriptor
/// during recursive source-tree pruning.
pub(super) fn should_prune_watch_dir_name(name: &str) -> bool {
    name == ".git" || DEFAULT_IGNORE_DIRS.contains(&name)
}

/// Returns `true` when `err` reflects a transient non-root subdirectory disappearing or
/// becoming unreadable between directory collection and `inotify_add_watch`.
pub(super) fn is_transient_subdir_watch_error(err: &notify::Error) -> bool {
    match &err.kind {
        notify::ErrorKind::PathNotFound => true,
        notify::ErrorKind::Io(io_err) => matches!(
            io_err.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
        ),
        _ => false,
    }
}
/// Returns `true` when `err` indicates OS `inotify` watch or file-descriptor exhaustion
/// (`ENOSPC`, `EMFILE`, `ENFILE`, or `notify::ErrorKind::MaxFilesWatch`).
pub(super) fn is_watch_limit_error(err: &notify::Error) -> bool {
    match &err.kind {
        notify::ErrorKind::MaxFilesWatch => true,
        notify::ErrorKind::Io(io_err) => {
            matches!(io_err.raw_os_error(), Some(23 | 24 | 28))
        }
        _ => {
            let msg = err.to_string().to_ascii_lowercase();
            msg.contains("inotify")
                && (msg.contains("limit")
                    || msg.contains("no space left")
                    || msg.contains("too many open files"))
        }
    }
}

/// Collects the pruned set of directories under `root` that should be watched non-recursively.
///
/// - Skips `DEFAULT_IGNORE_DIRS` (`node_modules`, `target`, `dist`, etc.) and gitignored subtrees.
/// - Watches `.git`, `.git/info`, and `.git/refs/**` for branch/HEAD/exclude updates while
///   skipping `.git/objects` and `.git/logs` (saving hundreds of `inotify` descriptors per repo).
/// - Returns `Err(WatchDirCapExceeded)` if the directory count exceeds `max_dirs`.
pub(super) fn collect_pruned_watch_dirs(
    root: &Path,
    max_dirs: usize,
) -> Result<Vec<PathBuf>, WatchDirCapExceeded> {
    collect_pruned_watch_dirs_inner(root, max_dirs, true)
}

#[cfg(target_os = "linux")]
fn collect_pruned_watch_dirs_best_effort(root: &Path, max_dirs: usize) -> Vec<PathBuf> {
    collect_pruned_watch_dirs_inner(root, max_dirs, false).unwrap_or_default()
}

fn collect_pruned_watch_dirs_inner(
    root: &Path,
    max_dirs: usize,
    strict_cap: bool,
) -> Result<Vec<PathBuf>, WatchDirCapExceeded> {
    if !root.is_dir() {
        return Ok(Vec::new());
    }
    let mut dirs = Vec::new();
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(false)
        .follow_links(false)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(true)
        .ignore(true)
        .parents(false)
        .add_custom_ignore_filename(".antigravityignore")
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            if !entry.file_type().is_some_and(|ft| ft.is_dir()) {
                return false;
            }
            !entry
                .file_name()
                .to_str()
                .is_some_and(should_prune_watch_dir_name)
        });

    for entry in builder.build().flatten() {
        if !entry.file_type().is_some_and(|ft| ft.is_dir()) {
            continue;
        }
        if dirs.len() >= max_dirs {
            if strict_cap {
                return Err(WatchDirCapExceeded);
            }
            break;
        }
        dirs.push(entry.into_path());
    }

    // Watch compact `.git` metadata directories while avoiding `.git/objects` and `.git/logs`.
    let git_dir = root.join(".git");
    if git_dir.is_dir() {
        if push_dir_capped(&mut dirs, git_dir.clone(), max_dirs).is_err() && strict_cap {
            return Err(WatchDirCapExceeded);
        }
        let info_dir = git_dir.join("info");
        if info_dir.is_dir()
            && push_dir_capped(&mut dirs, info_dir, max_dirs).is_err()
            && strict_cap
        {
            return Err(WatchDirCapExceeded);
        }
        let refs_dir = git_dir.join("refs");
        if refs_dir.is_dir()
            && collect_dir_tree_capped(&refs_dir, &mut dirs, max_dirs).is_err()
            && strict_cap
        {
            return Err(WatchDirCapExceeded);
        }
    }

    dirs.sort();
    dirs.dedup();
    Ok(dirs)
}

fn push_dir_capped(
    dirs: &mut Vec<PathBuf>,
    path: PathBuf,
    max_dirs: usize,
) -> Result<(), WatchDirCapExceeded> {
    if dirs.len() >= max_dirs {
        return Err(WatchDirCapExceeded);
    }
    dirs.push(path);
    Ok(())
}

fn collect_dir_tree_capped(
    start: &Path,
    dirs: &mut Vec<PathBuf>,
    max_dirs: usize,
) -> Result<(), WatchDirCapExceeded> {
    let mut stack = vec![start.to_path_buf()];
    while let Some(dir) = stack.pop() {
        push_dir_capped(dirs, dir.clone(), max_dirs)?;
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                stack.push(entry.path());
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
mod linux_impl {
    use super::{
        LinuxWatchMode, MAX_LINUX_WATCH_DIRS_PER_REPO, collect_pruned_watch_dirs,
        collect_pruned_watch_dirs_best_effort, is_transient_subdir_watch_error,
        is_watch_limit_error,
    };
    use crate::workspace::repo::{DirtyState, handle_notify_event};
    use notify::{Event, INotifyWatcher, RecursiveMode, Watcher};
    use parking_lot::{Condvar, Mutex, RwLock};
    use std::collections::{HashMap, HashSet};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, OnceLock};
    use std::time::{Duration, Instant, UNIX_EPOCH};

    const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(2);

    #[derive(Clone)]
    struct RouteEntry {
        root: PathBuf,
        dirty: Arc<Mutex<DirtyState>>,
    }

    struct SharedInotifyHub {
        watcher: Option<INotifyWatcher>,
        routes: Arc<RwLock<HashMap<u64, RouteEntry>>>,
        repo_dirs: HashMap<u64, HashSet<PathBuf>>,
        dir_refcounts: HashMap<PathBuf, usize>,
    }

    impl SharedInotifyHub {
        fn new() -> Self {
            Self {
                watcher: None,
                routes: Arc::new(RwLock::new(HashMap::new())),
                repo_dirs: HashMap::new(),
                dir_refcounts: HashMap::new(),
            }
        }

        fn init_watcher_if_needed(&mut self) -> Result<(), notify::Error> {
            if self.watcher.is_none() {
                let routes = Arc::clone(&self.routes);
                let watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
                    dispatch_shared_event(res, &routes);
                })?;
                self.watcher = Some(watcher);
            }
            Ok(())
        }

        fn rollback_added(
            watcher: &mut INotifyWatcher,
            dir_refcounts: &mut HashMap<PathBuf, usize>,
            newly_added_globally: &[PathBuf],
            added_to_repo: &[PathBuf],
        ) {
            for added in newly_added_globally {
                let _ = watcher.unwatch(added);
                dir_refcounts.remove(added);
            }
            for kept in added_to_repo {
                if !newly_added_globally.contains(kept)
                    && let Some(c) = dir_refcounts.get_mut(kept)
                {
                    *c = c.saturating_sub(1);
                }
            }
        }

        fn register(
            &mut self,
            id: u64,
            root: PathBuf,
            dirty: Arc<Mutex<DirtyState>>,
            dirs: &[PathBuf],
        ) -> Result<(), notify::Error> {
            self.init_watcher_if_needed()?;
            let Self {
                watcher,
                routes,
                repo_dirs,
                dir_refcounts,
            } = self;
            let watcher = watcher
                .as_mut()
                .ok_or_else(|| notify::Error::generic("shared inotify watcher unavailable"))?;
            let mut newly_added_globally = Vec::new();
            let mut added_to_repo = Vec::new();
            let mut repo_set = HashSet::with_capacity(dirs.len());

            for dir in dirs {
                if repo_set.contains(dir) {
                    continue;
                }
                let count = dir_refcounts.get(dir).copied().unwrap_or(0);
                if count == 0 {
                    if let Err(err) = watcher.watch(dir, RecursiveMode::NonRecursive) {
                        if dir != &root && is_transient_subdir_watch_error(&err) {
                            continue;
                        }
                        Self::rollback_added(
                            watcher,
                            dir_refcounts,
                            &newly_added_globally,
                            &added_to_repo,
                        );
                        return Err(err);
                    }
                    dir_refcounts.insert(dir.clone(), 1);
                    newly_added_globally.push(dir.clone());
                } else {
                    dir_refcounts.insert(dir.clone(), count + 1);
                }
                added_to_repo.push(dir.clone());
                repo_set.insert(dir.clone());
            }

            repo_dirs.insert(id, repo_set);
            routes.write().insert(id, RouteEntry { root, dirty });
            Ok(())
        }

        fn refresh_dirs(
            &mut self,
            id: u64,
            root: &Path,
            dirs: &[PathBuf],
        ) -> Result<(), notify::Error> {
            let Some(existing) = self.repo_dirs.get(&id).cloned() else {
                return Ok(());
            };
            let desired: HashSet<PathBuf> = dirs.iter().cloned().collect();
            let to_add: Vec<PathBuf> = desired.difference(&existing).cloned().collect();
            let to_remove: Vec<PathBuf> = existing.difference(&desired).cloned().collect();
            let retained: Vec<PathBuf> = desired.intersection(&existing).cloned().collect();

            self.init_watcher_if_needed()?;
            let Self {
                watcher,
                repo_dirs,
                dir_refcounts,
                ..
            } = self;
            let watcher = watcher
                .as_mut()
                .ok_or_else(|| notify::Error::generic("shared inotify watcher unavailable"))?;
            let mut newly_added_globally = Vec::new();
            let mut added_to_repo = Vec::new();

            for dir in &to_add {
                let count = dir_refcounts.get(dir).copied().unwrap_or(0);
                if count == 0 {
                    if let Err(err) = watcher.watch(dir, RecursiveMode::NonRecursive) {
                        if dir != root && is_transient_subdir_watch_error(&err) {
                            continue;
                        }
                        Self::rollback_added(
                            watcher,
                            dir_refcounts,
                            &newly_added_globally,
                            &added_to_repo,
                        );
                        return Err(err);
                    }
                    dir_refcounts.insert(dir.clone(), 1);
                    newly_added_globally.push(dir.clone());
                } else {
                    dir_refcounts.insert(dir.clone(), count + 1);
                }
                added_to_repo.push(dir.clone());
            }

            // Re-bind retained paths so directories replaced in place (`rm -rf d && mkdir d`
            // or atomic directory swap) get an inotify watch on their new inode.
            for dir in &retained {
                if let Err(err) = watcher.watch(dir, RecursiveMode::NonRecursive) {
                    if is_watch_limit_error(&err) {
                        Self::rollback_added(
                            watcher,
                            dir_refcounts,
                            &newly_added_globally,
                            &added_to_repo,
                        );
                        return Err(err);
                    }
                    if dir != root && is_transient_subdir_watch_error(&err) {
                        continue;
                    }
                }
            }

            for dir in &to_remove {
                if let Some(count) = dir_refcounts.get_mut(dir) {
                    if *count <= 1 {
                        let _ = watcher.unwatch(dir);
                        dir_refcounts.remove(dir);
                    } else {
                        *count -= 1;
                    }
                }
            }

            if let Some(entry) = repo_dirs.get_mut(&id) {
                for dir in to_remove {
                    entry.remove(&dir);
                }
                for dir in added_to_repo {
                    entry.insert(dir);
                }
            }
            Ok(())
        }

        fn unregister(&mut self, id: u64) {
            self.routes.write().remove(&id);
            let Some(dirs) = self.repo_dirs.remove(&id) else {
                return;
            };
            for dir in dirs {
                let remove_now = match self.dir_refcounts.get_mut(&dir) {
                    Some(c) if *c <= 1 => {
                        self.dir_refcounts.remove(&dir);
                        true
                    }
                    Some(c) => {
                        *c -= 1;
                        false
                    }
                    None => false,
                };
                if remove_now && let Some(ref mut watcher) = self.watcher {
                    let _ = watcher.unwatch(&dir);
                }
            }
        }
    }

    fn dispatch_shared_event(
        res: notify::Result<Event>,
        routes: &Arc<RwLock<HashMap<u64, RouteEntry>>>,
    ) {
        match res {
            Err(err) => {
                let targets: Vec<RouteEntry> = routes.read().values().cloned().collect();
                for entry in targets {
                    handle_notify_event(
                        Err(notify::Error::generic(&err.to_string())),
                        &entry.root,
                        &entry.dirty,
                    );
                }
            }
            Ok(event) => {
                let targets: Vec<RouteEntry> = {
                    let guard = routes.read();
                    guard
                        .values()
                        .filter(|entry| {
                            event.need_rescan()
                                || event.paths.iter().any(|p| p.starts_with(&entry.root))
                        })
                        .cloned()
                        .collect()
                };
                for entry in targets {
                    handle_notify_event(Ok(event.clone()), &entry.root, &entry.dirty);
                }
            }
        }
    }

    fn shared_inotify_hub() -> &'static Mutex<SharedInotifyHub> {
        static HUB: OnceLock<Mutex<SharedInotifyHub>> = OnceLock::new();
        HUB.get_or_init(|| Mutex::new(SharedInotifyHub::new()))
    }

    struct PollEntry {
        root: PathBuf,
        dirty: Arc<Mutex<DirtyState>>,
        interval: Duration,
        next_due: Instant,
        max_dirs: usize,
        last_digest: u64,
    }

    struct SharedPollHub {
        entries: Mutex<HashMap<u64, PollEntry>>,
        wake: Condvar,
    }

    impl SharedPollHub {
        fn global() -> &'static Arc<Self> {
            static POLL: OnceLock<Arc<SharedPollHub>> = OnceLock::new();
            POLL.get_or_init(|| {
                let hub = Arc::new(Self {
                    entries: Mutex::new(HashMap::new()),
                    wake: Condvar::new(),
                });
                let worker = Arc::clone(&hub);
                let _ = std::thread::Builder::new()
                    .name("agyrs-linux-poll".to_string())
                    .spawn(move || worker.run_loop());
                hub
            })
        }

        fn register(
            &self,
            id: u64,
            root: PathBuf,
            dirty: Arc<Mutex<DirtyState>>,
            interval: Duration,
            max_dirs: usize,
        ) {
            let initial_digest = compute_pruned_tree_digest(&root, max_dirs);
            let mut guard = self.entries.lock();
            guard.insert(
                id,
                PollEntry {
                    root,
                    dirty,
                    interval,
                    next_due: Instant::now() + interval,
                    max_dirs,
                    last_digest: initial_digest,
                },
            );
            self.wake.notify_one();
        }

        fn unregister(&self, id: u64) {
            self.entries.lock().remove(&id);
            self.wake.notify_one();
        }

        fn run_loop(self: Arc<Self>) {
            loop {
                let due: Vec<(u64, PathBuf, Arc<Mutex<DirtyState>>, usize, u64)> = {
                    let mut guard = self.entries.lock();
                    while guard.is_empty() {
                        self.wake.wait(&mut guard);
                    }
                    let now = Instant::now();
                    let next_wake = guard
                        .values()
                        .map(|e| e.next_due)
                        .min()
                        .unwrap_or(now + DEFAULT_POLL_INTERVAL);
                    if next_wake > now {
                        let _ = self.wake.wait_for(&mut guard, next_wake - now);
                        continue;
                    }
                    let mut ready = Vec::new();
                    for (&id, entry) in guard.iter_mut() {
                        if entry.next_due <= now {
                            entry.next_due = now + entry.interval;
                            ready.push((
                                id,
                                entry.root.clone(),
                                Arc::clone(&entry.dirty),
                                entry.max_dirs,
                                entry.last_digest,
                            ));
                        }
                    }
                    ready
                };

                for (id, root, dirty, max_dirs, prev_digest) in due {
                    let new_digest = compute_pruned_tree_digest(&root, max_dirs);
                    if new_digest != prev_digest {
                        if let Some(entry) = self.entries.lock().get_mut(&id) {
                            entry.last_digest = new_digest;
                        }
                        let mut d = dirty.lock();
                        if !root.exists() {
                            d.root_removed = true;
                        }
                        d.full_rescan = true;
                        d.worktree_event_dirty = true;
                        d.git_meta_dirty = true;
                    }
                }
            }
        }
    }

    fn fnv1a_mix(mut hash: u64, bytes: &[u8]) -> u64 {
        for &b in bytes {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
        }
        hash
    }

    fn mtime_nanos(meta: &std::fs::Metadata) -> u128 {
        meta.modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos())
    }

    /// Computes a lightweight FNV-1a digest over pruned directories' entry names, sizes, and mtimes
    /// (plus `.git/HEAD` and `.git/index`), skipping `node_modules`/`target`/`.git/objects`.
    fn compute_pruned_tree_digest(root: &Path, max_dirs: usize) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let Ok(root_meta) = std::fs::metadata(root) else {
            return 0;
        };
        h = fnv1a_mix(h, &mtime_nanos(&root_meta).to_le_bytes());

        let dirs = collect_pruned_watch_dirs_best_effort(root, max_dirs.max(16_384));
        for dir in dirs {
            h = fnv1a_mix(h, dir.as_os_str().as_encoded_bytes());
            if let Ok(meta) = std::fs::symlink_metadata(&dir) {
                h = fnv1a_mix(h, &mtime_nanos(&meta).to_le_bytes());
            }
            if let Ok(rd) = std::fs::read_dir(&dir) {
                let mut entries: Vec<(String, u64, u128)> = rd
                    .flatten()
                    .filter_map(|e| {
                        let name = e.file_name().to_string_lossy().into_owned();
                        let meta = std::fs::symlink_metadata(e.path()).ok()?;
                        Some((name, meta.len(), mtime_nanos(&meta)))
                    })
                    .collect();
                entries.sort_by(|a, b| a.0.cmp(&b.0));
                for (name, len, mt) in entries {
                    h = fnv1a_mix(h, name.as_bytes());
                    h = fnv1a_mix(h, &len.to_le_bytes());
                    h = fnv1a_mix(h, &mt.to_le_bytes());
                }
            }
        }
        h
    }

    static NEXT_LEASE_ID: AtomicU64 = AtomicU64::new(1);

    /// RAII lease tying one `RepoHandle` to either the shared Linux `inotify` hub or the shared
    /// low-frequency polling fallback. Dropping releases all watches / poll registrations.
    pub(crate) struct LinuxWatchLease {
        id: u64,
        root: PathBuf,
        dirty: Arc<Mutex<DirtyState>>,
        mode: LinuxWatchMode,
        max_dirs: usize,
        poll_interval: Duration,
    }

    impl LinuxWatchLease {
        pub(crate) fn start(root: PathBuf, dirty: Arc<Mutex<DirtyState>>) -> Option<Self> {
            Self::start_with_options(
                root,
                dirty,
                MAX_LINUX_WATCH_DIRS_PER_REPO,
                DEFAULT_POLL_INTERVAL,
            )
        }

        pub(crate) fn start_with_options(
            root: PathBuf,
            dirty: Arc<Mutex<DirtyState>>,
            max_dirs: usize,
            poll_interval: Duration,
        ) -> Option<Self> {
            if !root.is_dir() {
                return None;
            }
            let id = NEXT_LEASE_ID.fetch_add(1, Ordering::Relaxed);
            let mode = match collect_pruned_watch_dirs(&root, max_dirs) {
                Ok(dirs) => {
                    let mut hub = shared_inotify_hub().lock();
                    match hub.register(id, root.clone(), Arc::clone(&dirty), &dirs) {
                        Ok(()) => LinuxWatchMode::SharedInotify,
                        Err(err) if is_watch_limit_error(&err) => {
                            drop(hub);
                            SharedPollHub::global().register(
                                id,
                                root.clone(),
                                Arc::clone(&dirty),
                                poll_interval,
                                max_dirs,
                            );
                            LinuxWatchMode::PollingFallback
                        }
                        Err(_) => return None,
                    }
                }
                Err(_) => {
                    SharedPollHub::global().register(
                        id,
                        root.clone(),
                        Arc::clone(&dirty),
                        poll_interval,
                        max_dirs,
                    );
                    LinuxWatchMode::PollingFallback
                }
            };

            Some(Self {
                id,
                root,
                dirty,
                mode,
                max_dirs,
                poll_interval,
            })
        }

        /// Reconciles watched subdirectories after structural changes (e.g. new folder creation).
        /// Automatically degrades to the shared low-frequency poller on `ENOSPC` / `EMFILE` / cap.
        pub(crate) fn refresh_dirs(&mut self) {
            if self.mode != LinuxWatchMode::SharedInotify {
                return;
            }
            match collect_pruned_watch_dirs(&self.root, self.max_dirs) {
                Ok(dirs) => {
                    let mut hub = shared_inotify_hub().lock();
                    if let Err(err) = hub.refresh_dirs(self.id, &self.root, &dirs)
                        && is_watch_limit_error(&err)
                    {
                        hub.unregister(self.id);
                        drop(hub);
                        SharedPollHub::global().register(
                            self.id,
                            self.root.clone(),
                            Arc::clone(&self.dirty),
                            self.poll_interval,
                            self.max_dirs,
                        );
                        self.mode = LinuxWatchMode::PollingFallback;
                    }
                }
                Err(_) => {
                    shared_inotify_hub().lock().unregister(self.id);
                    SharedPollHub::global().register(
                        self.id,
                        self.root.clone(),
                        Arc::clone(&self.dirty),
                        self.poll_interval,
                        self.max_dirs,
                    );
                    self.mode = LinuxWatchMode::PollingFallback;
                }
            }
        }

        #[cfg(test)]
        pub(crate) fn mode(&self) -> LinuxWatchMode {
            self.mode
        }
    }

    impl Drop for LinuxWatchLease {
        fn drop(&mut self) {
            match self.mode {
                LinuxWatchMode::SharedInotify => {
                    shared_inotify_hub().lock().unregister(self.id);
                }
                LinuxWatchMode::PollingFallback => {
                    SharedPollHub::global().unregister(self.id);
                }
            }
        }
    }

    #[cfg(test)]
    pub(super) fn shared_hub_dir_count() -> usize {
        shared_inotify_hub().lock().dir_refcounts.len()
    }
}

#[cfg(target_os = "linux")]
pub(super) use linux_impl::LinuxWatchLease;

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn pruned_watch_dirs_skip_ignored_and_git_objects_while_keeping_sources_and_git_refs() {
        let base = std::env::temp_dir().join(format!(
            "agyrs-prune-watch-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        fs::create_dir_all(base.join("src/sub")).expect("src/sub");
        fs::create_dir_all(base.join("node_modules/pkg/deep")).expect("node_modules");
        fs::create_dir_all(base.join("target/debug")).expect("target");
        fs::create_dir_all(base.join(".git/objects/ab")).expect(".git/objects");
        fs::create_dir_all(base.join(".git/logs/refs")).expect(".git/logs");
        fs::create_dir_all(base.join(".git/refs/heads")).expect(".git/refs/heads");
        fs::create_dir_all(base.join("ignored_by_gitignore/child")).expect("ignored");
        fs::write(base.join(".gitignore"), "ignored_by_gitignore/\n").expect(".gitignore");

        let dirs =
            collect_pruned_watch_dirs(&base, MAX_LINUX_WATCH_DIRS_PER_REPO).expect("collect dirs");
        assert!(dirs.contains(&base));
        assert!(dirs.contains(&base.join("src")));
        assert!(dirs.contains(&base.join("src/sub")));
        assert!(dirs.contains(&base.join(".git")));
        assert!(dirs.contains(&base.join(".git/refs")));
        assert!(dirs.contains(&base.join(".git/refs/heads")));

        assert!(!dirs.iter().any(|p| p.ends_with("node_modules")));
        assert!(!dirs.iter().any(|p| p.ends_with("target")));
        assert!(!dirs.iter().any(|p| p.to_string_lossy().contains("objects")));
        assert!(!dirs.iter().any(|p| p.to_string_lossy().contains("logs")));
        assert!(
            !dirs
                .iter()
                .any(|p| p.to_string_lossy().contains("ignored_by_gitignore")),
            "gitignored directories should be pruned: {dirs:?}"
        );

        // Cap enforcement triggers clean WatchDirCapExceeded for fallback routing.
        assert!(collect_pruned_watch_dirs(&base, 2).is_err());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn classifies_watch_limit_errors_across_kinds() {
        assert!(is_watch_limit_error(&notify::Error::new(
            notify::ErrorKind::MaxFilesWatch
        )));
        assert!(is_watch_limit_error(&notify::Error::io(
            std::io::Error::from_raw_os_error(28)
        )));
        assert!(is_watch_limit_error(&notify::Error::io(
            std::io::Error::from_raw_os_error(24)
        )));
        assert!(!is_watch_limit_error(&notify::Error::io(
            std::io::Error::new(std::io::ErrorKind::NotFound, "missing")
        )));
        assert!(is_transient_subdir_watch_error(&notify::Error::new(
            notify::ErrorKind::PathNotFound
        )));
        assert!(is_transient_subdir_watch_error(&notify::Error::io(
            std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied")
        )));
        assert!(!is_transient_subdir_watch_error(&notify::Error::new(
            notify::ErrorKind::MaxFilesWatch
        )));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_shared_inotify_and_polling_fallback_detect_edits_and_release_cleanly() {
        use crate::workspace::repo::DirtyState;
        use parking_lot::Mutex;
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let root_a =
            std::env::temp_dir().join(format!("agyrs-lw-a-{}-{stamp}", std::process::id()));
        let root_b =
            std::env::temp_dir().join(format!("agyrs-lw-b-{}-{stamp}", std::process::id()));
        fs::create_dir_all(root_a.join("src")).expect("root_a/src");
        fs::create_dir_all(root_a.join("node_modules/huge")).expect("root_a/node_modules");
        fs::create_dir_all(root_b.join("pkg")).expect("root_b/pkg");
        fs::create_dir_all(root_b.join("sub1")).expect("root_b/sub1");
        fs::create_dir_all(root_b.join("sub2")).expect("root_b/sub2");

        let dirty_a = Arc::new(Mutex::new(DirtyState::default()));
        let lease_a = LinuxWatchLease::start(root_a.clone(), Arc::clone(&dirty_a))
            .expect("shared inotify lease");
        assert_eq!(lease_a.mode(), LinuxWatchMode::SharedInotify);
        assert!(linux_impl::shared_hub_dir_count() >= 2);

        fs::write(root_a.join("src/live.rs"), "pub fn live() {}\n").expect("write live.rs");
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let d = dirty_a.lock();
            if d.full_rescan || !d.dirty_paths.is_empty() {
                break;
            }
            drop(d);
            assert!(
                Instant::now() < deadline,
                "shared inotify missed file write"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(lease_a);

        // Force polling fallback via tight watch cap (2 dirs < 4 actual dirs).
        let dirty_b = Arc::new(Mutex::new(DirtyState::default()));
        let lease_b = LinuxWatchLease::start_with_options(
            root_b.clone(),
            Arc::clone(&dirty_b),
            2,
            Duration::from_millis(40),
        )
        .expect("polling fallback lease");
        assert_eq!(lease_b.mode(), LinuxWatchMode::PollingFallback);

        fs::write(root_b.join("pkg/polled.rs"), "pub fn polled() {}\n").expect("write polled.rs");
        let poll_deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if dirty_b.lock().full_rescan {
                break;
            }
            assert!(
                Instant::now() < poll_deadline,
                "polling fallback missed file write"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
        drop(lease_b);

        let _ = fs::remove_dir_all(&root_a);
        let _ = fs::remove_dir_all(&root_b);
    }
}
