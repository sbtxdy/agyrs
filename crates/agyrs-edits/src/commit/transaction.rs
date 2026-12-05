//! Phase 2 Windows-safe temp-file backup-swap commit (parallel CAS/staging/cleanup under COMMIT_MUTEX) and reverse-order disk rollback.

use super::rollback::{clean_backup_files_collect_warnings, rollback_committed_steps};
use super::{CommitWriteError, RollbackFailure};
use crate::commit::fs_ops::{
    create_file_symlink, read_file_bytes_capped, remove_file_ignore_not_found, rename_with_retry,
    resolve_actual_disk_path,
};
use crate::lock_diagnostics::{LockConflicts, format_io_error, is_lock_conflict};
use crate::types::{CasMetadata, PlanKind, PlannedWrite};
use rayon::prelude::*;
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::Mutex;

static COMMIT_MUTEX: OnceLock<Mutex<()>> = OnceLock::new();
static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

pub(crate) fn commit_mutex() -> &'static Mutex<()> {
    COMMIT_MUTEX.get_or_init(|| Mutex::new(()))
}

const MAX_BACKUP_FILENAME_BYTES: usize = 200;

/// Computes the `.{stem}.agy-bak-` filename prefix while bounding total length below
/// OS `NAME_MAX` (255 bytes) so long filenames never fail with `ENAMETOOLONG`.
pub(super) fn backup_name_prefix(target_name: &str) -> String {
    // Reserve headroom for `.` + `.agy-bak-` + PID + `-` + seq (~44 bytes).
    const MAX_STEM_BYTES: usize = MAX_BACKUP_FILENAME_BYTES - 44;
    if target_name.len() <= MAX_STEM_BYTES {
        return format!(".{target_name}.agy-bak-");
    }
    let mut end = MAX_STEM_BYTES;
    while end > 0 && !target_name.is_char_boundary(end) {
        end -= 1;
    }
    format!(".{}.agy-bak-", &target_name[..end])
}

pub(super) fn make_sibling_temp_path(target: &Path, tag: &str) -> PathBuf {
    let dir = target.parent().unwrap_or_else(|| Path::new("."));
    let pid = std::process::id();
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    if tag == "agy-bak" {
        let name = target
            .file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or(std::borrow::Cow::Borrowed("file"));
        let prefix = backup_name_prefix(&name);
        return dir.join(format!("{prefix}{pid}-{seq}"));
    }
    // Keep staging and rollback-hop filenames compact so long target filenames never hit ENAMETOOLONG.
    dir.join(format!(".{tag}-{pid}-{seq}.tmp"))
}

#[derive(Default)]
struct TxState {
    committed: Vec<CommittedStep>,
    inline_rollback_failures: Vec<RollbackFailure>,
}

fn ensure_parent_dir_tracked(dir: &Path, tx: &mut TxState) -> io::Result<()> {
    let mut missing = Vec::new();
    let mut cur = dir.to_path_buf();
    loop {
        match fs::symlink_metadata(&cur) {
            Ok(_) => break,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                missing.push(cur.clone());
                match cur.parent() {
                    Some(p) if p != cur => cur = p.to_path_buf(),
                    _ => break,
                }
            }
            Err(_) => break,
        }
    }
    for d in missing.into_iter().rev() {
        match fs::create_dir(&d) {
            Ok(()) => tx.committed.push(CommittedStep::DirCreated { path: d }),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }
    if fs::metadata(dir).is_ok_and(|m| m.is_dir()) {
        Ok(())
    } else {
        fs::create_dir_all(dir)
    }
}

