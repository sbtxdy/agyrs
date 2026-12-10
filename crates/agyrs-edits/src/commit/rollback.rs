//! Reverse-order disk rollback and backup cleanup for committed write transactions.

use super::RollbackFailure;
use super::transaction::{
    CommittedStep, make_sibling_temp_path, preserve_recovery_backup, restore_casing_on_windows,
    restore_regular_file_bytes,
};
use crate::commit::fs_ops::{create_file_symlink, remove_file_ignore_not_found, rename_with_retry};
use crate::lock_diagnostics::{LockConflicts, format_io_error, is_lock_conflict};
use crate::types::PlannedWrite;
use agyrs_core::paths::to_windows_io_path;
use rayon::prelude::*;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

fn try_restore_backup(backup_path: Option<&Path>, dest: &Path) -> bool {
    backup_path.is_some_and(|bak| {
        fs::symlink_metadata(to_windows_io_path(bak).as_ref()).is_ok()
            && rename_with_retry(bak, dest).is_ok()
    })
}

struct RollbackTarget<'a> {
    dest: &'a Path,
    restore_dest: &'a Path,
    backup_path: Option<&'a Path>,
    existed: bool,
    vacated_in_batch: bool,
    orig_symlink: Option<&'a Path>,
    orig_bytes: Option<&'a [u8]>,
}

fn rollback_written_target(t: RollbackTarget<'_>) -> io::Result<()> {
    let nothing_to_restore =
        t.vacated_in_batch || (t.orig_symlink.is_none() && (!t.existed || t.orig_bytes.is_none()));
    if t.backup_path.is_none() && nothing_to_restore {
        remove_file_ignore_not_found(t.dest)?;
        return Ok(());
    }
    if t.backup_path.is_some() {
        let _ = remove_file_ignore_not_found(t.dest);
        if try_restore_backup(t.backup_path, t.restore_dest) {
            return Ok(());
        }
    }
    if !t.vacated_in_batch {
        if let Some(sym) = t.orig_symlink {
            let _ = remove_file_ignore_not_found(t.dest);
            create_file_symlink(sym, t.restore_dest)?;
        } else if t.existed
            && let Some(bytes) = t.orig_bytes
        {
            // Keep existing target intact on disk until sibling temp staging and atomic swap succeed.
            restore_regular_file_bytes(t.restore_dest, bytes)?;
            restore_casing_on_windows(t.restore_dest)?;
        }
    }
    Ok(())
}

fn rollback_single_step(step: &CommittedStep, plans: &[PlannedWrite]) -> io::Result<()> {
    match step {
        CommittedStep::DirCreated { path } => {
            match fs::remove_dir(to_windows_io_path(path).as_ref()) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(err) => Err(err),
            }
        }
        CommittedStep::Deleted {
            plan_idx,
            backup_path,
        }
        | CommittedStep::RenameVacated {
            plan_idx,
            backup_path,
        } => {
            let plan = &plans[*plan_idx];
            let target = &plan.write_target_path;
            if backup_path.is_some() {
                let _ = remove_file_ignore_not_found(target);
                if try_restore_backup(backup_path.as_deref(), target) {
                    return Ok(());
                }
            }
            if let Some(ref sym) = plan.original_symlink_target {
                let _ = remove_file_ignore_not_found(target);
                create_file_symlink(sym, target)?;
            } else if let Some(ref orig_bytes) = plan.original_bytes {
                restore_regular_file_bytes(target, orig_bytes)?;
                restore_casing_on_windows(target)?;
            }
            Ok(())
        }
        CommittedStep::CaseRenamed {
            plan_idx,
            backup_path,
        } => {
            let plan = &plans[*plan_idx];
            let src = &plan.write_target_path;
            let dest = plan.rename_target_path.as_deref().unwrap_or(src);
            if let Some(bak) = backup_path.as_deref() {
                let _ = remove_file_ignore_not_found(dest);
                if try_restore_backup(Some(bak), src) {
                    return Ok(());
                }
                if fs::symlink_metadata(to_windows_io_path(bak).as_ref()).is_ok() {
                    return Err(io::Error::other(format!(
                        "failed to restore backup {} -> {} (target {} could not be cleared)",
                        bak.display(),
                        src.display(),
                        dest.display()
                    )));
                }
            }
            let hop = make_sibling_temp_path(src, "agy-rb");
            let moved_to_hop = match rename_with_retry(dest, &hop) {
                Ok(()) => true,
                Err(err) if err.kind() == io::ErrorKind::NotFound => false,
                Err(err) => return Err(err),
            };
            if moved_to_hop
                && plan.hunk_count == 0
                && plan.restore_link.is_none()
                && plan.restore_permissions.is_none()
                && rename_with_retry(&hop, src).is_ok()
            {
                return Ok(());
            }
            if let Some(ref sym) = plan.original_symlink_target {
                if moved_to_hop {
                    let _ = remove_file_ignore_not_found(&hop);
                }
                let _ = remove_file_ignore_not_found(dest);
                create_file_symlink(sym, src)?;
            } else if let Some(ref orig_bytes) = plan.original_bytes {
                if let Err(err) = restore_regular_file_bytes(src, orig_bytes) {
                    if moved_to_hop && let Err(undo_err) = rename_with_retry(&hop, dest) {
                        return Err(io::Error::new(
                            err.kind(),
                            format!(
                                "{err} (also failed to restore {} -> {}: {undo_err})",
                                hop.display(),
                                dest.display()
                            ),
                        ));
                    }
                    return Err(err);
                }
                if moved_to_hop {
                    let _ = remove_file_ignore_not_found(&hop);
                }
            } else if moved_to_hop {
                rename_with_retry(&hop, src)?;
            }
            Ok(())
        }
        CommittedStep::RenameWritten {
            plan_idx,
            backup_path,
        } => {
            let p = &plans[*plan_idx];
            let dest = p
                .rename_target_path
                .as_deref()
                .unwrap_or(&p.write_target_path);
            rollback_written_target(RollbackTarget {
                dest,
                restore_dest: p.dest_original_path.as_deref().unwrap_or(dest),
                backup_path: backup_path.as_deref(),
                existed: p.dest_existed,
                vacated_in_batch: p.dest_was_vacated_in_batch,
                orig_symlink: p.dest_original_symlink_target.as_deref(),
                orig_bytes: p.dest_original_bytes.as_deref(),
            })
        }
        CommittedStep::Written {
            plan_idx,
            backup_path,
        } => {
            let p = &plans[*plan_idx];
            rollback_written_target(RollbackTarget {
                dest: &p.write_target_path,
                restore_dest: &p.write_target_path,
                backup_path: backup_path.as_deref(),
                existed: p.existed,
                vacated_in_batch: p.dest_was_vacated_in_batch,
                orig_symlink: p.original_symlink_target.as_deref(),
                orig_bytes: p.original_bytes.as_deref(),
            })
        }
    }
}

