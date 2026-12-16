use super::*;
use crate::workspace::{FileAstCache, WorkspaceEngine};
use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};

// A real workspace must be outside the OS temporary directory to take the resident path.
struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static ID: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::current_exe()
            .expect("test binary")
            .with_file_name(format!(
                "watch-{}-{}",
                std::process::id(),
                ID.fetch_add(1, Ordering::Relaxed)
            ));
        fs::create_dir(&root).expect("fixture");
        fs::create_dir(root.join(".git")).expect("isolate workspace");
        Self(canonicalize_best_effort(&root))
    }

    fn repo(&self) -> RepoHandle {
        RepoHandle::new(
            self.0.clone(),
            8 * 1024 * 1024,
            Arc::new(FileAstCache::new(1024 * 1024)),
            1,
            None,
        )
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn await_text(repo: &RepoHandle, rel: &str, expected: &str) {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        repo.sync_if_needed(true);
        let state = repo.read_state();
        if state
            .path_to_idx
            .get(rel)
            .is_some_and(|&index| state.files[index].text.as_deref() == Some(expected))
        {
            return;
        }
        drop(state);
        assert!(Instant::now() < deadline, "missed {rel}: {expected}");
        std::thread::yield_now();
    }
}

fn is_native(repo: &RepoHandle) -> bool {
    matches!(*repo.watcher.lock(), Some(RepoWatcher::Native { .. }))
}

#[test]
fn resident_watch_observes_writes_atomic_rename_and_idle_gap() {
    let root = Fixture::new();
    let file = root.0.join("src.rs");
    fs::write(&file, "alpha").expect("seed");
    let engine = WorkspaceEngine::with_watcher_idle_timeout(
        crate::workspace::DEFAULT_MAX_ENGINE_BYTES,
        Duration::from_millis(80),
    );
    let repo = engine.get_or_create_repo(&root.0);
    repo.sync_if_needed(true);
    let requested = crate::env_flags::env_var_is_truthy("AGYRS_NATIVE_WATCH");
    let supported = requested && register_directory_watch(&root.0, |_| {}).is_ok();
    assert!(repo.read_state().watcher_active);
    assert_eq!(is_native(&repo), supported);
    fs::write(&file, "bravo").expect("external write");
    await_text(&repo, "src.rs", "bravo");
    let tmp = root.0.join(".src.rs.agy-tmp-test");
    fs::write(&tmp, "charlie").expect("temp file");
    fs::rename(tmp, &file).expect("atomic replacement");
    await_text(&repo, "src.rs", "charlie");
    assert_eq!(repo.full_sync_count(), 1);
    assert!(repo.take_idle_watcher(Duration::from_secs(180)).is_none());
    let weak = Arc::downgrade(&repo);
    drop(repo);
    let deadline = Instant::now() + Duration::from_secs(3);
    while weak
        .upgrade()
        .expect("registry owns repo")
        .read_state()
        .watcher_active
    {
        assert!(Instant::now() < deadline, "idle watcher remained active");
        std::thread::sleep(Duration::from_millis(10));
    }
    fs::write(&file, "delta").expect("write while idle");
    let repo = engine.sync_tracked_path(&file).expect("resume after idle");
    await_text(&repo, "src.rs", "delta");
    assert_eq!(repo.full_sync_count(), 2);
    assert_eq!(is_native(&repo), supported);
    repo.stop_watcher();
}

#[test]
fn native_deletion_of_populated_root_retires_the_cached_repo() {
    let root = Fixture::new();
    if let Err(error) = register_directory_watch(&root.0, |_| {}) {
        assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
        return;
    }
    let file = root.0.join("main.rs");
    fs::write(&file, "old").expect("seed");
    let engine = WorkspaceEngine::new_default();
    let repo = engine.get_or_create_repo_at_root(root.0.clone());
    assert!(repo.start_native_watcher());
    repo.full_catalog_sync(true, true);
    fs::remove_file(file).expect("remove child");
    fs::remove_dir(root.0.join(".git")).expect("remove marker");
    fs::remove_dir(&root.0).expect("remove root");

    let deadline = Instant::now() + Duration::from_secs(3);
    while !repo.is_root_removed() {
        assert!(Instant::now() < deadline, "missing native root removal");
        std::thread::yield_now();
    }
    let next = engine.get_or_create_repo_at_root(root.0.clone());
    assert!(!Arc::ptr_eq(&repo, &next));
    assert!(!repo.read_state().watcher_active);
    assert!(repo.watcher.lock().is_none());
}

#[test]
fn notify_loss_also_requires_fresh_fingerprints() {
    let root = Path::new(r"C:project");
    for result in [
        Ok(Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan)),
        Err(notify::Error::generic("stream error")),
    ] {
        let dirty = Arc::new(Mutex::new(DirtyState::default()));
        handle_notify_event(result, root, &dirty);
        let dirty = dirty.lock();
        assert!(dirty.full_rescan && dirty.force_rehash_all);
        assert!(dirty.worktree_event_dirty && dirty.git_meta_dirty);
    }
}

