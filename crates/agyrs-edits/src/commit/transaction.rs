//! Phase 2 atomic backup-swap commit under the commit guard and file locks.

use super::cas::{check_commit_snapshot, format_cas_conflict, replace_snapshot, vacate_snapshot};
use super::rollback::{clean_backup_files_collect_warnings, rollback_committed_steps};
use super::{CommitWriteError, RollbackFailure};
use crate::commit::fs_ops::{
    CreatedDirSpellings, check_cancelled, create_file_symlink, read_file_bytes_capped,
    remove_file_ignore_not_found, rename_with_retry, resolve_actual_disk_path,
    retry_windows_sharing_cancellable,
};
use crate::lock_diagnostics::{LockConflicts, format_io_error, is_lock_conflict};
use crate::types::{DiskSnapshot, PlanOp, PlannedWrite};
use agyrs_core::paths::{strip_windows_verbatim_if_short, to_windows_io_path};
use agyrs_win32::win32::{create_new_for_publish, mark_file_for_deletion};
use rayon::prelude::*;
use std::collections::HashSet;
use std::fs;
use std::io::{self, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio_util::sync::CancellationToken;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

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
    let candidate = if tag == "agy-bak" {
        let name = target
            .file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or(std::borrow::Cow::Borrowed("file"));
        let prefix = backup_name_prefix(&name);
        dir.join(format!("{prefix}{pid}-{seq}"))
    } else {
        // Keep staging and rollback-hop filenames compact so long target filenames never hit ENAMETOOLONG.
        dir.join(format!(".{tag}-{pid}-{seq}.tmp"))
    };
    strip_windows_verbatim_if_short(to_windows_io_path(&candidate).into_owned())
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
        match fs::symlink_metadata(to_windows_io_path(&cur).as_ref()) {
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
        let d_io = to_windows_io_path(&d).into_owned();
        match fs::create_dir(&d_io) {
            Ok(()) => tx.committed.push(CommittedStep::DirCreated { path: d_io }),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }
    let dir_io = to_windows_io_path(dir);
    if fs::metadata(dir_io.as_ref()).is_ok_and(|m| m.is_dir()) {
        Ok(())
    } else {
        fs::create_dir_all(dir_io.as_ref())
    }
}

fn write_exclusive_file(
    path: &Path,
    cancel: Option<&CancellationToken>,
    mut write: impl FnMut(&mut fs::File) -> io::Result<()>,
) -> io::Result<()> {
    // Reserve deletion rights on the original object until publication succeeds.
    // A failed create_new never grants ownership of the path.
    let path_io = to_windows_io_path(path);
    let mut created: Option<fs::File> = None;
    let result = retry_windows_sharing_cancellable(cancel, || {
        let file = match &mut created {
            Some(file) => {
                file.rewind()?;
                file
            }
            None => created.insert(create_new_for_publish(path_io.as_ref())?),
        };
        write(file)?;
        file.flush()?;
        check_cancelled(cancel)
    });
    if let (Err(err), Some(file)) = (&result, &created)
        && let Err(cleanup) = mark_file_for_deletion(file)
    {
        return Err(io::Error::new(
            err.kind(),
            RollbackFailure {
                path: path.display().to_string(),
                reason: format!("{err} (failed to mark partial file for deletion: {cleanup})"),
            },
        ));
    }
    result
}

fn write_exclusive_sibling_file(
    target: &Path,
    tag: &str,
    bytes: &[u8],
    cancel: Option<&CancellationToken>,
) -> io::Result<PathBuf> {
    const MAX_COLLISION_RETRIES: usize = 8;
    let mut last_err = None;
    for _ in 0..MAX_COLLISION_RETRIES {
        let path = make_sibling_temp_path(target, tag);
        match write_exclusive_file(&path, cancel, |file| file.write_all(bytes)) {
            Ok(()) => return Ok(path),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                last_err = Some(err);
            }
            Err(err) => return Err(err),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("failed to allocate unique sibling {tag} file"),
        )
    }))
}

