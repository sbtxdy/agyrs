//! Cross-process 256-slot sharded advisory write lock in OS temp directory.

use crate::commit::fs_ops::{canonicalize_target_path, normalize_path_key};
use crate::lock_diagnostics::format_io_error;
use crate::types::PlannedWrite;
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

const LOCK_SLOTS: usize = 256;
pub(crate) const DEFAULT_LOCK_TIMEOUT: Duration = Duration::from_secs(10);
const INITIAL_BACKOFF: Duration = Duration::from_millis(5);
const MAX_BACKOFF: Duration = Duration::from_millis(50);
const FNV1A_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV1A_PRIME: u64 = 0x0100_0000_01b3;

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
    let key = normalize_path_key(&link_path);
    (fnv1a_64(key.as_bytes()) as usize) & (LOCK_SLOTS - 1)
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
    cancel: Option<&CancellationToken>,
) -> Result<FileLockGuard, LockAcquireError> {
    let owned = collect_plan_lock_paths(plans);
    let refs: Vec<&Path> = owned.iter().map(PathBuf::as_path).collect();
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

    static LOCK_DIR: OnceLock<PathBuf> = OnceLock::new();
    let lock_dir = LOCK_DIR.get_or_init(|| {
        let dir = std::env::temp_dir().join("agyrs-locks");
        let _ = fs::create_dir_all(&dir);
        dir
    });
    if !lock_dir.is_dir() {
        fs::create_dir_all(lock_dir).map_err(|err| {
            LockAcquireError::Failed(format!(
                "Failed to initialize cross-process edit lock directory {}: {}",
                lock_dir.display(),
                format_io_error(&err)
            ))
        })?;
    }

    let start = Instant::now();
    let mut held: Vec<File> = Vec::with_capacity(slots.len());

    for slot in slots {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(LockAcquireError::Cancelled);
        }
        let slot_path = lock_dir.join(format!("slot-{slot:02x}.lock"));
        let file = match OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&slot_path)
        {
            Ok(f) => f,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let _ = fs::create_dir_all(lock_dir);
                OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(&slot_path)
                    .map_err(|e| {
                        LockAcquireError::Failed(format!(
                            "Failed to open cross-process edit lock {}: {}",
                            slot_path.display(),
                            format_io_error(&e)
                        ))
                    })?
            }
            Err(err) => {
                return Err(LockAcquireError::Failed(format!(
                    "Failed to open cross-process edit lock {}: {}",
                    slot_path.display(),
                    format_io_error(&err)
                )));
            }
        };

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
