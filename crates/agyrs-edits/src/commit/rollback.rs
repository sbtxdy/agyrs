//! Reverse-order disk rollback and backup cleanup for committed write transactions.

use super::RollbackFailure;
use super::cas::{check_commit_snapshot, check_published, replace_snapshot};
use super::transaction::{
    CommittedStep, make_sibling_temp_path, preserve_recovery_backup, restore_regular_file_bytes,
};
use crate::commit::fs_ops::{
    create_file_symlink, remove_file_ignore_not_found, rename_with_retry_checked,
};
use crate::lock_diagnostics::{LockConflicts, format_io_error, is_lock_conflict};
use crate::types::{DiskSnapshot, PlanOp, PlannedWrite};
use agyrs_core::paths::to_windows_io_path;
use rayon::prelude::*;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Later writes have already been unwound. Never remove a new occupant of an empty slot.
fn restore_vacated(
    target: &Path,
    snapshot: &DiskSnapshot,
    backup: Option<&Path>,
    label: &str,
) -> io::Result<()> {
    if let Some(bak) = backup {
        match replace_snapshot(bak, target, &DiskSnapshot::Absent, label, None) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {} // Fall back to the snapshot.
            result => return result,
        }
    }
    match snapshot {
        DiskSnapshot::Symlink { target: link } => create_file_symlink(link, target),
        DiskSnapshot::RegularFile { bytes, .. } => restore_regular_file_bytes(target, bytes, None),
        DiskSnapshot::Absent | DiskSnapshot::VacatedInBatch => Ok(()),
    }
}