fn stage_temp_file(
    target: &Path,
    bytes: &[u8],
    cancel: Option<&CancellationToken>,
) -> io::Result<PathBuf> {
    write_exclusive_sibling_file(target, "agy-tmp", bytes, cancel)
}

pub(super) fn preserve_recovery_backup(target: &Path, bytes: &[u8]) -> Option<PathBuf> {
    write_exclusive_sibling_file(target, "agy-bak", bytes, None).ok()
}

pub(crate) fn restore_regular_file_bytes(target: &Path, bytes: &[u8]) -> io::Result<()> {
    let target_io = to_windows_io_path(target);
    let (target_exists, target_is_symlink) = match fs::symlink_metadata(target_io.as_ref()) {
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
    let tmp = match stage_temp_file(target, bytes, None) {
        Ok(p) => p,
        Err(_) if already_matches() => return Ok(()),
        Err(err) => return Err(err),
    };

    // Only replacing an existing Windows symlink needs a two-step swap; regular files use
    // single-step atomic rename to avoid exposing a transient ENOENT window to concurrent readers.
    if target_exists && target_is_symlink {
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
    pub(crate) fn align_created_parents(&mut self, plans: &mut [PlannedWrite]) {
        let mut created = CreatedDirSpellings::default();
        for step in &mut self.committed {
            match step {
                CommittedStep::DirCreated { path } => created.record(path),
                CommittedStep::Written { plan_idx, .. } => {
                    created.align_parent(&mut plans[*plan_idx].write_target_path);
                }
                CommittedStep::RenameWritten { plan_idx, .. } => {
                    if let PlanOp::MoveRename(dest) = &mut plans[*plan_idx].op {
                        created.align_parent(&mut dest.target_path);
                    }
                }
                _ => {}
            }
        }
    }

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
            Self::RenameWritten { plan_idx, .. } => {
                plans[*plan_idx].effective_rel_path().to_string()
            }
            Self::CaseRenamed { plan_idx, .. } => {
                let p = &plans[*plan_idx];
                match p.rename_rel_path() {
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
    if let Ok(disk_meta) = fs::symlink_metadata(to_windows_io_path(path).as_ref())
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
    if let Err(restore_err) =
        replace_snapshot(bak, restore_dest, &DiskSnapshot::Absent, label, None)
    {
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
    snapshot: &'a DiskSnapshot,
    exclusive_create: bool,
}

impl<'a> AtomicSwapTarget<'a> {
    fn for_write(plan: &'a PlannedWrite) -> Self {
        Self {
            target: &plan.write_target_path,
            restore_target: &plan.write_target_path,
            label: &plan.rel_path,
            snapshot: &plan.source,
            exclusive_create: plan.is_created() && plan.restore_link.is_none(),
        }
    }
}

/// Publishes a staged temp file exclusively at `target` without overwriting an existing entry:
/// tries atomic `hard_link(tmp, target)` + unlink `tmp`, falling back to `create_new` only when
/// the underlying filesystem does not support hard links.
///
/// Returns `Ok(Some(tmp))` if `hard_link` succeeded but immediate unlink of `tmp` failed, so
/// the caller can queue `tmp` for end-of-transaction cleanup and warning reporting.
pub(crate) fn publish_exclusive_new_file_with_link<L>(
    tmp: &Path,
    target: &Path,
    bytes: &[u8],
    cancel: Option<&CancellationToken>,
    mut link_fn: L,
) -> io::Result<Option<PathBuf>>
where
    L: FnMut(&Path, &Path) -> io::Result<()>,
{
    let tmp_io = to_windows_io_path(tmp);
    let target_io = to_windows_io_path(target);
    let published =
        retry_windows_sharing_cancellable(cancel, || link_fn(tmp_io.as_ref(), target_io.as_ref()));
    match published {
        Ok(()) => match remove_file_ignore_not_found(tmp_io.as_ref()) {
            Ok(()) => Ok(None),
            Err(_) => Ok(Some(tmp_io.into_owned())),
        },
        Err(err) => {
            let _ = remove_file_ignore_not_found(tmp_io.as_ref());
            if matches!(
                err.kind(),
                io::ErrorKind::AlreadyExists | io::ErrorKind::Interrupted
            ) || is_lock_conflict(&err)
            {
                return Err(err);
            }
            // Unsupported link operations (including ERROR_INVALID_FLAGS) fall back
            // directly to exclusive creation, preserving any raced-in target.
            write_exclusive_file(target, cancel, |file| file.write_all(bytes))?;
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
    cancel: Option<&CancellationToken>,
) -> Result<SwapOutcomePaths, (io::Error, Vec<RollbackFailure>)> {
    // Use two-step `.agy-bak` swap only when replacing a symlink entry or a case-differing
    // Windows destination. Regular same-path replacements use a single atomic rename so
    // concurrent readers never observe a transient ENOENT gap.
    if dst.snapshot.existed()
        && (dst.snapshot.symlink_target().is_some() || dst.target != dst.restore_target)
    {
        let bak = make_sibling_temp_path(dst.target, "agy-bak");
        if let Err(err) = vacate_snapshot(dst.target, &bak, dst.snapshot, dst.label, cancel) {
            let _ = remove_file_ignore_not_found(tmp);
            return Err((err, Vec::new()));
        }
        if let Err(err) =
            replace_snapshot(tmp, dst.target, &DiskSnapshot::Absent, dst.label, cancel)
        {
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
        && !dst.snapshot.existed()
        && let Some(bytes) = fallback_bytes
    {
        let extra_cleanup_path =
            publish_exclusive_new_file_with_link(tmp, dst.target, bytes, cancel, |src, dest| {
                fs::hard_link(src, dest)
            })
            .map_err(|err| {
                // hard_link and create_new test absence atomically on every attempt.
                if err.kind() == io::ErrorKind::AlreadyExists {
                    return (io::Error::other(format_cas_conflict(dst.label)), Vec::new());
                }
                // A partial create_new at the final path has no committed step yet.
                let failures = err
                    .get_ref()
                    .and_then(|e| e.downcast_ref::<RollbackFailure>())
                    .cloned()
                    .into_iter()
                    .collect();
                (err, failures)
            })?;
        return Ok(SwapOutcomePaths {
            backup_path: None,
            extra_cleanup_path,
        });
    }

    if let Err(err) = replace_snapshot(tmp, dst.target, dst.snapshot, dst.label, cancel) {
        let _ = remove_file_ignore_not_found(tmp);
        return Err((err, Vec::new()));
    }
    Ok(SwapOutcomePaths {
        backup_path: None,
        extra_cleanup_path: None,
    })
}

fn write_atomic_with_backup(
    dst: &AtomicSwapTarget<'_>,
    bytes: &[u8],
    tx: &mut TxState,
    cancel: Option<&CancellationToken>,
) -> io::Result<SwapOutcomePaths> {
    if dst.snapshot.existed() {
        reject_if_readonly_file(dst.target)?;
    }
    if let Some(parent) = dst.target.parent() {
        ensure_parent_dir_tracked(parent, tx)?;
    }
    let tmp = stage_temp_file(dst.target, bytes, cancel)?;
    swap_staged_temp_into_target(dst, &tmp, Some(bytes), cancel).map_err(
        |(err, inline_failures)| {
            tx.inline_rollback_failures.extend(inline_failures);
            err
        },
    )
}

fn vacate_to_backup(
    plan: &PlannedWrite,
    backups_to_clean: &mut Vec<PathBuf>,
    cancel: Option<&CancellationToken>,
) -> io::Result<Option<PathBuf>> {
    let target = &plan.write_target_path;
    if !plan.source.existed() {
        check_commit_snapshot(target, &plan.source, &plan.rel_path, cancel)?;
        return Ok(None);
    }
    reject_if_readonly_file(target)?;
    if plan.is_delete() {
        // Successful deletes outlive their transaction backup. Checkpoint rollback
        // restores bytes from PLUGIN_DATA, so it cannot recreate the original hard link.
        super::identity::reject_if_hardlinked(target, false, &plan.rel_path, "delete")
            .map_err(|message| io::Error::new(io::ErrorKind::InvalidInput, message))?;
    }
    let bak = make_sibling_temp_path(target, "agy-bak");
    vacate_snapshot(target, &bak, &plan.source, &plan.rel_path, cancel)?;
    backups_to_clean.push(bak.clone());
    Ok(Some(bak))
}

fn publish_symlink(
    link: &Path,
    dest: &Path,
    label: &str,
    cancel: Option<&CancellationToken>,
) -> io::Result<()> {
    check_commit_snapshot(dest, &DiskSnapshot::Absent, label, cancel)?;
    create_file_symlink(link, dest)
}

fn commit_parallel_writes<'a>(
    plans: &'a [PlannedWrite],
    writes: &[usize],
    failed_path: &mut Option<&'a Path>,
    backups_to_clean: &mut Vec<PathBuf>,
    tx: &mut TxState,
    conflicts: &LockConflicts,
    cancel: Option<&CancellationToken>,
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
            if plan.source.existed() {
                reject_if_readonly_file(&plan.write_target_path)?;
            }
            stage_temp_file(&plan.write_target_path, &plan.new_bytes, cancel)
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
            let dst = AtomicSwapTarget::for_write(plan);
            let res = swap_staged_temp_into_target(&dst, tmp, Some(&plan.new_bytes), cancel);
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
    cancel: Option<&CancellationToken>,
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
        match &plan.op {
            PlanOp::Delete => deletes.push(i),
            PlanOp::CaseOnlyRename { .. } => case_renames.push(i),
            PlanOp::MoveRename(_) => move_renames.push(i),
            PlanOp::Write { .. } => writes.push(i),
        }
    }

    let mut failed_path = None;
    let exec_result: io::Result<()> = (|| {
        for &idx in &deletes {
            let plan = &plans[idx];
            failed_path = Some(plan.write_target_path.as_path());
            before_step(&plan.write_target_path)?;
            let backup_path = vacate_to_backup(plan, &mut backups_to_clean, cancel)?;
            tx.committed.push(CommittedStep::Deleted {
                plan_idx: idx,
                backup_path,
            });
        }

        for &idx in &case_renames {
            let plan = &plans[idx];
            let src = &plan.write_target_path;
            let dest = plan.effective_path();
            failed_path = Some(dest);
            before_step(dest)?;
            failed_path = Some(src);
            reject_if_readonly_file(src)?;
            let hop = make_sibling_temp_path(src, "agy-bak");
            vacate_snapshot(src, &hop, &plan.source, &plan.rel_path, cancel)?;
            failed_path = Some(dest);
            if let Some(ref link) = plan.restore_link {
                if let Err(err) = publish_symlink(link, dest, &plan.rel_path, cancel) {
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
            } else if plan.hunk_count > 0 {
                let dst = AtomicSwapTarget {
                    target: dest,
                    restore_target: dest,
                    label: &plan.rel_path,
                    snapshot: &DiskSnapshot::Absent,
                    exclusive_create: false,
                };
                if let Err(err) = write_atomic_with_backup(&dst, &plan.new_bytes, &mut tx, cancel) {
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
            } else {
                if let Err(err) =
                    replace_snapshot(&hop, dest, &DiskSnapshot::Absent, &plan.rel_path, cancel)
                {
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
            let backup_path = vacate_to_backup(plan, &mut backups_to_clean, cancel)?;
            tx.committed.push(CommittedStep::RenameVacated {
                plan_idx: idx,
                backup_path,
            });
        }

        for &idx in &move_renames {
            let plan = &plans[idx];
            let PlanOp::MoveRename(dest_info) = &plan.op else {
                unreachable!("move_renames only contains MoveRename plans");
            };
            let dest = dest_info.target_path.as_path();
            failed_path = Some(dest);
            before_step(dest)?;
            let dest_occupied = dest_info.snapshot.existed();
            let dest_label = dest_info.rel_path.as_str();
            let restore_dest = dest_info.restore_path();
            let dest_symlink = plan.restore_link.as_deref().or_else(|| {
                (!plan.replace_symlink_entry && plan.hunk_count == 0)
                    .then_some(plan.source.symlink_target())
                    .flatten()
            });
            let dest_bak = if let Some(sym) = dest_symlink {
                if let Some(parent) = dest.parent() {
                    ensure_parent_dir_tracked(parent, &mut tx)?;
                }
                let bak = if dest_occupied {
                    reject_if_readonly_file(dest)?;
                    let b = make_sibling_temp_path(dest, "agy-bak");
                    vacate_snapshot(dest, &b, &dest_info.snapshot, dest_label, cancel)?;
                    Some(b)
                } else {
                    None
                };
                if let Err(err) = publish_symlink(sym, dest, dest_label, cancel) {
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
                    snapshot: &dest_info.snapshot,
                    exclusive_create: false,
                };
                let outcome = write_atomic_with_backup(&dst, &plan.new_bytes, &mut tx, cancel)?;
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
            && writes.iter().all(|i| plans[*i].restore_link.is_none())
        {
            commit_parallel_writes(
                plans,
                &writes,
                &mut failed_path,
                &mut backups_to_clean,
                &mut tx,
                conflicts,
                cancel,
            )?;
        } else {
            for &idx in &writes {
                let plan = &plans[idx];
                failed_path = Some(plan.write_target_path.as_path());
                before_step(&plan.write_target_path)?;
                let dst = AtomicSwapTarget::for_write(plan);
                let outcome = if let Some(link) = &plan.restore_link {
                    if dst.snapshot.existed() {
                        reject_if_readonly_file(dst.target)?;
                    }
                    if let Some(parent) = dst.target.parent() {
                        ensure_parent_dir_tracked(parent, &mut tx)?;
                    }
                    let tmp = make_sibling_temp_path(dst.target, "agy-link");
                    create_file_symlink(link, &tmp)?;
                    swap_staged_temp_into_target(&dst, &tmp, None, cancel).map_err(
                        |(err, fails)| {
                            tx.inline_rollback_failures.extend(fails);
                            err
                        },
                    )?
                } else {
                    write_atomic_with_backup(&dst, &plan.new_bytes, &mut tx, cancel)?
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
    commit_planned_writes_cancellable(plans, conflicts, None)
}

pub(crate) fn commit_planned_writes_cancellable(
    plans: &[PlannedWrite],
    conflicts: &LockConflicts,
    cancel: Option<&CancellationToken>,
) -> Result<CommitReceipt, CommitWriteError> {
    commit_planned_writes_inner(plans, |_| Ok(()), true, conflicts, cancel)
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
    commit_planned_writes_inner(plans, before_step, false, &conflicts, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::TestDir;

    #[test]
    fn exclusive_publication_rejects_a_raced_in_target_as_a_cas_conflict() {
        let dir = TestDir::new("exclusive-cas");
        let target = dir.path().join("new.txt");
        let mut create = PlannedWrite::new_write(target.clone(), "new.txt".into(), true);
        create.new_bytes = b"ours".to_vec();
        let err = commit_planned_writes_with_hook(&[create], |path| fs::write(path, b"peer"))
            .expect_err("reject raced-in target");
        assert!(
            err.primary_message.contains("new.txt changed on disk"),
            "{err}"
        );
        assert!(err.rollback_failures.is_empty());
        assert_eq!(fs::read(target).expect("peer survived"), b"peer");
        assert_eq!(
            fs::read_dir(dir.path()).expect("staging cleaned").count(),
            1
        );
    }

    #[test]
    fn rollback_keeps_a_new_occupant_and_the_vacated_backup() {
        use crate::types::MoveDestination;

        let dir = TestDir::new("retry-vacated-destination");
        let src = dir.path().join("src.txt");
        let dst = dir.path().join("dst.txt");
        fs::write(&src, b"source").expect("seed source");
        fs::write(&dst, b"original").expect("seed destination");
        let mut delete = PlannedWrite::new_delete(dst.clone(), "dst.txt".into());
        delete.source = DiskSnapshot::regular(b"original".to_vec(), None);
        let mut rename = PlannedWrite::new_move_rename(
            src.clone(),
            "src.txt".into(),
            MoveDestination::new(dst.clone(), "dst.txt".into(), DiskSnapshot::VacatedInBatch),
        );
        rename.source = DiskSnapshot::regular(b"source".to_vec(), None);
        rename.new_bytes = b"source".to_vec();
        let err = commit_planned_writes_with_hook(&[delete, rename], |path| {
            if path == dst && !src.exists() {
                fs::write(path, b"peer")?;
            }
            Ok(())
        })
        .expect_err("publication must reject a reoccupied destination");
        assert!(
            err.primary_message.contains("dst.txt changed on disk"),
            "{err}"
        );
        assert_eq!(err.rollback_failures.len(), 1, "{err}");
        assert_eq!(fs::read(&src).expect("source restored"), b"source");
        assert_eq!(fs::read(&dst).expect("external write retained"), b"peer");
        let backup = fs::read_dir(dir.path())
            .expect("read directory")
            .map(|entry| entry.expect("entry").path())
            .find(|p| {
                p.file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with(".dst.txt.agy-bak-"))
            })
            .expect("preserved original");
        assert_eq!(fs::read(backup).expect("backup bytes"), b"original");
    }

    #[test]
    fn exclusive_failure_and_cancellation_delete_only_the_original_handle() {
        let dir = TestDir::new("exclusive-handle-cleanup");
        for cancel_write in [false, true] {
            let path = dir.path().join(format!("partial-{cancel_write}"));
            let peer = dir.path().join(format!("peer-{cancel_write}"));
            fs::write(&peer, b"external").expect("seed replacement");
            let cancel = CancellationToken::new();
            let mut held = None;
            let error = write_exclusive_file(&path, Some(&cancel), |file| {
                file.write_all(b"partial")?;
                held = Some(file.try_clone()?);
                let blocked = fs::rename(&peer, &path).expect_err("deny replacement while writing");
                assert!(is_lock_conflict(&blocked), "{blocked}");
                if cancel_write {
                    cancel.cancel();
                    Ok(())
                } else {
                    Err(io::Error::other("injected write failure"))
                }
            })
            .expect_err("abort exclusive publication");
            assert_eq!(
                error.kind(),
                if cancel_write {
                    io::ErrorKind::Interrupted
                } else {
                    io::ErrorKind::Other
                }
            );
            // The clone holds the same non-delete-sharing file object beyond the
            // call. Only a disposition set on the original handle can clean it up.
            drop(held.expect("cloned handle"));
            assert!(!path.try_exists().expect("check deletion"));
            fs::rename(&peer, &path).expect("publish peer after release");
            let collision = write_exclusive_file(&path, None, |_| panic!("existing target"))
                .expect_err("exclusive create collision");
            assert_eq!(collision.kind(), io::ErrorKind::AlreadyExists);
            assert_eq!(fs::read(path).expect("peer survived"), b"external");
        }
    }

    #[test]
    fn exclusive_retry_rewinds_partial_writes_and_cleans_only_its_own_file() {
        let dir = TestDir::new("exclusive-write-retry");
        let path = dir.path().join("staged.tmp");
        let mut attempts = 0;
        write_exclusive_file(&path, None, |file| {
            attempts += 1;
            if attempts == 1 {
                file.write_all(b"part")?;
                return Err(io::Error::from_raw_os_error(33));
            }
            file.write_all(b"partial write recovered")
        })
        .expect("resume transient write");
        assert_eq!(attempts, 2);
        assert_eq!(
            fs::read(&path).expect("read recovered"),
            b"partial write recovered"
        );

        let cancel = CancellationToken::new();
        let cancelled_path = dir.path().join("cancelled.tmp");
        let err = write_exclusive_file(&cancelled_path, Some(&cancel), |file| {
            file.write_all(b"part")?;
            cancel.cancel();
            Err(io::Error::from_raw_os_error(32))
        })
        .expect_err("cancel partial write");
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        assert!(!cancelled_path.exists());
        let err = stage_temp_file(&path, b"cancelled", Some(&cancel)).expect_err("skip staging");
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        assert_eq!(
            fs::read_dir(dir.path()).expect("staging residue").count(),
            1
        );
    }
}
