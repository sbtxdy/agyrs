//! Reclaim whole inactive journals. A transaction index, its shared blobs and
//! its rollback anchors must always leave the live namespace together.

use super::{
    DIRECTORY_LOCK, SESSION_LEASE, SESSION_META_VERSION, SessionMeta, now_ms, open_lock,
    parse_tx_filename,
};
use std::fs::{self, File};
use std::io;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

#[derive(Clone, Copy, Default)]
struct Counts {
    files: usize,
    sessions: usize,
}

const WORKSPACE_LIMIT: Counts = Counts {
    files: 4_096,
    sessions: 32,
};
const GLOBAL_LIMIT: Counts = Counts {
    files: 16_384,
    sessions: 2_048,
};
// A cold restart or hook handoff may temporarily leave no lease holder.
const HISTORY_GRACE: Duration = Duration::from_secs(24 * 60 * 60);
pub(super) const EMPTY_GRACE: Duration = Duration::from_secs(60 * 60);
const RETIRED_PREFIX: &str = ".retired-";
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

fn is_key(name: &str) -> bool {
    name.len() == 16 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn real_directory(path: &Path) -> Option<fs::Metadata> {
    let meta = fs::symlink_metadata(path).ok()?;
    (meta.is_dir() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0).then_some(meta)
}

fn try_lock_existing(path: &Path) -> io::Result<Option<File>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    file.try_lock()?;
    Ok(Some(file))
}

#[derive(PartialEq, Eq)]
pub(super) struct Candidate {
    dir: PathBuf,
    modified: SystemTime,
    updated_ms: u128,
    files: usize,
    empty: bool,
    needs_recovery: bool,
}

impl Candidate {
    pub(super) fn scan(dir: &Path) -> Option<Self> {
        let modified = real_directory(dir)?.modified().ok()?;
        let mut files = 0;
        let mut empty = true;
        let mut latest = 0;
        let mut auxiliary_update = 0;
        let mut meta = None;
        for entry in fs::read_dir(dir).ok()? {
            let entry = entry.ok()?;
            let info = entry.metadata().ok()?;
            // Journals are flat. Never descend through a junction or an unexpected subtree.
            if !info.is_file() || info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return None;
            }
            files += 1;
            match entry.file_name().to_str()? {
                SESSION_LEASE | "tx.lock" => {}
                "meta.json" => {
                    let bytes = fs::read(entry.path()).ok()?;
                    meta = serde_json::from_slice::<SessionMeta>(&bytes).ok();
                }
                name => {
                    empty = false;
                    if let Some(id) = parse_tx_filename(name) {
                        latest = latest.max(id);
                    } else if name.ends_with(".json") {
                        // Verification runs and hook completions can advance independently of meta.json.
                        let updated = info
                            .modified()
                            .ok()?
                            .duration_since(SystemTime::UNIX_EPOCH)
                            .ok()?;
                        auxiliary_update = auxiliary_update.max(updated.as_millis());
                    }
                }
            }
        }
        // An index can commit just before metadata replacement fails. Until reload
        // repairs it, only TTL (measured from the directory change) can retire it.
        let mut needs_recovery = true;
        let mut updated_ms = modified
            .duration_since(SystemTime::UNIX_EPOCH)
            .ok()?
            .as_millis();
        if let Some(meta) = meta {
            if meta.version != SESSION_META_VERSION {
                return None;
            }
            empty &= meta.latest == 0 && meta.labels.is_empty() && meta.proofs.is_empty();
            let missing_tail = latest < meta.latest
                && meta.latest > meta.floor
                && !meta.discarded.contains(&meta.latest);
            needs_recovery = latest > meta.latest || meta.floor > meta.latest || missing_tail;
            updated_ms = if latest > meta.latest {
                updated_ms.max(meta.updated_at_ms)
            } else {
                meta.updated_at_ms
            };
        }
        Some(Self {
            dir: dir.to_owned(),
            modified,
            updated_ms: updated_ms.max(auxiliary_update),
            files,
            empty,
            needs_recovery,
        })
    }

    // Revalidate after acquiring the same directory gate used by session open.
    // Windows needs the two inner handles closed before renaming the directory.
    pub(super) fn claim(&self, lock_path: &Path) -> io::Result<Option<File>> {
        let directories = open_lock(lock_path)?;
        directories.try_lock()?;
        if self.dir.parent().and_then(real_directory).is_none()
            || real_directory(&self.dir).is_none()
        {
            return Ok(None);
        }
        let _lease = try_lock_existing(&self.dir.join(SESSION_LEASE))?;
        let _tx = try_lock_existing(&self.dir.join("tx.lock"))?;
        Ok((Self::scan(&self.dir).as_ref() == Some(self)).then_some(directories))
    }

    fn retire(&self, lock_path: &Path) -> bool {
        let Ok(Some(guard)) = self.claim(lock_path) else {
            return false;
        };
        let Some(key) = self.dir.file_name().and_then(|name| name.to_str()) else {
            return false;
        };
        let retired = self.dir.with_file_name(format!("{RETIRED_PREFIX}{key}"));
        if !matches!(retired.try_exists(), Ok(false)) || fs::rename(&self.dir, &retired).is_err() {
            return false;
        }
        drop(guard);
        // Failed unlinks are retried on the next sweep, never via the original path.
        let _ = fs::remove_dir_all(&retired);
        true
    }
}