fn write_exclusive_sibling_file(
    target: &Path,
    tag: &str,
    bytes: &[u8],
    meta: Option<&CasMetadata>,
) -> io::Result<PathBuf> {
    const MAX_COLLISION_RETRIES: usize = 8;
    let mut last_err = None;
    for _ in 0..MAX_COLLISION_RETRIES {
        let path = make_sibling_temp_path(target, tag);
        let mut file = match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(f) => f,
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                last_err = Some(err);
                continue;
            }
            Err(err) => return Err(err),
        };
        let write_res = (|| -> io::Result<()> {
            file.write_all(bytes)?;
            file.flush()?;
            if !cfg!(windows)
                && let Some(perms) = meta.and_then(|m| m.permissions.as_ref())
            {
                let _ = fs::set_permissions(&path, perms.clone());
            }
            Ok(())
        })();
        if let Err(err) = write_res {
            let _ = remove_file_ignore_not_found(&path);
            return Err(err);
        }
        return Ok(path);
    }
    Err(last_err.unwrap_or_else(|| {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("failed to allocate unique sibling {tag} file"),
        )
    }))
}

fn stage_temp_file(target: &Path, bytes: &[u8], meta: Option<&CasMetadata>) -> io::Result<PathBuf> {
    write_exclusive_sibling_file(target, "agy-tmp", bytes, meta)
}

pub(super) fn preserve_recovery_backup(
    target: &Path,
    bytes: &[u8],
    meta: Option<&CasMetadata>,
) -> Option<PathBuf> {
    write_exclusive_sibling_file(target, "agy-bak", bytes, meta).ok()
}

pub(crate) fn restore_regular_file_bytes(
    target: &Path,
    bytes: &[u8],
    meta: Option<&CasMetadata>,
) -> io::Result<()> {
    let (target_exists, target_is_symlink) = match fs::symlink_metadata(target) {
        Ok(disk_meta) => {
            if disk_meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::IsADirectory,
                    format!(
                        "cannot restore regular file over directory: {}",
                        target.display()
                    ),
                ));
            }
            (true, disk_meta.file_type().is_symlink())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => (false, false),
        Err(err) => return Err(err),
    };
    let already_matches = || {
        target_exists
            && !target_is_symlink
            && read_file_bytes_capped(target, bytes.len() as u64).is_ok_and(|(cur, _)| cur == bytes)
    };
    let tmp = match stage_temp_file(target, bytes, meta) {
        Ok(p) => p,
        Err(_) if already_matches() => return Ok(()),
        Err(err) => return Err(err),
    };

    // Only replacing an existing Windows symlink needs a two-step swap; regular files use
    // single-step atomic rename to avoid exposing a transient ENOENT window to concurrent readers.
    if cfg!(windows) && target_exists && target_is_symlink {
        let old_bak = make_sibling_temp_path(target, "agy-rb-old");
        if let Err(err) = rename_with_retry(target, &old_bak) {
            let _ = remove_file_ignore_not_found(&tmp);
            return if already_matches() { Ok(()) } else { Err(err) };
        }
        if let Err(err) = rename_with_retry(&tmp, target) {
            let _ = remove_file_ignore_not_found(&tmp);
            if let Err(undo_err) = rename_with_retry(&old_bak, target) {
                return Err(io::Error::new(
                    err.kind(),
                    format!(
                        "{err} (also failed to restore {} -> {}: {undo_err})",
                        old_bak.display(),
                        target.display()
                    ),
                ));
            }
            return Err(err);
        }
        let _ = remove_file_ignore_not_found(&old_bak);
        return Ok(());
    }

    if let Err(err) = rename_with_retry(&tmp, target) {
        let _ = remove_file_ignore_not_found(&tmp);
        return if already_matches() { Ok(()) } else { Err(err) };
    }
    Ok(())
}

pub(super) fn restore_casing_on_windows(original_path: &Path) -> io::Result<()> {
    if !cfg!(windows) {
        return Ok(());
    }
    let Some(actual) = resolve_actual_disk_path(original_path) else {
        return Ok(());
    };
    if actual == original_path {
        return Ok(());
    }
    let hop = make_sibling_temp_path(original_path, "agy-rb");
    rename_with_retry(&actual, &hop)?;
    if let Err(err) = rename_with_retry(&hop, original_path) {
        if let Err(undo_err) = rename_with_retry(&hop, &actual) {
            return Err(io::Error::new(
                err.kind(),
                format!(
                    "{err} (also failed to restore {} -> {}: {undo_err})",
                    hop.display(),
                    actual.display()
                ),
            ));
        }
        return Err(err);
    }
    Ok(())
}

