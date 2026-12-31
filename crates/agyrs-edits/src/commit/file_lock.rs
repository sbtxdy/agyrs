//! Process-local commit ordering and per-user advisory locks shared by all instances.

use crate::commit::fs_ops::{
    canonicalize_target_path, normalize_path_key, resolve_windows_short_alias_path,
    retry_windows_sharing_cancellable,
};
use crate::lock_diagnostics::format_io_error;
use crate::types::{DiskSnapshot, PlanOp, PlannedWrite};
use agyrs_core::paths::is_windows_unc_path;
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};
use tokio_util::sync::CancellationToken;

#[cfg(test)]
pub(super) mod tests;

const LOCK_SLOTS: usize = 256;
pub(crate) const DEFAULT_LOCK_TIMEOUT: Duration = Duration::from_secs(10);
const INITIAL_BACKOFF: Duration = Duration::from_millis(5);
const MAX_BACKOFF: Duration = Duration::from_millis(50);
const FNV1A_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV1A_PRIME: u64 = 0x0100_0000_01b3;

// Only replacements of existing regular files may share the gate. Directory changes,
// renames, checkpoint publication and rollback need a stable view of the whole batch.
static COMMIT_GATE: RwLock<()> = RwLock::const_new(());
static COMMIT_SLOTS: [Mutex<()>; LOCK_SLOTS] = [const { Mutex::const_new(()) }; LOCK_SLOTS];

pub(crate) enum CommitReservation {
    Exclusive,
    Slots(Vec<MutexGuard<'static, ()>>),
}

pub(crate) enum CommitGuard {
    Exclusive {
        _gate: RwLockWriteGuard<'static, ()>,
    },
    Shared {
        _slots: Vec<MutexGuard<'static, ()>>,
        _gate: RwLockReadGuard<'static, ()>,
    },
}

fn shared_slot(path: &Path) -> Option<usize> {
    let spelling = path.to_str()?;
    if !path.is_absolute()
        || is_windows_unc_path(spelling)
        || spelling.contains('~')
        // Staging and recovery siblings belong to another transaction's lock set.
        || path.file_name()?.to_str()?.to_ascii_lowercase().contains(".agy-")
    {
        return None;
    }
    Some(slot_for_entry(path))
}

fn replacement_slots(plans: &[PlannedWrite], dependencies: &[PathBuf]) -> Option<Vec<usize>> {
    let mut slots = Vec::with_capacity(plans.len() + dependencies.len());
    for plan in plans.iter().filter(|plan| plan.needs_snapshot_check()) {
        // Text edits follow links to the canonical write target. Atomic replacement
        // changes the file ID, so serialize by directory entry across replacements.
        if !matches!(plan.op, PlanOp::Write { created: false })
            || !matches!(plan.source, DiskSnapshot::RegularFile { .. })
            || plan.replace_symlink_entry
            || plan.restore_link.is_some()
        {
            return None;
        }
        slots.push(shared_slot(&plan.write_target_path)?);
    }
    for path in dependencies {
        slots.push(shared_slot(path)?);
    }
    slots.sort_unstable();
    slots.dedup();
    Some(slots)
}

/// Reserve distinct slots in ascending order before dispatch. Exclusive operations
/// never wait for slots, and no queued blocking task owns the gate.
pub(crate) async fn acquire_commit(
    plans: &[PlannedWrite],
    dependencies: &[PathBuf],
    auto_mark: bool,
) -> CommitReservation {
    if !auto_mark && let Some(slots) = replacement_slots(plans, dependencies) {
        let mut held = Vec::with_capacity(slots.len());
        for slot in slots {
            held.push(COMMIT_SLOTS[slot].lock().await);
        }
        CommitReservation::Slots(held)
    } else {
        CommitReservation::Exclusive
    }
}

/// The caller owns the queued closure (including its slots) until the worker takes it.
/// Only cancellation that wins this handoff can report no effects without joining.
pub(crate) async fn dispatch_commit<T: Send + 'static>(
    cancel: Option<&CancellationToken>,
    commit: impl FnOnce(CancellationToken) -> T + Send + 'static,
) -> Option<Result<T, tokio::task::JoinError>> {
    let cancel = cancel
        .map(CancellationToken::child_token)
        .unwrap_or_default();
    let _cancel_on_drop = cancel.clone().drop_guard();
    let cancel_bg = cancel.clone();
    #[cfg(test)]
    let commit = tests::with_swap_scope(commit);
    let queued = Arc::new(parking_lot::Mutex::new(Some(commit)));
    let worker = Arc::downgrade(&queued);
    let mut task = tokio::task::spawn_blocking(move || {
        let commit = worker.upgrade()?.lock().take()?;
        Some(commit(cancel_bg))
    });
    if let Some(result) = cancel.run_until_cancelled(&mut task).await {
        return result.transpose();
    }
    if queued.lock().take().is_some() {
        task.abort();
        return None;
    }
    task.await.transpose()
}