fn trim(
    candidates: &mut Vec<Candidate>,
    usage: &mut Counts,
    limit: Counts,
    lock_path: &Path,
    empty_dirs: &mut Vec<PathBuf>,
) {
    let over = |count: &Counts| count.sessions > limit.sessions || count.files > limit.files;
    if !over(usage) {
        return;
    }
    candidates.sort_unstable_by(|a, b| {
        (!a.empty, a.updated_ms, &a.dir).cmp(&(!b.empty, b.updated_ms, &b.dir))
    });
    candidates.retain(|candidate| {
        if !over(usage) {
            return true;
        }
        if candidate.retire(lock_path) {
            usage.sessions -= 1;
            usage.files -= candidate.files;
            if let Some(workspace) = candidate.dir.parent() {
                empty_dirs.push(workspace.to_owned());
            }
        }
        // A busy or changed session still counts, but do not retry it globally.
        false
    });
}

fn sweep(
    root: &Path,
    ttl: Duration,
    skip_dir: Option<&Path>,
    workspace_limit: Counts,
    global_limit: Counts,
    now: u128,
) {
    if real_directory(root).is_none() {
        return;
    }
    let Ok(workspaces) = fs::read_dir(root) else {
        return;
    };
    let lock_path = root.join(DIRECTORY_LOCK);
    let mut total = Counts::default();
    let mut global = Vec::new();
    let mut empty_dirs = Vec::new();
    for workspace in workspaces.flatten() {
        if !workspace.file_name().to_str().is_some_and(is_key)
            || real_directory(&workspace.path()).is_none()
        {
            continue;
        }
        let Ok(sessions) = fs::read_dir(workspace.path()) else {
            continue;
        };
        let mut local = Vec::new();
        let mut usage = Counts::default();
        for session in sessions.flatten() {
            let name = session.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.strip_prefix(RETIRED_PREFIX).is_some_and(is_key)
                && Candidate::scan(&session.path()).is_some()
            {
                let _ = fs::remove_dir_all(session.path());
                continue;
            }
            if !is_key(name) {
                continue;
            }
            let Some(candidate) = Candidate::scan(&session.path()) else {
                continue;
            };
            let age = now.saturating_sub(candidate.updated_ms);
            let skipped = Some(candidate.dir.as_path()) == skip_dir;
            let expired = age > ttl.as_millis();
            if !skipped && expired && candidate.retire(&lock_path) {
                continue;
            }
            usage.sessions += 1;
            usage.files += candidate.files;
            let grace = if candidate.empty {
                EMPTY_GRACE
            } else {
                HISTORY_GRACE
            };
            if !skipped && !expired && !candidate.needs_recovery && age > grace.as_millis() {
                local.push(candidate);
            }
        }
        // Resolve local pressure before choosing victims from unrelated workspaces.
        if usage.sessions == 0 {
            empty_dirs.push(workspace.path());
        }
        trim(
            &mut local,
            &mut usage,
            workspace_limit,
            &lock_path,
            &mut empty_dirs,
        );
        total.sessions += usage.sessions;
        total.files += usage.files;
        global.extend(local);
    }
    trim(
        &mut global,
        &mut total,
        global_limit,
        &lock_path,
        &mut empty_dirs,
    );
    empty_dirs.sort_unstable();
    empty_dirs.dedup();
    for dir in empty_dirs {
        if let Ok(directories) = open_lock(&lock_path)
            && directories.try_lock().is_ok()
            && real_directory(&dir).is_some()
        {
            let _ = fs::remove_dir(dir);
        }
    }
}