#[derive(Debug)]
pub(super) enum CommittedStep {
    DirCreated {
        path: PathBuf,
    },
    Deleted {
        plan_idx: usize,
        backup_path: Option<PathBuf>,
    },
    CaseRenamed {
        plan_idx: usize,
        backup_path: Option<PathBuf>,
    },
    RenameVacated {
        plan_idx: usize,
        backup_path: Option<PathBuf>,
    },
    RenameWritten {
        plan_idx: usize,
        backup_path: Option<PathBuf>,
    },
    Written {
        plan_idx: usize,
        backup_path: Option<PathBuf>,
    },
}

#[derive(Debug)]
pub(crate) struct CommitReceipt {
    committed: Vec<CommittedStep>,
    pub(crate) cleanup_warnings: Vec<String>,
}

impl CommitReceipt {
    pub(crate) fn created_dirs(&self) -> Vec<PathBuf> {
        self.committed
            .iter()
            .filter_map(|step| match step {
                CommittedStep::DirCreated { path } => Some(path.clone()),
                _ => None,
            })
            .collect()
    }
}

impl CommittedStep {
    fn clear_backup_path(&mut self) {
        match self {
            Self::DirCreated { .. } => {}
            Self::Deleted { backup_path, .. }
            | Self::CaseRenamed { backup_path, .. }
            | Self::RenameVacated { backup_path, .. }
            | Self::RenameWritten { backup_path, .. }
            | Self::Written { backup_path, .. } => *backup_path = None,
        }
    }

    pub(super) fn backup_path(&self) -> Option<&Path> {
        match self {
            Self::DirCreated { .. } => None,
            Self::Deleted { backup_path, .. }
            | Self::CaseRenamed { backup_path, .. }
            | Self::RenameVacated { backup_path, .. }
            | Self::RenameWritten { backup_path, .. }
            | Self::Written { backup_path, .. } => backup_path.as_deref(),
        }
    }

    pub(super) fn label(&self, plans: &[PlannedWrite]) -> String {
        match self {
            Self::DirCreated { path } => path.display().to_string(),
            Self::Deleted { plan_idx, .. }
            | Self::RenameVacated { plan_idx, .. }
            | Self::Written { plan_idx, .. } => plans[*plan_idx].rel_path.clone(),
            Self::RenameWritten { plan_idx, .. } => plans[*plan_idx]
                .rename_rel_path
                .clone()
                .unwrap_or_else(|| plans[*plan_idx].rel_path.clone()),
            Self::CaseRenamed { plan_idx, .. } => {
                let p = &plans[*plan_idx];
                match p.rename_rel_path.as_deref() {
                    Some(ren) if ren != p.rel_path => format!("{} -> {ren}", p.rel_path),
                    _ => p.rel_path.clone(),
                }
            }
        }
    }
}

fn reject_if_readonly_file(path: &Path) -> io::Result<()> {
    // Respect OS read-only attribute: Windows MoveFileEx allows renaming a read-only
    // file into a backup path, bypassing read-only protection and leaving undeletable `.agy-bak`.
    if let Ok(disk_meta) = fs::symlink_metadata(path)
        && !disk_meta.file_type().is_symlink()
        && disk_meta.permissions().readonly()
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("Target file is read-only: {}", path.display()),
        ));
    }
    Ok(())
}

fn undo_rename_or_record(
    bak: &Path,
    restore_dest: &Path,
    label: &str,
    rollback_failures: &mut Vec<RollbackFailure>,
) {
    if let Err(restore_err) = rename_with_retry(bak, restore_dest) {
        rollback_failures.push(RollbackFailure {
            path: label.to_string(),
            reason: format!(
                "failed to restore backup {} -> {}: {}",
                bak.display(),
                restore_dest.display(),
                format_io_error(&restore_err)
            ),
        });
    }
}