impl CommitReservation {
    /// Only called inside the blocking worker. Drive the lock and cancellation
    /// directly on this thread, keeping our FIFO position until granted or cancelled.
    pub(crate) fn enter(self, cancel: &CancellationToken) -> Option<CommitGuard> {
        tokio::runtime::Handle::current().block_on(cancel.run_until_cancelled(async {
            match self {
                Self::Slots(slots) => CommitGuard::Shared {
                    _gate: COMMIT_GATE.read().await,
                    _slots: slots,
                },
                Self::Exclusive => CommitGuard::Exclusive {
                    _gate: COMMIT_GATE.write().await,
                },
            }
        }))
    }
}

pub(crate) fn exclusive_commit() -> RwLockWriteGuard<'static, ()> {
    COMMIT_GATE.blocking_write()
}

#[derive(Debug)]
pub(crate) struct FileLockGuard {
    _held: Vec<File>,
}

#[derive(Debug)]
pub(crate) enum LockAcquireError {
    Cancelled,
    Failed(String),
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash = FNV1A_OFFSET_BASIS;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV1A_PRIME);
    }
    hash
}

fn slot_for_path(path: &Path, parent_canon_map: &HashMap<&Path, PathBuf>) -> usize {
    let link_path = match path.parent() {
        Some(parent) if parent != path => {
            let real_parent = parent_canon_map
                .get(parent)
                .map(PathBuf::as_path)
                .unwrap_or(parent);
            match path.file_name() {
                Some(name) => real_parent.join(name),
                None => real_parent.to_path_buf(),
            }
        }
        _ => path.to_path_buf(),
    };
    // The directory entry stays stable across atomic replacements, unlike a file ID.
    if link_path
        .file_name()
        .is_some_and(|name| name.to_string_lossy().contains('~'))
        && let Some(long_path) = resolve_windows_short_alias_path(&link_path)
    {
        return slot_for_entry(&long_path);
    }
    slot_for_entry(&link_path)
}

fn slot_for_entry(path: &Path) -> usize {
    let key = normalize_path_key(path);
    (fnv1a_64(key.as_bytes()) as usize) & (LOCK_SLOTS - 1)
}

fn shared_lock_dir(local: Option<std::ffi::OsString>) -> Result<PathBuf, LockAcquireError> {
    // Host-private plugin data and sandbox-specific TEMP paths would split a lock.
    let root = local
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| {
            LockAcquireError::Failed(
                "Cross-process edit locks require an absolute LOCALAPPDATA directory".to_owned(),
            )
        })?;
    Ok(root.join("agyrs-shared").join("locks"))
}

pub(crate) fn collect_plan_lock_paths(plans: &[PlannedWrite]) -> Vec<PathBuf> {
    let mut paths = Vec::with_capacity(plans.len());
    for plan in plans.iter().filter(|plan| plan.needs_snapshot_check()) {
        paths.push(plan.write_target_path.clone());
        if let Some(ren) = plan.rename_target_path() {
            paths.push(ren.to_path_buf());
        }
    }
    paths
}

pub(crate) fn acquire_for_plans_cancellable(
    plans: &[PlannedWrite],
    dependencies: &[PathBuf],
    cancel: Option<&CancellationToken>,
) -> Result<FileLockGuard, LockAcquireError> {
    let owned = collect_plan_lock_paths(plans);
    let refs: Vec<&Path> = owned
        .iter()
        .chain(dependencies)
        .map(PathBuf::as_path)
        .collect();
    acquire_for_paths_with_timeout_cancellable(&refs, DEFAULT_LOCK_TIMEOUT, cancel)
}

