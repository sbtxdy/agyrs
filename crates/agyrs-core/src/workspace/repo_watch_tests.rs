use super::*;
use crate::workspace::WorkspaceEngine;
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
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn repo_for_root_probe(root: &Path) -> RepoHandle {
    RepoHandle::new(
        root.to_path_buf(),
        8 * 1024 * 1024,
        Arc::new(crate::workspace::FileAstCache::new(1024 * 1024)),
        1,
        None,
    )
}

#[test]
fn root_probe_replacement_during_dirty_commit_walks_once() {
    let fixture = Fixture::new();
    let root = fixture.0.join("repo");
    fs::create_dir_all(root.join(".git")).expect("create repo");
    let file = root.join("old.rs");
    fs::write(&file, "old").expect("seed");
    let mut repo = repo_for_root_probe(&root);
    repo.sync_if_needed(true);
    assert!(repo.read_state().watcher_active);

    // Swap after the incremental write lock is released, before the final ID check.
    repo.on_root_probe = |repo| {
        let old = repo.root.with_file_name("old");
        if repo.incremental_sync_count() == 1 && !old.exists() {
            fs::rename(&repo.root, old).expect("move watched root");
            fs::create_dir_all(repo.root.join(".git")).expect("replace root");
            fs::write(repo.root.join("fresh.rs"), "fresh").expect("replacement file");
        }
        Ok(())
    };
    fs::write(&file, "changed").expect("dirty the old root");
    repo.apply_write_through(&[file]);
    repo.sync_if_needed(true);
    assert_eq!(repo.incremental_sync_count(), 1);
    assert_eq!(repo.full_sync_count(), 2, "initial walk plus one recovery");
    let state = repo.read_state();
    assert!(!state.watcher_active);
    assert!(!state.path_to_idx.contains_key("old.rs"));
    assert_eq!(
        state.files[state.path_to_idx["fresh.rs"]].text.as_deref(),
        Some("fresh")
    );
}

#[test]
fn root_probe_unsupported_only_allows_readable_unwatched_directories() {
    let fixture = Fixture::new();
    let mut repo = repo_for_root_probe(&fixture.0);
    let file = fixture.0.join("src.rs");
    fs::write(&file, "first").expect("seed");
    repo.on_root_probe = |_| Err(std::io::Error::from_raw_os_error(50));
    repo.sync_if_needed(true);
    assert!(repo.read_state().has_healthy_catalog());
    assert!(!repo.read_state().watcher_active);
    assert!(repo.watcher.lock().is_none());
    assert_eq!(repo.full_sync_count(), 1);

    fs::write(&file, "second").expect("edit without watcher");
    repo.sync_if_needed(true);
    assert_eq!(repo.full_sync_count(), 2);
    {
        let state = repo.read_state();
        assert_eq!(
            state.files[state.path_to_idx["src.rs"]].text.as_deref(),
            Some("second")
        );
    }
    repo.on_root_probe = |_| Err(std::io::Error::from_raw_os_error(5));
    repo.sync_if_needed(true);
    assert!(!repo.read_state().has_healthy_catalog());
    assert!(repo.read_state().files.is_empty());

    repo.on_root_probe = |_| Ok(());
    repo.sync_if_needed(true);
    assert!(repo.read_state().watcher_active);
    let registration = repo.catalog_root_identity(true);
    repo.on_root_probe = |_| Err(std::io::Error::from_raw_os_error(1));
    assert!(repo.watcher_root_changed());
    assert!(!repo.catalog_root_matches(registration, true));
    repo.stop_watcher();

    let mut missing = repo_for_root_probe(&fixture.0.join("missing"));
    missing.on_root_probe = |_| Err(std::io::Error::from_raw_os_error(120));
    missing.sync_if_needed(true);
    assert!(!missing.read_state().has_healthy_catalog());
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

#[test]
fn resident_notify_watch_observes_writes_atomic_rename_and_idle_gap() {
    let root = Fixture::new();
    let file = root.0.join("src.rs");
    fs::write(&file, "alpha").expect("seed");
    let engine = WorkspaceEngine::with_watcher_idle_timeout(
        crate::workspace::DEFAULT_MAX_ENGINE_BYTES,
        Duration::from_millis(80),
    );
    let repo = engine.get_or_create_repo(&root.0);
    repo.sync_if_needed(true);
    assert!(repo.read_state().watcher_active);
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
    repo.stop_watcher();
}

#[test]
fn notify_loss_requires_fresh_fingerprints() {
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
