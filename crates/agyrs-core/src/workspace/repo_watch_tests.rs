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