struct AtomicSwapTarget<'a> {
    target: &'a Path,
    restore_target: &'a Path,
    label: &'a str,
    existed_on_disk: bool,
    is_symlink: bool,
    exclusive_create: bool,
}

/// Publishes a staged temp file exclusively at `target` without overwriting an existing entry:
/// tries atomic `hard_link(tmp, target)` + unlink `tmp`, falling back to `create_new` only when
/// the underlying filesystem does not support hard links.
///
/// Returns `Ok(Some(tmp))` if `hard_link` succeeded but immediate unlink of `tmp` failed, so
/// the caller can queue `tmp` for end-of-transaction cleanup and warning reporting.
fn publish_exclusive_new_file(
    tmp: &Path,
    target: &Path,
    bytes: &[u8],
    meta: Option<&CasMetadata>,
) -> io::Result<Option<PathBuf>> {
    match fs::hard_link(tmp, target) {
        Ok(()) => match remove_file_ignore_not_found(tmp) {
            Ok(()) => Ok(None),
            Err(_) => Ok(Some(tmp.to_path_buf())),
        },
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            let _ = remove_file_ignore_not_found(tmp);
            Err(err)
        }
        Err(_) => {
            let write_res = (|| -> io::Result<()> {
                let mut file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(target)?;
                file.write_all(bytes)?;
                file.flush()?;
                if !cfg!(windows)
                    && let Some(perms) = meta.and_then(|m| m.permissions.as_ref())
                {
                    let _ = fs::set_permissions(target, perms.clone());
                }
                Ok(())
            })();
            let _ = remove_file_ignore_not_found(tmp);
            if let Err(err) = write_res {
                let _ = remove_file_ignore_not_found(target);
                return Err(err);
            }
            Ok(None)
        }
    }
}

struct SwapOutcomePaths {
    backup_path: Option<PathBuf>,
    extra_cleanup_path: Option<PathBuf>,
}

fn swap_staged_temp_into_target(
    dst: &AtomicSwapTarget<'_>,
    tmp: &Path,
    fallback_bytes: Option<&[u8]>,
    fallback_meta: Option<&CasMetadata>,
) -> Result<SwapOutcomePaths, (io::Error, Vec<RollbackFailure>)> {
    // Use two-step `.agy-bak` swap only when replacing a symlink entry or a case-differing
    // Windows destination. Regular same-path replacements use a single atomic rename so
    // concurrent readers never observe a transient ENOENT gap.
    if dst.existed_on_disk && (dst.is_symlink || dst.target != dst.restore_target) {
        let bak = make_sibling_temp_path(dst.target, "agy-bak");
        if let Err(err) = rename_with_retry(dst.target, &bak) {
            let _ = remove_file_ignore_not_found(tmp);
            return Err((err, Vec::new()));
        }
        if let Err(err) = rename_with_retry(tmp, dst.target) {
            let _ = remove_file_ignore_not_found(tmp);
            let mut inline_failures = Vec::new();
            undo_rename_or_record(&bak, dst.restore_target, dst.label, &mut inline_failures);
            return Err((err, inline_failures));
        }
        return Ok(SwapOutcomePaths {
            backup_path: Some(bak),
            extra_cleanup_path: None,
        });
    }

    if dst.exclusive_create
        && !dst.existed_on_disk
        && let Some(bytes) = fallback_bytes
    {
        match publish_exclusive_new_file(tmp, dst.target, bytes, fallback_meta) {
            Ok(extra_cleanup_path) => {
                return Ok(SwapOutcomePaths {
                    backup_path: None,
                    extra_cleanup_path,
                });
            }
            Err(err) => {
                let _ = remove_file_ignore_not_found(tmp);
                return Err((err, Vec::new()));
            }
        }
    }

    if let Err(err) = rename_with_retry(tmp, dst.target) {
        let _ = remove_file_ignore_not_found(tmp);
        return Err((err, Vec::new()));
    }
    Ok(SwapOutcomePaths {
        backup_path: None,
        extra_cleanup_path: None,
    })
}