#[test]
fn lost_or_cancelled_stream_rehashes_same_stamp_and_switches_to_notify() {
    for event in [DirectoryEvent::Rescan, DirectoryEvent::Interrupted] {
        let root = Fixture::new();
        let file = root.0.join("main.rs");
        fs::write(&file, "before").expect("seed");
        let stamp = file
            .metadata()
            .expect("metadata")
            .modified()
            .expect("stamp");
        let repo = root.repo();
        repo.full_catalog_sync(true, true);
        // Supply only a loss signal: no path event can identify the stale content.
        let native = Arc::new(Mutex::new(NativeBatch::default()));
        repo.dirty.lock().native = Some(Arc::clone(&native));
        fs::write(&file, "after!").expect("replace");
        fs::File::options()
            .write(true)
            .open(&file)
            .expect("open")
            .set_modified(stamp)
            .expect("same stamp");
        native.lock().push(event);
        repo.sync_if_needed(true);
        assert_eq!(repo.full_sync_count(), 2);
        assert_eq!(repo.read_state().files[0].text.as_deref(), Some("after!"));
        assert!(matches!(
            *repo.watcher.lock(),
            Some(RepoWatcher::Notify { .. })
        ));
        assert!(repo.dirty.lock().native.is_none());
        fs::write(file, "next").expect("notify write");
        await_text(&repo, "main.rs", "next");
        assert_eq!(repo.full_sync_count(), 2);
        repo.stop_watcher();
    }
}

#[test]
fn failed_notify_replacement_keeps_pending_loss_until_root_returns() {
    let root = Fixture::new();
    let repo = root.repo();
    let native = Arc::new(Mutex::new(NativeBatch::default()));
    native.lock().push(DirectoryEvent::Interrupted);
    repo.dirty.lock().native = Some(native);
    fs::remove_dir(root.0.join(".git")).expect("remove marker");
    fs::remove_dir(&root.0).expect("temporarily unavailable");
    {
        let dirty = repo.lock_dirty_for_sync();
        assert!(dirty.full_rescan && dirty.force_rehash_all && dirty.has_pending_outputs());
    }
    fs::create_dir(&root.0).expect("restore root");
    assert!(repo.lock_dirty_for_sync().native.is_none());
    assert!(matches!(
        *repo.watcher.lock(),
        Some(RepoWatcher::Notify { .. })
    ));
    repo.stop_watcher();
}

#[test]
fn native_batch_respects_rename_ignore_and_bounded_overflow() {
    let root = Path::new(r"C:\project");
    let native = Arc::new(Mutex::new(NativeBatch::default()));
    let mut dirty = DirtyState {
        native: Some(Arc::clone(&native)),
        ..Default::default()
    };
    let change = |name: &str, action| DirectoryChange {
        relative_path: name.into(),
        action,
        is_directory: false,
    };
    use DirectoryAction::*;
    dirty.tracked_outputs = Some(TrackedOutputs::Known(BTreeSet::new()));
    native.lock().push(DirectoryEvent::Changes(
        (0..300)
            .map(|n| change(&format!("vendor/node_modules/{n}.js"), Added))
            .collect(),
    ));
    assert!(!dirty.drain_native(root));
    assert!(!dirty.worktree_event_dirty && !dirty.full_rescan && dirty.dirty_paths.is_empty());
    native.lock().push(DirectoryEvent::Changes(vec![
        change(".src.rs.agy-tmp-old", RenamedFrom),
        change("src.rs", RenamedTo),
        change("old.rs", RenamedFrom),
        change(".git/index", Modified),
        change("target/output", Added),
    ]));
    assert!(!dirty.drain_native(root));
    assert!(dirty.worktree_event_dirty && dirty.git_meta_dirty && !dirty.full_rescan);
    assert_eq!(
        dirty.dirty_paths,
        HashSet::from([root.join("src.rs"), root.join("old.rs")])
    );
    assert_eq!(dirty.dirty_paths, dirty.structural_dirty_paths);
    native
        .lock()
        .push(DirectoryEvent::Changes(vec![change(".gitignore", Removed)]));
    assert!(!dirty.drain_native(root));
    assert!(dirty.full_rescan);
    native.lock().push(DirectoryEvent::Changes(
        (0..=MAX_NATIVE_PENDING_CHANGES)
            .map(|n| change(&format!("{n}.rs"), Added))
            .collect(),
    ));
    assert!(native.lock().changes.is_empty());
    assert!(dirty.drain_native(root));
    assert!(dirty.force_rehash_all && dirty.dirty_paths.is_empty());
}

#[test]
#[ignore = "manual NTFS A/B: run once per AGYRS_NATIVE_WATCH value"]
fn watch_registration_and_write_to_sync_latency() {
    const ROOTS: usize = 12;
    const FILES: usize = 10;
    let native = crate::env_flags::env_var_is_truthy("AGYRS_NATIVE_WATCH");
    let fixtures: Vec<_> = (0..ROOTS).map(|_| Fixture::new()).collect();
    let mut repos = Vec::new();
    let mut registration = Vec::new();
    for root in &fixtures {
        let repo = root.repo();
        for n in 0..FILES {
            fs::write(root.0.join(format!("{n}.rs")), "before").expect("seed");
        }
        let start = Instant::now();
        assert!(repo.start_watcher());
        registration.push(start.elapsed().as_micros());
        assert_eq!(
            is_native(&repo),
            native,
            "A/B requires the requested backend"
        );
        repo.full_catalog_sync(true, true);
        repos.push(repo);
    }
    let mut latencies = Vec::new();
    for n in 0..FILES {
        let name = format!("{n}.rs");
        for repo in &repos {
            let start = Instant::now();
            fs::write(repo.root().join(&name), "after!").expect("external write");
            await_text(repo, &name, "after!");
            latencies.push(start.elapsed().as_micros());
        }
    }
    for repo in &repos {
        assert_eq!(is_native(repo), native);
        assert_eq!(repo.full_sync_count(), 1);
        repo.stop_watcher();
    }
    registration.sort_unstable();
    latencies.sort_unstable();
    println!(
        "native={native} roots={ROOTS} registration_p50_us={} writes={} sync_p50_us={} sync_p95_us={}",
        registration[ROOTS / 2],
        latencies.len(),
        latencies[latencies.len() / 2],
        latencies[latencies.len() * 95 / 100]
    );
}