pub(crate) fn acquire_for_paths_with_timeout(
    paths: &[&Path],
    timeout: Duration,
) -> Result<FileLockGuard, String> {
    acquire_for_paths_with_timeout_cancellable(paths, timeout, None).map_err(|err| match err {
        LockAcquireError::Failed(msg) => msg,
        LockAcquireError::Cancelled => {
            "Cancelled while waiting for cross-process edit lock".to_owned()
        }
    })
}

pub(crate) fn acquire_for_paths_with_timeout_cancellable(
    paths: &[&Path],
    timeout: Duration,
    cancel: Option<&CancellationToken>,
) -> Result<FileLockGuard, LockAcquireError> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(LockAcquireError::Cancelled);
    }
    if paths.is_empty() {
        return Ok(FileLockGuard { _held: Vec::new() });
    }

    let mut unique_parents: Vec<&Path> = Vec::new();
    let mut seen_parents: HashSet<&Path> = HashSet::new();
    for &path in paths {
        if let Some(parent) = path.parent()
            && parent != path
            && seen_parents.insert(parent)
        {
            unique_parents.push(parent);
        }
    }
    let parent_canon_map: HashMap<&Path, PathBuf> = if unique_parents.len() >= 4 {
        unique_parents
            .par_iter()
            .map(|&p| (p, canonicalize_target_path(p)))
            .collect()
    } else {
        unique_parents
            .iter()
            .map(|&p| (p, canonicalize_target_path(p)))
            .collect()
    };

    let mut slots: Vec<usize> = paths
        .iter()
        .copied()
        .map(|p| slot_for_path(p, &parent_canon_map))
        .collect();
    slots.sort_unstable();
    slots.dedup();

    let lock_dir = shared_lock_dir(std::env::var_os("LOCALAPPDATA"))?;
    if !lock_dir.is_dir() {
        fs::create_dir_all(&lock_dir).map_err(|err| {
            LockAcquireError::Failed(format!(
                "Failed to initialize cross-process edit lock directory {}: {}",
                lock_dir.display(),
                format_io_error(&err)
            ))
        })?;
    }

    let start = Instant::now();
    let mut held: Vec<File> = Vec::with_capacity(slots.len());
    // Allow other contenders to open the same slot, but keep its name bound to
    // the locked file until every holder and waiter has closed their handle.
    const FILE_SHARE_READ_WRITE: u32 = 1 | 2;
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(FILE_SHARE_READ_WRITE);

    for slot in slots {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(LockAcquireError::Cancelled);
        }
        let slot_path = lock_dir.join(format!("slot-{slot:02x}.lock"));
        let file = retry_windows_sharing_cancellable(cancel, || match options.open(&slot_path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir_all(&lock_dir)?;
                options.open(&slot_path)
            }
            result => result,
        })
        .map_err(|err| {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return LockAcquireError::Cancelled;
            }
            LockAcquireError::Failed(format!(
                "Failed to open cross-process edit lock {}: {}",
                slot_path.display(),
                format_io_error(&err)
            ))
        })?;

        let mut backoff = INITIAL_BACKOFF;
        loop {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(LockAcquireError::Cancelled);
            }
            match file.try_lock() {
                Ok(()) => {
                    held.push(file);
                    break;
                }
                Err(TryLockError::WouldBlock) => {
                    let remaining = timeout.saturating_sub(start.elapsed());
                    if remaining.is_zero() {
                        return Err(LockAcquireError::Failed(format!(
                            "Timed out after {}ms waiting for cross-process edit lock (slot {slot:02x}): another process is currently editing target file(s); retry after it finishes",
                            timeout.as_millis()
                        )));
                    }
                    if cancel.is_some_and(CancellationToken::is_cancelled) {
                        return Err(LockAcquireError::Cancelled);
                    }
                    std::thread::sleep(backoff.min(remaining));
                    if cancel.is_some_and(CancellationToken::is_cancelled) {
                        return Err(LockAcquireError::Cancelled);
                    }
                    backoff = backoff.saturating_mul(2).min(MAX_BACKOFF);
                }
                Err(TryLockError::Error(io_err)) => {
                    return Err(LockAcquireError::Failed(format!(
                        "Failed to acquire cross-process edit lock (slot {slot:02x}): {}",
                        format_io_error(&io_err)
                    )));
                }
            }
        }
    }

    Ok(FileLockGuard { _held: held })
}
