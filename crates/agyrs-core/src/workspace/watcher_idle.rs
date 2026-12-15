//! Release inactive directory watches while the workspace stays open. Registry leases cover
//! the complete search, including the interval between synchronization and consumption.
use super::RepoRegistry;
use crate::background::PanicBackoff;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, mpsc};
use std::time::Duration;
use std::time::Instant;

pub(super) const DEFAULT_TIMEOUT: Duration = Duration::from_secs(3 * 60);

pub(super) fn configured_timeout() -> Duration {
    std::env::var("AGYRS_WATCHER_IDLE_SECS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|&secs| secs > 0)
        .map(Duration::from_secs)
        .unwrap_or(DEFAULT_TIMEOUT)
}

impl RepoRegistry {
    pub(super) fn start_watcher_reaper(self: &Arc<Self>) {
        self.watcher_reaper.get_or_init(|| {
            let (shutdown, receiver) = mpsc::channel();
            let registry = Arc::downgrade(self);
            let interval = (self.watcher_idle_timeout / 4)
                .clamp(Duration::from_millis(10), Duration::from_secs(5));
            std::thread::spawn(move || {
                let mut backoff = PanicBackoff::default();
                let mut started = Instant::now();
                let mut delay = interval;
                while let Err(mpsc::RecvTimeoutError::Timeout) = receiver.recv_timeout(delay) {
                    let Some(registry) = registry.upgrade() else {
                        break;
                    };
                    delay = if catch_unwind(AssertUnwindSafe(|| registry.release_idle_watchers()))
                        .is_err()
                    {
                        let delay = backoff.after_panic("idle watcher cleanup", started.elapsed());
                        started = Instant::now();
                        delay
                    } else {
                        interval
                    };
                }
            });
            shutdown
        });
    }

    fn release_idle_watchers(&self) {
        let (released_watchers, removed_handles) = {
            // An exclusive registry lock closes the race between the last-lease check and
            // another caller acquiring an Arc. Drop OS handles after unlocking the registry.
            let mut repos = self.repos.write();
            let mut released_watchers = Vec::new();
            let mut removed_handles = Vec::new();
            let removed_keys: Vec<_> = repos
                .iter()
                .filter(|(_, handle)| Arc::strong_count(handle) == 1 && handle.is_root_removed())
                .map(|(key, _)| key.clone())
                .collect();
            for key in removed_keys {
                if let Some(handle) = repos.remove(&key) {
                    if let Some(watcher) = handle.take_watcher() {
                        released_watchers.push(watcher);
                    }
                    removed_handles.push(handle);
                }
            }
            for handle in repos.values() {
                if Arc::strong_count(handle) == 1
                    && let Some(watcher) = handle.take_idle_watcher(self.watcher_idle_timeout)
                {
                    released_watchers.push(watcher);
                }
            }
            (released_watchers, removed_handles)
        };
        drop(released_watchers);
        drop(removed_handles);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::{
        DEFAULT_MAX_ENGINE_BYTES, FileFingerprint, TrigramQueryResult, WorkspaceEngine,
    };
    use std::fs;
    use std::path::Path;
    use std::time::Instant;

    #[test]
    fn default_watcher_idle_timeout_is_three_minutes() {
        assert_eq!(DEFAULT_TIMEOUT, Duration::from_secs(180));
    }

    #[test]
    fn idle_watcher_waits_for_leases_and_refreshes_files_with_preserved_timestamps() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!("agyrs-idle-watch-{}", std::process::id()));
        fs::create_dir_all(root.join(".git")).expect("create fixture root");
        let file = root.join("alpha.rs");
        fs::write(&file, "fn alpha() {}").expect("write");
        fs::write(root.join("stable.rs"), "fn stable() {}").expect("write stable");
        let original_time = fs::metadata(&file)
            .expect("stat")
            .modified()
            .expect("mtime");
        let idle = Duration::from_millis(80);
        let engine = WorkspaceEngine::with_watcher_idle_timeout(DEFAULT_MAX_ENGINE_BYTES, idle);
        let repo = engine.get_or_create_repo(&root);
        repo.sync_if_needed(true);
        assert!(repo.read_state().watcher_active);
        let stable = {
            let state = repo.read_state();
            state.files[state.path_to_idx["stable.rs"]]
                .text
                .clone()
                .unwrap()
        };
        let stable_path = root.join("stable.rs");
        let stable_fp = FileFingerprint::from_path(&stable_path).unwrap();
        let stable_version = repo
            .read_state()
            .files
            .iter()
            .find(|f| f.rel_posix == "stable.rs")
            .unwrap()
            .version;
        let reads_before = repo.content_read_count();
        engine
            .ast_cache()
            .put_outline(&stable_path, stable_fp, Arc::clone(&stable), Arc::from([]));
        assert!(
            engine
                .ast_cache()
                .get_outline(&stable_path, stable_fp)
                .is_some()
        );
        let fp = FileFingerprint::from_path(&file).expect("fingerprint");
        engine
            .ast_cache()
            .put_outline(&file, fp, Arc::from("fn alpha() {}"), Arc::from([]));
        std::thread::sleep(idle * 2);
        assert!(
            repo.read_state().watcher_active,
            "checkout is an active search lease"
        );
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
        {
            let suspended = weak.upgrade().expect("registry owns repo");
            let state = suspended.read_state();
            assert_eq!(
                state.files[state.path_to_idx["stable.rs"]].fingerprint,
                stable_fp
            );
            assert_eq!(state.files[state.path_to_idx["alpha.rs"]].fingerprint, fp);
            assert!(engine.ast_cache().get_outline(&file, fp).is_some());
        }
        // Identical size and mtime exercise stale-content, trigram and AST caches across the gap.
        fs::write(&file, "fn bravo() {}").expect("replace");
        fs::File::options()
            .write(true)
            .open(&file)
            .expect("open")
            .set_modified(original_time)
            .expect("restore mtime");
        let repo = engine.sync_tracked_path(&file).expect("resume watcher");
        repo.sync_if_needed(true);
        let state = repo.read_state();
        assert!(state.watcher_active);
        let changed = &state.files[state.path_to_idx["alpha.rs"]];
        let unchanged = &state.files[state.path_to_idx["stable.rs"]];
        assert_eq!(changed.text.as_deref(), Some("fn bravo() {}"));
        assert!(Arc::ptr_eq(&stable, unchanged.text.as_ref().unwrap()));
        assert_eq!(unchanged.version, stable_version);
        assert!(
            engine
                .ast_cache()
                .get_outline(&stable_path, stable_fp)
                .is_some()
        );
        if unchanged.stamp != crate::workspace::FileChangeStamp::default()
            && changed.stamp != crate::workspace::FileChangeStamp::default()
        {
            assert_eq!(
                repo.content_read_count(),
                reads_before + 1,
                "only the changed file should be reloaded"
            );
        }
        let index = state.trigrams.as_ref().unwrap();
        for (term, expected) in [
            ("alpha", vec![]),
            ("bravo", vec![changed.id]),
            ("stable", vec![unchanged.id]),
        ] {
            assert!(
                matches!(index.query_literal(term, true), TrigramQueryResult::Candidates(ids) if ids == expected)
            );
        }
        assert!(engine.ast_cache().get_outline(&file, fp).is_none());
        drop(state);
        repo.stop_watcher();
        drop(repo);
        drop(engine);
        fs::remove_dir_all(root).expect("remove fixture root");
    }

    #[test]
    fn failed_watcher_restart_preserves_restart_flag_and_recovers_on_next_sync() {
        struct CleanupGuard {
            root: std::path::PathBuf,
            moved: std::path::PathBuf,
            repo: Option<Arc<crate::workspace::RepoHandle>>,
        }
        impl Drop for CleanupGuard {
            fn drop(&mut self) {
                if let Some(ref repo) = self.repo {
                    repo.stop_watcher();
                }
                for path in [&self.root, &self.moved] {
                    for _ in 0..20 {
                        if !path.exists() || fs::remove_dir_all(path).is_ok() {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(25));
                    }
                }
            }
        }

        let target_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target");
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = target_dir.join(format!("agyrs-restart-fail-{}-{stamp}", std::process::id()));
        let moved = target_dir.join(format!(
            "agyrs-restart-moved-{}-{stamp}",
            std::process::id()
        ));
        let mut guard = CleanupGuard {
            root: root.clone(),
            moved: moved.clone(),
            repo: None,
        };

        fs::create_dir_all(root.join(".git")).expect("create fixture root");
        let file = root.join("alpha.rs");
        fs::write(&file, "pub fn alpha_restart() -> u32 { 1 }\n").expect("write alpha.rs");

        let engine = WorkspaceEngine::new_default();
        let repo = engine.get_or_create_repo(&root);
        guard.repo = Some(Arc::clone(&repo));

        repo.sync_if_needed(true);
        assert!(repo.read_state().watcher_active);

        let released = repo
            .take_idle_watcher(Duration::ZERO)
            .expect("release idle watcher");
        drop(released);
        assert!(!repo.read_state().watcher_active);
        assert!(repo.has_watcher_or_needs_restart());

        let mut renamed = false;
        for _ in 0..40 {
            if fs::rename(&root, &moved).is_ok() {
                renamed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(renamed, "failed to temporarily move root directory");

        // While root is missing, watcher restart fails, so `restart_watcher` must be preserved.
        let failed_sync = engine.sync_tracked_path(&file);
        assert!(failed_sync.is_some());
        assert!(!repo.read_state().watcher_active);
        assert!(
            repo.has_watcher_or_needs_restart(),
            "failed start_watcher must preserve restart_watcher so future syncs can recover"
        );

        fs::rename(&moved, &root).expect("restore root directory");
        let recovered = engine
            .sync_tracked_path(&file)
            .expect("repo must remain eligible for watcher restart after transient failure");
        recovered.sync_if_needed(true);
        let state = recovered.read_state();
        assert!(
            state.watcher_active,
            "watcher must become active again after root directory is restored"
        );
        assert!(state.path_to_idx.contains_key("alpha.rs"));
    }

    #[test]
    fn removed_root_watcher_is_released_without_waiting_for_idle_timeout() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!("agyrs-removed-watch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("create root");
        fs::write(root.join("a.rs"), "pub fn a() {}\n").expect("write a.rs");

        let engine = WorkspaceEngine::with_watcher_idle_timeout(
            DEFAULT_MAX_ENGINE_BYTES,
            Duration::from_secs(3600),
        );
        let repo = engine.get_or_create_repo(&root);
        repo.sync_if_needed(true);
        assert!(repo.read_state().watcher_active);
        repo.dirty.lock().root_removed = true;
        drop(repo);

        engine.registry.release_idle_watchers();
        assert!(
            engine.registry.repos.read().is_empty(),
            "removed root must be evicted immediately without waiting for idle timeout"
        );
        let _ = fs::remove_dir_all(&root);
    }
}