pub(crate) fn clean_backup_files_collect_warnings(backups: &[PathBuf]) -> Vec<String> {
    let remove_or_warn = |bak: &PathBuf| {
        remove_file_ignore_not_found(bak)
            .err()
            .map(|e| format!("leftover backup {}: {}", bak.display(), format_io_error(&e)))
    };
    if backups.len() >= 2 {
        backups.par_iter().filter_map(remove_or_warn).collect()
    } else {
        backups.iter().filter_map(remove_or_warn).collect()
    }
}

fn record_step_lock_conflict(
    step: &CommittedStep,
    plans: &[PlannedWrite],
    conflicts: &LockConflicts,
) {
    match step {
        CommittedStep::DirCreated { path } => conflicts.record(path),
        CommittedStep::Deleted { plan_idx, .. }
        | CommittedStep::RenameVacated { plan_idx, .. }
        | CommittedStep::Written { plan_idx, .. } => {
            conflicts.record(&plans[*plan_idx].write_target_path);
        }
        CommittedStep::CaseRenamed { plan_idx, .. }
        | CommittedStep::RenameWritten { plan_idx, .. } => {
            let p = &plans[*plan_idx];
            conflicts.record(&p.write_target_path);
            if let Some(dest) = p.rename_target_path.as_deref() {
                conflicts.record(dest);
            }
        }
    }
}

fn maybe_preserve_step_recovery_backup(
    step: &CommittedStep,
    plans: &[PlannedWrite],
) -> Option<PathBuf> {
    if let Some(bak) = step.backup_path()
        && fs::symlink_metadata(to_windows_io_path(bak).as_ref()).is_ok()
    {
        return Some(bak.to_path_buf());
    }
    let (target, bytes) = match step {
        CommittedStep::DirCreated { .. } => return None,
        CommittedStep::Written { plan_idx, .. } => {
            let p = &plans[*plan_idx];
            if !p.existed || p.dest_was_vacated_in_batch || p.original_symlink_target.is_some() {
                return None;
            }
            (p.write_target_path.as_path(), p.original_bytes.as_deref()?)
        }
        CommittedStep::RenameWritten { plan_idx, .. } => {
            let p = &plans[*plan_idx];
            if !p.dest_existed
                || p.dest_was_vacated_in_batch
                || p.dest_original_symlink_target.is_some()
            {
                return None;
            }
            let dest = p
                .rename_target_path
                .as_deref()
                .unwrap_or(&p.write_target_path);
            let restore_dest = p.dest_original_path.as_deref().unwrap_or(dest);
            (restore_dest, p.dest_original_bytes.as_deref()?)
        }
        CommittedStep::Deleted { plan_idx, .. }
        | CommittedStep::RenameVacated { plan_idx, .. }
        | CommittedStep::CaseRenamed { plan_idx, .. } => {
            let p = &plans[*plan_idx];
            if p.original_symlink_target.is_some() {
                return None;
            }
            (p.write_target_path.as_path(), p.original_bytes.as_deref()?)
        }
    };
    preserve_recovery_backup(target, bytes)
}

pub(super) fn rollback_committed_steps(
    committed: &[CommittedStep],
    plans: &[PlannedWrite],
    backups_to_clean: &[PathBuf],
    mut failures: Vec<RollbackFailure>,
    conflicts: &LockConflicts,
) -> (Vec<RollbackFailure>, Vec<String>) {
    for step in committed.iter().rev() {
        if let Err(err) = rollback_single_step(step, plans) {
            if is_lock_conflict(&err) {
                record_step_lock_conflict(step, plans, conflicts);
            }
            let reason = match maybe_preserve_step_recovery_backup(step, plans) {
                Some(bak) => format!(
                    "{} (backup preserved at {})",
                    format_io_error(&err),
                    bak.display()
                ),
                None => format_io_error(&err),
            };
            failures.push(RollbackFailure {
                path: step.label(plans),
                reason,
            });
        }
    }
    let cleanup_warnings = if failures.is_empty() {
        clean_backup_files_collect_warnings(backups_to_clean)
    } else {
        Vec::new()
    };
    (failures, cleanup_warnings)
}