fn build_staged_meta(plan: &PlannedWrite) -> Option<CasMetadata> {
    let mut staged_meta = plan.original_meta.clone();
    if let Some(permissions) = &plan.restore_permissions {
        staged_meta
            .get_or_insert_with(|| CasMetadata {
                len: 0,
                modified: None,
                captured_at: std::time::SystemTime::now(),
                permissions: None,
            })
            .permissions = Some(permissions.clone());
    }
    staged_meta
}
fn write_atomic_with_backup(
    dst: &AtomicSwapTarget<'_>,
    bytes: &[u8],
    meta: Option<&CasMetadata>,
    tx: &mut TxState,
) -> io::Result<SwapOutcomePaths> {
    if dst.existed_on_disk {
        reject_if_readonly_file(dst.target)?;
    }
    if let Some(parent) = dst.target.parent() {
        ensure_parent_dir_tracked(parent, tx)?;
    }
    let tmp = stage_temp_file(dst.target, bytes, meta)?;
    swap_staged_temp_into_target(dst, &tmp, Some(bytes), meta).map_err(|(err, inline_failures)| {
        tx.inline_rollback_failures.extend(inline_failures);
        err
    })
}

fn vacate_to_backup(
    target: &Path,
    backups_to_clean: &mut Vec<PathBuf>,
) -> io::Result<Option<PathBuf>> {
    reject_if_readonly_file(target)?;
    let bak = make_sibling_temp_path(target, "agy-bak");
    match rename_with_retry(target, &bak) {
        Ok(()) => {
            backups_to_clean.push(bak.clone());
            Ok(Some(bak))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

fn commit_parallel_writes<'a>(
    plans: &'a [PlannedWrite],
    writes: &[usize],
    failed_path: &mut Option<&'a Path>,
    backups_to_clean: &mut Vec<PathBuf>,
    tx: &mut TxState,
    conflicts: &LockConflicts,
) -> io::Result<()> {
    let mut checked_parents: HashSet<&Path> = HashSet::new();
    for &idx in writes {
        *failed_path = Some(&plans[idx].write_target_path);
        if let Some(parent) = plans[idx].write_target_path.parent()
            && checked_parents.insert(parent)
        {
            ensure_parent_dir_tracked(parent, tx)?;
        }
    }

    let staged: Vec<io::Result<PathBuf>> = writes
        .par_iter()
        .map(|&idx| {
            let plan = &plans[idx];
            let target_occupied = plan.existed && !plan.dest_was_vacated_in_batch;
            if target_occupied {
                reject_if_readonly_file(&plan.write_target_path)?;
            }
            stage_temp_file(
                &plan.write_target_path,
                &plan.new_bytes,
                plan.original_meta.as_ref(),
            )
        })
        .collect();

    if staged.iter().any(Result::is_err) {
        let mut first_err: Option<io::Error> = None;
        let to_remove: Vec<PathBuf> = staged
            .into_iter()
            .zip(writes)
            .filter_map(|(res, &idx)| match res {
                Ok(tmp) => Some(tmp),
                Err(err) => {
                    if is_lock_conflict(&err) {
                        conflicts.record(&plans[idx].write_target_path);
                    }
                    if first_err.is_none() {
                        *failed_path = Some(&plans[idx].write_target_path);
                        first_err = Some(err);
                    }
                    None
                }
            })
            .collect();
        to_remove.par_iter().for_each(|tmp| {
            let _ = remove_file_ignore_not_found(tmp);
        });
        return Err(first_err.unwrap_or_else(|| io::Error::other("write staging failed")));
    }

    let staged_paths: Vec<(usize, PathBuf)> = writes
        .iter()
        .copied()
        .zip(staged.into_iter().filter_map(Result::ok))
        .collect();

    type SwapOutcome = Result<SwapOutcomePaths, (io::Error, Vec<RollbackFailure>)>;
    let swap_results: Vec<(usize, SwapOutcome)> = staged_paths
        .par_iter()
        .map(|(idx, tmp)| {
            let plan = &plans[*idx];
            let target_occupied = plan.existed && !plan.dest_was_vacated_in_batch;
            let dst = AtomicSwapTarget {
                target: &plan.write_target_path,
                restore_target: &plan.write_target_path,
                label: &plan.rel_path,
                existed_on_disk: target_occupied,
                is_symlink: plan.original_symlink_target.is_some(),
                exclusive_create: plan.created && !plan.existed && plan.restore_link.is_none(),
            };
            let res = swap_staged_temp_into_target(
                &dst,
                tmp,
                Some(&plan.new_bytes),
                plan.original_meta.as_ref(),
            );
            (*idx, res)
        })
        .collect();

    let mut first_err: Option<io::Error> = None;
    for (idx, res) in swap_results {
        match res {
            Ok(outcome) => {
                if let Some(ref b) = outcome.backup_path {
                    backups_to_clean.push(b.clone());
                }
                if let Some(extra) = outcome.extra_cleanup_path {
                    backups_to_clean.push(extra);
                }
                tx.committed.push(CommittedStep::Written {
                    plan_idx: idx,
                    backup_path: outcome.backup_path,
                });
            }
            Err((err, inline_failures)) => {
                if is_lock_conflict(&err) {
                    conflicts.record(&plans[idx].write_target_path);
                }
                tx.inline_rollback_failures.extend(inline_failures);
                if first_err.is_none() {
                    *failed_path = Some(&plans[idx].write_target_path);
                    first_err = Some(err);
                }
            }
        }
    }

    if let Some(err) = first_err {
        return Err(err);
    }
    Ok(())
}

fn commit_planned_writes_inner<F>(
    plans: &[PlannedWrite],
    mut before_step: F,
    parallel_writes: bool,
    conflicts: &LockConflicts,
) -> Result<CommitReceipt, CommitWriteError>
where
    F: FnMut(&Path) -> io::Result<()>,
{
    let mut backups_to_clean: Vec<PathBuf> = Vec::new();
    let mut tx = TxState::default();

    let (mut deletes, mut case_renames, mut move_renames, mut writes) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (i, plan) in plans.iter().enumerate() {
        if plan.is_no_op {
            continue;
        }
        match plan.kind {
            PlanKind::Delete => deletes.push(i),
            PlanKind::Rename if plan.is_case_only_rename => case_renames.push(i),
            PlanKind::Rename => move_renames.push(i),
            PlanKind::Write => writes.push(i),
        }
    }

    let mut failed_path = None;
    let exec_result: io::Result<()> = (|| {
        for &idx in &deletes {
            let plan = &plans[idx];
            failed_path = Some(plan.write_target_path.as_path());
            before_step(&plan.write_target_path)?;
            let backup_path = vacate_to_backup(&plan.write_target_path, &mut backups_to_clean)?;
            tx.committed.push(CommittedStep::Deleted {
                plan_idx: idx,
                backup_path,
            });
        }

        for &idx in &case_renames {
            let plan = &plans[idx];
            let src = &plan.write_target_path;
            let dest = plan.rename_target_path.as_deref().unwrap_or(src);
            failed_path = Some(dest);
            before_step(dest)?;
            failed_path = Some(src);
            reject_if_readonly_file(src)?;
            let hop = make_sibling_temp_path(src, "agy-bak");
            rename_with_retry(src, &hop)?;
            failed_path = Some(dest);
            if let Some(ref link) = plan.restore_link {
                if let Err(err) = create_file_symlink(link, dest) {
                    let _ = remove_file_ignore_not_found(dest);
                    undo_rename_or_record(
                        &hop,
                        src,
                        &plan.rel_path,
                        &mut tx.inline_rollback_failures,
                    );
                    return Err(err);
                }
                backups_to_clean.push(hop.clone());
                tx.committed.push(CommittedStep::CaseRenamed {
                    plan_idx: idx,
                    backup_path: Some(hop),
                });
            } else if plan.hunk_count > 0 || plan.restore_permissions.is_some() {
                let dst = AtomicSwapTarget {
                    target: dest,
                    restore_target: dest,
                    label: &plan.rel_path,
                    existed_on_disk: false,
                    is_symlink: false,
                    exclusive_create: false,
                };
                let staged_meta = build_staged_meta(plan);
                if let Err(err) =
                    write_atomic_with_backup(&dst, &plan.new_bytes, staged_meta.as_ref(), &mut tx)
                {
                    let _ = remove_file_ignore_not_found(dest);
                    undo_rename_or_record(
                        &hop,
                        src,
                        &plan.rel_path,
                        &mut tx.inline_rollback_failures,
                    );
                    return Err(err);
                }
                backups_to_clean.push(hop.clone());
                tx.committed.push(CommittedStep::CaseRenamed {
                    plan_idx: idx,
                    backup_path: Some(hop),
                });
                #[cfg(windows)]
                if let Some(ref perms) = plan.restore_permissions {
                    fs::set_permissions(dest, perms.clone())?;
                }
            } else {
                if let Err(err) = rename_with_retry(&hop, dest) {
                    undo_rename_or_record(
                        &hop,
                        src,
                        &plan.rel_path,
                        &mut tx.inline_rollback_failures,
                    );
                    return Err(err);
                }
                tx.committed.push(CommittedStep::CaseRenamed {
                    plan_idx: idx,
                    backup_path: None,
                });
            }
        }

        for &idx in &move_renames {
            let plan = &plans[idx];
            failed_path = Some(plan.write_target_path.as_path());
            before_step(&plan.write_target_path)?;
            let backup_path = vacate_to_backup(&plan.write_target_path, &mut backups_to_clean)?;
            tx.committed.push(CommittedStep::RenameVacated {
                plan_idx: idx,
                backup_path,
            });
        }

        for &idx in &move_renames {
            let plan = &plans[idx];
            let dest = plan
                .rename_target_path
                .as_deref()
                .unwrap_or(&plan.write_target_path);
            failed_path = Some(dest);
            before_step(dest)?;
            let dest_occupied = plan.dest_existed && !plan.dest_was_vacated_in_batch;
            let dest_label = plan.rename_rel_path.as_deref().unwrap_or(&plan.rel_path);
            let restore_dest = plan.dest_original_path.as_deref().unwrap_or(dest);
            let dest_bak = if let Some(ref sym) = plan.original_symlink_target {
                if let Some(parent) = dest.parent() {
                    ensure_parent_dir_tracked(parent, &mut tx)?;
                }
                let bak = if dest_occupied {
                    reject_if_readonly_file(dest)?;
                    let b = make_sibling_temp_path(dest, "agy-bak");
                    rename_with_retry(dest, &b)?;
                    Some(b)
                } else {
                    None
                };
                if let Err(err) = create_file_symlink(sym, dest) {
                    if let Some(ref b) = bak {
                        undo_rename_or_record(
                            b,
                            restore_dest,
                            dest_label,
                            &mut tx.inline_rollback_failures,
                        );
                    }
                    return Err(err);
                }
                bak
            } else {
                let dst = AtomicSwapTarget {
                    target: dest,
                    restore_target: restore_dest,
                    label: dest_label,
                    existed_on_disk: dest_occupied,
                    is_symlink: plan.dest_original_symlink_target.is_some(),
                    exclusive_create: false,
                };
                let outcome = write_atomic_with_backup(
                    &dst,
                    &plan.new_bytes,
                    plan.original_meta.as_ref(),
                    &mut tx,
                )?;
                if let Some(extra) = outcome.extra_cleanup_path {
                    backups_to_clean.push(extra);
                }
                outcome.backup_path
            };
            if let Some(ref bak) = dest_bak {
                backups_to_clean.push(bak.clone());
            }
            tx.committed.push(CommittedStep::RenameWritten {
                plan_idx: idx,
                backup_path: dest_bak,
            });
        }

        if parallel_writes
            && writes.len() >= 2
            && writes.iter().all(|i| {
                plans[*i].restore_link.is_none() && plans[*i].restore_permissions.is_none()
            })
        {
            commit_parallel_writes(
                plans,
                &writes,
                &mut failed_path,
                &mut backups_to_clean,
                &mut tx,
                conflicts,
            )?;
        } else {
            for &idx in &writes {
                let plan = &plans[idx];
                failed_path = Some(plan.write_target_path.as_path());
                before_step(&plan.write_target_path)?;
                let target_occupied = plan.existed && !plan.dest_was_vacated_in_batch;
                let dst = AtomicSwapTarget {
                    target: &plan.write_target_path,
                    restore_target: &plan.write_target_path,
                    label: &plan.rel_path,
                    existed_on_disk: target_occupied,
                    is_symlink: plan.original_symlink_target.is_some(),
                    exclusive_create: plan.created && !plan.existed && plan.restore_link.is_none(),
                };
                let outcome = if let Some(link) = &plan.restore_link {
                    if dst.existed_on_disk {
                        reject_if_readonly_file(dst.target)?;
                    }
                    if let Some(parent) = dst.target.parent() {
                        ensure_parent_dir_tracked(parent, &mut tx)?;
                    }
                    let tmp = make_sibling_temp_path(dst.target, "agy-link");
                    create_file_symlink(link, &tmp)?;
                    swap_staged_temp_into_target(&dst, &tmp, None, None).map_err(
                        |(err, fails)| {
                            tx.inline_rollback_failures.extend(fails);
                            err
                        },
                    )?
                } else {
                    let staged_meta = build_staged_meta(plan);
                    write_atomic_with_backup(&dst, &plan.new_bytes, staged_meta.as_ref(), &mut tx)?
                };
                if let Some(ref b) = outcome.backup_path {
                    backups_to_clean.push(b.clone());
                }
                if let Some(extra) = outcome.extra_cleanup_path {
                    backups_to_clean.push(extra);
                }
                tx.committed.push(CommittedStep::Written {
                    plan_idx: idx,
                    backup_path: outcome.backup_path,
                });
                #[cfg(windows)]
                if plan.restore_link.is_none()
                    && let Some(ref perms) = plan.restore_permissions
                {
                    fs::set_permissions(&plan.write_target_path, perms.clone())?;
                }
            }
        }

        Ok(())
    })();

    if let Err(err) = exec_result {
        if let Some(path) = failed_path
            && is_lock_conflict(&err)
        {
            conflicts.record(path);
        }
        let (rollback_failures, cleanup_warnings) = rollback_committed_steps(
            &tx.committed,
            plans,
            &backups_to_clean,
            tx.inline_rollback_failures,
            conflicts,
        );
        return Err(CommitWriteError {
            primary_message: format_io_error(&err),
            conflicting_path: failed_path
                .filter(|_| is_lock_conflict(&err))
                .map(Path::to_path_buf),
            rollback_failures,
            cleanup_warnings,
        });
    }

    let cleanup_warnings = clean_backup_files_collect_warnings(&backups_to_clean);
    for step in &mut tx.committed {
        step.clear_backup_path();
    }
    Ok(CommitReceipt {
        committed: tx.committed,
        cleanup_warnings,
    })
}

pub(crate) fn commit_planned_writes(
    plans: &[PlannedWrite],
    conflicts: &LockConflicts,
) -> Result<CommitReceipt, CommitWriteError> {
    commit_planned_writes_inner(plans, |_| Ok(()), true, conflicts)
}

pub(crate) fn rollback_committed_receipt(
    receipt: &CommitReceipt,
    plans: &[PlannedWrite],
    conflicts: &LockConflicts,
) -> Vec<RollbackFailure> {
    rollback_committed_steps(&receipt.committed, plans, &[], Vec::new(), conflicts).0
}

#[cfg(test)]
pub(crate) fn commit_planned_writes_with_hook<F>(
    plans: &[PlannedWrite],
    before_step: F,
) -> Result<CommitReceipt, CommitWriteError>
where
    F: FnMut(&Path) -> io::Result<()>,
{
    let conflicts = LockConflicts::default();
    commit_planned_writes_inner(plans, before_step, false, &conflicts)
}