fn rollback_written_target(
    plan: &PlannedWrite,
    restore_dest: &Path,
    original: &DiskSnapshot,
    backup: Option<&Path>,
) -> io::Result<()> {
    let dest = plan.effective_path();
    let label = plan.effective_rel_path();
    let link = plan.published_link();
    if dest == restore_dest
        && backup.is_none()
        && link.is_none()
        && let Some(bytes) = original.bytes()
    {
        // Ordinary overwrites must stay visible to readers throughout rollback.
        return restore_regular_file_bytes(dest, bytes, Some(&plan.new_bytes));
    }

    // Move the published entry aside before unlinking it or restoring a different
    // spelling/type. A new save at dest after this point belongs to another writer.
    let hop = make_sibling_temp_path(dest, "agy-rb");
    let check = |path| check_published(path, &plan.new_bytes, link);
    rename_with_retry_checked(dest, &hop, false, None, |_| {
        check_commit_snapshot(&hop, &DiskSnapshot::Absent, label, None)?;
        check(dest)
    })?;

    let pure_case = matches!(plan.op, PlanOp::CaseOnlyRename { .. })
        && plan.hunk_count == 0
        && plan.restore_link.is_none();
    // Recheck the moved entry too, in case a save raced the first check.
    let restored = check(&hop).and_then(|()| {
        if pure_case {
            replace_snapshot(&hop, restore_dest, &DiskSnapshot::Absent, label, None)
        } else {
            restore_vacated(restore_dest, original, backup, label)
        }
    });
    if let Err(err) = restored {
        if let Err(undo) = replace_snapshot(&hop, dest, &DiskSnapshot::Absent, label, None) {
            return Err(io::Error::new(
                err.kind(),
                format!(
                    "{err} (could not return {} to {}: {undo})",
                    hop.display(),
                    dest.display()
                ),
            ));
        }
        return Err(err);
    }
    if !pure_case {
        remove_file_ignore_not_found(&hop)?;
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
            restore_vacated(
                &plan.write_target_path,
                &plan.source,
                backup_path.as_deref(),
                &plan.rel_path,
            )
        }
        CommittedStep::RenameWritten {
            plan_idx,
            backup_path,
        } => {
            let plan = &plans[*plan_idx];
            let PlanOp::MoveRename(dest) = &plan.op else {
                unreachable!("RenameWritten must reference a MoveRename plan");
            };
            rollback_written_target(
                plan,
                dest.restore_path(),
                &dest.snapshot,
                backup_path.as_deref(),
            )
        }
        CommittedStep::CaseRenamed {
            plan_idx,
            backup_path,
        }
        | CommittedStep::Written {
            plan_idx,
            backup_path,
        } => {
            let plan = &plans[*plan_idx];
            rollback_written_target(
                plan,
                &plan.write_target_path,
                &plan.source,
                backup_path.as_deref(),
            )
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
            if let Some(dest) = p.rename_target_path() {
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
            (p.write_target_path.as_path(), p.source.bytes()?)
        }
        CommittedStep::RenameWritten { plan_idx, .. } => {
            let p = &plans[*plan_idx];
            let PlanOp::MoveRename(dest) = &p.op else {
                return None;
            };
            (dest.restore_path(), dest.snapshot.bytes()?)
        }
        CommittedStep::Deleted { plan_idx, .. }
        | CommittedStep::RenameVacated { plan_idx, .. }
        | CommittedStep::CaseRenamed { plan_idx, .. } => {
            let p = &plans[*plan_idx];
            (p.write_target_path.as_path(), p.source.bytes()?)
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

#[cfg(test)]
mod tests {
    use crate::commit::transaction::commit_planned_writes_with_hook;
    use crate::parse::validation::prepare_batch_entries;
    use crate::plan::planner::plan_batch_entries;
    use crate::tests::{TestDir, default_cfg};
    use serde_json::json;
    use std::{fs, io};

    #[test]
    fn rollback_preserves_external_case_changes_to_created_and_updated_files() {
        let dir = TestDir::new("rollback-peer-case");
        let root = dir.path();
        fs::write(root.join("existing"), b"seed").unwrap();
        let args = json!({"edits": [
            {"path": "created", "create": "ours"},
            {"path": "existing", "target": "seed", "replacement": "ours"},
            {"path": "zzz", "create": "never"}
        ]});
        let batch = prepare_batch_entries(&args, root, default_cfg()).unwrap();
        let (plans, errors) =
            plan_batch_entries(&batch.all_entries, Default::default(), &Default::default());
        assert!(errors.is_empty(), "{errors:?}");
        let err = commit_planned_writes_with_hook(&plans, |path| {
            if path.ends_with("zzz") {
                for name in ["created", "existing"] {
                    fs::rename(root.join(name), root.join(name.to_uppercase()))?;
                }
                return Err(io::Error::other("failure after peer rename"));
            }
            Ok(())
        })
        .unwrap_err();
        assert!(
            err.primary_message.contains("failure after peer rename"),
            "{err}"
        );
        assert_eq!(err.rollback_failures.len(), 2, "{err}");
        for name in ["CREATED", "EXISTING"] {
            let path = root.join(name);
            assert_eq!(fs::read(&path).unwrap(), b"ours");
            assert_eq!(
                crate::commit::fs_ops::resolve_actual_disk_path(&path),
                Some(path)
            );
        }
    }

    #[test]
    fn rollback_preserves_external_saves_after_publication() {
        let dir = TestDir::new("rollback-external-save");
        let root = dir.path();
        for name in ["source", "existing", "lower", "unchanged"] {
            fs::write(root.join(name), b"seed").unwrap();
        }
        let args = json!({"edits": [
            {"path": "source", "rename_to": "moved"},
            {"path": "lower", "rename_to": "Lower", "target": "seed", "replacement": "ours"},
            {"path": "existing", "target": "seed", "replacement": "ours"},
            {"path": "created", "create": "ours"},
            {"path": "unchanged", "target": "seed", "replacement": "ours"},
            {"path": "zzz", "create": "never"}
        ]});
        let batch = prepare_batch_entries(&args, root, default_cfg()).unwrap();
        let (plans, errors) =
            plan_batch_entries(&batch.all_entries, Default::default(), &Default::default());
        assert!(errors.is_empty(), "{errors:?}");
        let saved = ["moved", "Lower", "existing", "created"];
        let err = commit_planned_writes_with_hook(&plans, |path| {
            if path.ends_with("zzz") {
                assert_eq!(fs::read(root.join("unchanged"))?, b"ours");
                for name in saved {
                    let file = root.join(name);
                    let expected = if name == "moved" { b"seed" } else { b"ours" };
                    assert_eq!(fs::read(&file)?, expected);
                    fs::write(file, b"peer")?;
                }
                return Err(io::Error::other("injected failure after external saves"));
            }
            Ok(())
        })
        .unwrap_err();
        assert!(err.primary_message.contains("injected failure"), "{err}");
        for name in saved {
            assert_eq!(
                fs::read(root.join(name)).ok().as_deref(),
                Some(&b"peer"[..]),
                "{name}"
            );
        }
        assert_eq!(fs::read(root.join("source")).unwrap(), b"seed");
        assert_eq!(fs::read(root.join("unchanged")).unwrap(), b"seed");
        assert_eq!(err.rollback_failures.len(), saved.len(), "{err}");
        for name in ["existing", "lower"] {
            let backup = fs::read_dir(root)
                .unwrap()
                .flatten()
                .find(|entry| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with(&format!(".{name}.agy-bak-"))
                })
                .expect("original available for manual recovery");
            assert_eq!(fs::read(backup.path()).unwrap(), b"seed");
        }
    }
}