pub(crate) fn sweep_expired_checkpoints_with_ttl(
    root: &Path,
    ttl: Duration,
    skip_dir: Option<&Path>,
) {
    sweep(root, ttl, skip_dir, WORKSPACE_LIMIT, GLOBAL_LIMIT, now_ms());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::Session;
    use crate::journal::storage::PERSISTENT_CHECKPOINT_TTL;
    use crate::tests::{TestDir, isolated_plugin_data};
    use crate::types::PlannedWrite;

    const HOUR: u128 = 3_600_000;
    const NOW: u128 = 1_700_000_000_000;

    fn seed(root: &Path, workspace: u64, session: u64, hours: u128, empty: bool) -> PathBuf {
        let dir = root
            .join(format!("{workspace:016x}"))
            .join(format!("{session:016x}"));
        let ws = root.with_file_name(format!("workspace-{workspace}"));
        fs::create_dir_all(&ws).unwrap();
        let mut scope = Session::open_persistent_in(&dir, &ws, 64 * 1024).unwrap();
        if !empty {
            let mut plan = PlannedWrite::new_write(ws.join("file"), "file".into(), false);
            plan.new_bytes = b"after".to_vec();
            scope.record(&ws, &[plan], &[], &[]).unwrap();
        }
        let mut meta: SessionMeta = serde_json::from_slice(&scope.last_meta_bytes).unwrap();
        meta.updated_at_ms = NOW - hours * HOUR;
        fs::write(dir.join("meta.json"), serde_json::to_vec(&meta).unwrap()).unwrap();
        dir
    }

    #[test]
    fn workspace_session_pressure_is_resolved_before_global_pressure() {
        if !isolated_plugin_data::in_child() {
            return;
        }
        let dir = TestDir::new("session-counts");
        let root = dir.path().join("checkpoints");
        let oldest_elsewhere = seed(&root, 2, 1, 72, false);
        let oldest_local = seed(&root, 1, 1, 48, false);
        let newer = seed(&root, 1, 2, 36, false);
        let limit = |sessions| Counts {
            sessions,
            ..WORKSPACE_LIMIT
        };
        sweep(
            &root,
            PERSISTENT_CHECKPOINT_TTL,
            None,
            limit(1),
            limit(2),
            NOW,
        );
        assert!(!oldest_local.exists());
        assert!(newer.exists() && oldest_elsewhere.exists());
        sweep(
            &root,
            PERSISTENT_CHECKPOINT_TTL,
            None,
            limit(1),
            limit(1),
            NOW,
        );
        assert!(!oldest_elsewhere.parent().unwrap().exists());
        let reopened =
            Session::open_persistent_in(&newer, &dir.path().join("workspace-1"), 64 * 1024)
                .unwrap();
        assert_eq!(reopened.records.len(), 1);
        assert_eq!(reopened.floor, 0);
        assert_eq!(reopened.blobs.len(), 1);
    }

    #[test]
    fn workspace_and_global_file_limits_prefer_empty_sessions_and_spare_recent_history() {
        if !isolated_plugin_data::in_child() {
            return;
        }
        let dir = TestDir::new("file-counts");
        let root = dir.path().join("checkpoints");
        let older = seed(&root, 1, 1, 48, false);
        let recent = seed(&root, 1, 2, 24, false);
        let empty = seed(&root, 1, 3, 2, true);
        let oldest_elsewhere = seed(&root, 2, 1, 72, false);
        // One transaction, one blob, metadata, lease and transaction lock.
        assert_eq!(Candidate::scan(&older).unwrap().files, 5);
        let limit = |files| Counts {
            files,
            ..WORKSPACE_LIMIT
        };
        sweep(
            &root,
            PERSISTENT_CHECKPOINT_TTL,
            None,
            limit(10),
            limit(10),
            NOW,
        );
        assert!(!empty.exists() && !oldest_elsewhere.exists());
        assert!(older.exists() && recent.exists());
        sweep(
            &root,
            PERSISTENT_CHECKPOINT_TTL,
            None,
            limit(4),
            limit(4),
            NOW,
        );
        assert!(!older.exists());
        assert!(recent.join("t001.json").is_file());
    }

    #[test]
    fn pressure_counts_but_never_splits_live_busy_or_recoverable_journals() {
        if !isolated_plugin_data::in_child() {
            return;
        }
        let dir = TestDir::new("retention-locks");
        let root = dir.path().join("checkpoints");
        let ws = dir.path().join("workspace-1");
        let [active, reading, writing, skipped, lagging, unlocked] =
            [1, 2, 3, 4, 5, 6].map(|key| seed(&root, 1, key, 72 - u128::from(key), false));
        let live = Session::open_persistent_in(&active, &ws, 64 * 1024).unwrap();
        let reader = File::open(reading.join("tx.lock")).unwrap();
        reader.lock_shared().unwrap();
        let writer = open_lock(&writing.join("tx.lock")).unwrap();
        writer.lock().unwrap();
        let meta = lagging.join("meta.json");
        let mut stale: SessionMeta = serde_json::from_slice(&fs::read(&meta).unwrap()).unwrap();
        stale.latest = 0;
        fs::write(&meta, serde_json::to_vec(&stale).unwrap()).unwrap();
        let limit = Counts {
            sessions: 5,
            files: usize::MAX,
        };
        sweep(
            &root,
            PERSISTENT_CHECKPOINT_TTL,
            Some(&skipped),
            limit,
            limit,
            NOW,
        );
        assert!(
            !unlocked.exists(),
            "protected sessions count toward the cap"
        );
        for path in [&active, &reading, &writing, &skipped, &lagging] {
            assert!(path.join("t001.json").exists());
        }
        drop((live, reader, writer));
        let repaired = Session::open_persistent_in(&lagging, &ws, 64 * 1024).unwrap();
        assert_eq!(repaired.latest, 1);
        assert_eq!(repaired.floor, 0);
        assert_eq!(repaired.records.len(), 1);
        let changed = Candidate::scan(&active).unwrap();
        Session::open_persistent_in(&active, &ws, 64 * 1024)
            .unwrap()
            .write_meta_locked()
            .unwrap();
        assert!(!changed.retire(&root.join(DIRECTORY_LOCK)));
        assert!(active.join("t001.json").exists());
    }

    #[test]
    fn failed_detach_keeps_every_file_and_retry_only_removes_retired_name() {
        use std::os::windows::fs::OpenOptionsExt;

        if !isolated_plugin_data::in_child() {
            return;
        }
        let dir = TestDir::new("retention-detach");
        let root = dir.path().join("checkpoints");
        let path = seed(&root, 1, 1, 48, false);
        let journal = Candidate::scan(&path).unwrap();
        let handle = File::options()
            .read(true)
            .share_mode(1)
            .open(path.join("t001.json"))
            .unwrap();
        assert!(!journal.retire(&root.join(DIRECTORY_LOCK)));
        assert!(Candidate::scan(&path).as_ref() == Some(&journal));
        drop(handle);
        let retired = path.with_file_name(".retired-0000000000000001");
        fs::rename(&path, &retired).unwrap();
        seed(&root, 1, 1, 1, false);
        let unrelated = path.with_file_name(".retired-unrelated");
        fs::create_dir(&unrelated).unwrap();
        sweep(
            &root,
            PERSISTENT_CHECKPOINT_TTL,
            None,
            WORKSPACE_LIMIT,
            GLOBAL_LIMIT,
            NOW,
        );
        assert!(!retired.exists());
        assert!(unrelated.exists() && path.join("t001.json").exists());
    }

    #[tokio::test]
    async fn cold_evidence_and_hook_handoff_keep_shared_blobs_rollbackable() {
        use crate::journal::{
            capture_external_before_blob, commit_external_after_snapshot,
            evict_scope_from_registry, read_checkpoint_evidence, resolve_scope, run_checkpoint,
        };

        if !isolated_plugin_data::in_child() {
            return;
        }
        let workspace = TestDir::new("retention-handoff");
        let (_, ws) = crate::commit::fs_ops::anchor_workspace_boundary(workspace.path());
        let file = ws.join("note.txt");
        let sid = Some("handoff");
        let scope = resolve_scope(&ws, sid);
        let root = agyrs_core::paths::resolve_plugin_data_dir()
            .unwrap()
            .join("checkpoints");
        let dir = root.join(scope.workspace_key).join(scope.session_key);
        let pressure = || {
            sweep(
                &root,
                PERSISTENT_CHECKPOINT_TTL,
                None,
                Counts::default(),
                Counts::default(),
                now_ms(),
            )
        };
        fs::write(&file, b"original").unwrap();
        let first = capture_external_before_blob(&ws, sid, &file).unwrap();
        fs::write(&file, b"intermediate").unwrap();
        commit_external_after_snapshot(&ws, sid, &file, first).unwrap();
        evict_scope_from_registry(&ws, sid);
        let path = dir.join("meta.json");
        let mut meta: SessionMeta = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        meta.updated_at_ms = now_ms() - 48 * HOUR;
        fs::write(&path, serde_json::to_vec(&meta).unwrap()).unwrap();
        let (evidence, ()) =
            read_checkpoint_evidence(&ws, sid, "t000", false, |_| pressure()).unwrap();
        assert!(!evidence.partial);
        assert_eq!(evidence.events.len(), 1);
        assert!(dir.join("t001.json").exists());
        fs::remove_file(dir.join(SESSION_LEASE)).unwrap();
        let (legacy, ()) =
            read_checkpoint_evidence(&ws, sid, "t000", false, |_| pressure()).unwrap();
        assert!(!legacy.partial);
        assert!(!dir.join(SESSION_LEASE).exists());

        let second = capture_external_before_blob(&ws, sid, &file).unwrap();
        evict_scope_from_registry(&ws, sid);
        pressure();
        fs::write(&file, b"final").unwrap();
        assert_eq!(
            commit_external_after_snapshot(&ws, sid, &file, second).unwrap(),
            2
        );
        evict_scope_from_registry(&ws, sid);
        let mut meta: SessionMeta = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        meta.updated_at_ms = now_ms() - 48 * HOUR;
        fs::write(&path, serde_json::to_vec(&meta).unwrap()).unwrap();
        let created = ws.join("new.txt");
        let absent = capture_external_before_blob(&ws, sid, &created).unwrap();
        evict_scope_from_registry(&ws, sid);
        pressure();
        fs::write(&created, b"new").unwrap();
        assert_eq!(
            commit_external_after_snapshot(&ws, sid, &created, absent).unwrap(),
            3
        );
        evict_scope_from_registry(&ws, sid);
        let output = run_checkpoint(
            serde_json::json!({"action":"rollback", "target":"t000", "session_id":"handoff"}),
            &ws,
            agyrs_core::ToolRuntimeConfig {
                workspace_engine: Some(agyrs_core::workspace::WorkspaceEngine::global()),
                ..Default::default()
            },
        )
        .await;
        assert!(!output.is_error, "{}", output.text);
        assert_eq!(fs::read(&file).unwrap(), b"original");
        assert!(!created.exists());
    }
}
