//! Phase 1 rename planning with chained/cyclic fixed-point vacate confirmation
//! and Windows case-only rename handling.

use crate::commit::fs_ops::{
    DirCaseCache, canonicalize_target_path, format_capped_read_error,
    has_windows_parent_dir_case_change, normalize_path_key, read_file_for_plan,
};
use crate::commit::identity::reject_if_hardlinked;
use crate::lock_diagnostics::LockConflicts;
use crate::plan::planner::{
    build_write_plan_from_hunks, check_max_edit_file_size, read_and_plan_text_hunks,
};
use crate::types::{
    DiskSnapshot, EditFailure, MAX_EDIT_FILE_BYTES, MergedEditEntry, MoveDestination, PlanOp,
    PlannedWrite,
};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct RenameDestInfo {
    original_path: Option<PathBuf>,
    snapshot: DiskSnapshot,
}

impl RenameDestInfo {
    fn vacated() -> Self {
        Self {
            original_path: None,
            snapshot: DiskSnapshot::VacatedInBatch,
        }
    }
}

#[derive(Default)]
struct MoveSourceState {
    effective_src_path: PathBuf,
    source: DiskSnapshot,
    new_bytes: Vec<u8>,
    hunk_count: usize,
    line_delta: isize,
    match_notes: Vec<String>,
    diff_old_text: Option<String>,
    diff_new_text: Option<String>,
}

fn inspect_rename_destination(
    item: &MergedEditEntry,
    effective_dest_path: &Path,
    conflicts: &LockConflicts,
    dir_cache: &DirCaseCache,
    cancel: Option<&CancellationToken>,
) -> Result<RenameDestInfo, String> {
    let rename_rel = item.rename_rel_path.as_deref().unwrap_or(&item.rel_path);
    let dst_lst = match fs::symlink_metadata(effective_dest_path) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(RenameDestInfo::default()),
        Err(err) => {
            return Err(format!(
                "{}: {}",
                item.rel_path,
                conflicts.format(effective_dest_path, &err)
            ));
        }
    };

    if dst_lst.is_dir() {
        return Err(format!(
            "{}: rename destination '{rename_rel}' is a directory",
            item.rel_path
        ));
    }
    if !item.overwrite {
        return Err(format!(
            "{}: rename destination '{rename_rel}' already exists (set overwrite: true to replace it)",
            item.rel_path
        ));
    }

    let dest_original_path = dir_cache.resolve_actual_disk_path(effective_dest_path);
    if dst_lst.file_type().is_symlink() {
        let link_target = fs::read_link(effective_dest_path).map_err(|e| {
            format!(
                "{}: {}",
                item.rel_path,
                conflicts.format(effective_dest_path, &e)
            )
        })?;
        return Ok(RenameDestInfo {
            original_path: dest_original_path,
            snapshot: DiskSnapshot::symlink(link_target),
        });
    }

    if dst_lst.len() > MAX_EDIT_FILE_BYTES {
        return Err(format!(
            "{}: rename destination '{rename_rel}' exceeds maximum size ({} bytes > {MAX_EDIT_FILE_BYTES} bytes)",
            item.rel_path,
            dst_lst.len()
        ));
    }
    reject_if_hardlinked(
        effective_dest_path,
        false,
        &item.rel_path,
        &format!("overwrite rename destination '{rename_rel}' on"),
    )?;
    let (bytes, read_meta) = read_file_for_plan(effective_dest_path, cancel).map_err(|err| {
        format_capped_read_error(
            &item.rel_path,
            effective_dest_path,
            &format!("rename destination '{rename_rel}' is a directory"),
            &format!("rename destination '{rename_rel}'"),
            err,
            conflicts,
        )
    })?;
    Ok(RenameDestInfo {
        original_path: dest_original_path,
        snapshot: DiskSnapshot::regular(bytes, Some(read_meta)),
    })
}

fn inspect_rename_source(
    item: &MergedEditEntry,
    effective_src_path: PathBuf,
    is_pure_case_only: bool,
    options: super::planner::HunkOptions<'_>,
    conflicts: &LockConflicts,
) -> Result<MoveSourceState, Vec<String>> {
    let src_lst = match fs::symlink_metadata(&effective_src_path) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(vec![format!(
                "{}: file does not exist (cannot rename)",
                item.rel_path
            )]);
        }
        Err(err) => {
            return Err(vec![format!(
                "{}: {}",
                item.rel_path,
                conflicts.format(&effective_src_path, &err)
            )]);
        }
    };
    if src_lst.is_dir() {
        return Err(vec![format!(
            "{}: refusing to rename a directory",
            item.rel_path
        )]);
    }

    let is_symlink = src_lst.file_type().is_symlink();
    if !item.has_text_edits() {
        if !is_symlink && !src_lst.is_file() {
            return Err(vec![format!(
                "{}: not a regular file (cannot rename)",
                item.rel_path
            )]);
        }
        if is_symlink {
            crate::plan::planner::check_whole_file_rev(item, None).map_err(|err| vec![err])?;
            let link_target = fs::read_link(&effective_src_path).map_err(|e| {
                vec![format!(
                    "{}: {}",
                    item.rel_path,
                    conflicts.format(&effective_src_path, &e)
                )]
            })?;
            return Ok(MoveSourceState {
                effective_src_path,
                source: DiskSnapshot::symlink(link_target),
                ..Default::default()
            });
        }
        check_max_edit_file_size(&item.rel_path, src_lst.len()).map_err(|e| vec![e])?;
        if !is_pure_case_only {
            reject_if_hardlinked(&effective_src_path, false, &item.rel_path, "rename")
                .map_err(|e| vec![e])?;
        }
        let (orig_buf, read_meta) = read_file_for_plan(&effective_src_path, options.cancel)
            .map_err(|err| {
                vec![format_capped_read_error(
                    &item.rel_path,
                    &effective_src_path,
                    "refusing to rename a directory",
                    "File",
                    err,
                    conflicts,
                )]
            })?;
        if item.expected_rev.is_some() {
            let text = crate::plan::planner::decode_optional_diff_text(&orig_buf, &item.rel_path);
            crate::plan::planner::check_whole_file_rev(item, text.as_deref())
                .map_err(|err| vec![err])?;
        }
        return Ok(MoveSourceState {
            effective_src_path,
            source: DiskSnapshot::regular(orig_buf.clone(), Some(read_meta)),
            new_bytes: orig_buf,
            ..Default::default()
        });
    }

    if is_symlink {
        let mode = if !item.symbol_ops.is_empty() {
            "symbol edits"
        } else {
            "'hunks'"
        };
        return Err(vec![format!(
            "{}: cannot combine 'rename_to' with {mode} on a symlink (rename the symlink alone, or edit the target file separately)",
            item.rel_path
        )]);
    }
    let planned = read_and_plan_text_hunks(&effective_src_path, item, true, options, conflicts)?;
    Ok(MoveSourceState {
        effective_src_path,
        source: DiskSnapshot::regular(planned.raw_bytes, Some(planned.meta)),
        new_bytes: planned.new_bytes,
        hunk_count: planned.applied_matches,
        line_delta: planned.line_delta,
        match_notes: planned.match_notes,
        diff_old_text: Some(planned.normalized_original),
        diff_new_text: Some(planned.new_normalized),
    })
}

fn populate_rename_plan(mut plan: PlannedWrite, source: MoveSourceState) -> PlannedWrite {
    plan.source = source.source;
    plan.new_bytes = source.new_bytes;
    plan.hunk_count = source.hunk_count;
    plan.line_delta = source.line_delta;
    plan.match_notes = source.match_notes;
    plan.diff_old_text = source.diff_old_text;
    plan.diff_new_text = source.diff_new_text;
    plan
}

fn build_case_rename_plan(
    item: &MergedEditEntry,
    source: MoveSourceState,
    effective_dest_path: PathBuf,
) -> PlannedWrite {
    let rename_rel = item
        .rename_rel_path
        .clone()
        .unwrap_or_else(|| item.rel_path.clone());
    let plan = item.new_plan(
        PlanOp::CaseOnlyRename {
            target_path: effective_dest_path,
            rel_path: rename_rel,
        },
        source.effective_src_path.clone(),
    );
    populate_rename_plan(plan, source)
}

fn build_move_rename_plan(
    item: &MergedEditEntry,
    source: MoveSourceState,
    effective_dest_path: PathBuf,
    dest_info: RenameDestInfo,
) -> PlannedWrite {
    let rename_rel = item
        .rename_rel_path
        .clone()
        .unwrap_or_else(|| item.rel_path.clone());
    let plan = item.new_plan(
        PlanOp::MoveRename(Box::new(MoveDestination {
            target_path: effective_dest_path,
            rel_path: rename_rel,
            original_path: dest_info.original_path,
            snapshot: dest_info.snapshot,
        })),
        source.effective_src_path.clone(),
    );
    populate_rename_plan(plan, source)
}

fn plan_same_key_rename(
    item: &MergedEditEntry,
    plans: &mut Vec<PlannedWrite>,
    errors: &mut Vec<String>,
    options: super::planner::HunkOptions<'_>,
    conflicts: &LockConflicts,
    dir_cache: &DirCaseCache,
) {
    let Some(rename_to_abs) = item.rename_to_abs.as_deref() else {
        return;
    };
    let actual_src = dir_cache.resolve_actual_disk_path(&item.write_target_path);
    let src_path = actual_src
        .clone()
        .unwrap_or_else(|| item.write_target_path.clone());

    if has_windows_parent_dir_case_change(&item.abs_path, rename_to_abs) {
        let kind_label = if item.abs_path.file_name() == rename_to_abs.file_name() {
            "directory-only case change"
        } else {
            "directory case change"
        };
        let ren_rel = item.rename_rel_path.as_deref().unwrap_or(&item.rel_path);
        errors.push(format!(
            "{}: {kind_label} ('{}' -> '{ren_rel}') is not supported; rename_to only renames files, not parent directories",
            item.rel_path, item.rel_path
        ));
        return;
    }

    let src_base = src_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let dst_base = rename_to_abs
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let is_case_only = actual_src.is_some()
        && src_base.to_lowercase() == dst_base.to_lowercase()
        && src_base != dst_base;

    if is_case_only {
        let effective_dest = src_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(&dst_base);
        match inspect_rename_source(item, src_path, !item.has_text_edits(), options, conflicts) {
            Ok(source) => plans.push(build_case_rename_plan(item, source, effective_dest)),
            Err(errs) => errors.extend(errs),
        }
        return;
    }

    if !item.has_text_edits() {
        if item.expected_rev.is_some() {
            match inspect_rename_source(item, src_path.clone(), true, options, conflicts) {
                Ok(source) => {
                    let mut plan = build_case_rename_plan(item, source, src_path);
                    plan.is_no_op = true;
                    plans.push(plan);
                }
                Err(errs) => errors.extend(errs),
            }
            return;
        }
        match fs::symlink_metadata(&src_path) {
            Ok(lst) if lst.is_dir() => {
                errors.push(format!("{}: refusing to rename a directory", item.rel_path));
                return;
            }
            Ok(lst) if !lst.is_file() && !lst.file_type().is_symlink() => {
                errors.push(format!(
                    "{}: not a regular file (cannot rename)",
                    item.rel_path
                ));
                return;
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                errors.push(format!(
                    "{}: file does not exist (cannot rename)",
                    item.rel_path
                ));
                return;
            }
            Err(err) => {
                errors.push(format!(
                    "{}: {}",
                    item.rel_path,
                    conflicts.format(&src_path, &err)
                ));
                return;
            }
        }
        let rename_rel = item
            .rename_rel_path
            .clone()
            .unwrap_or_else(|| item.rel_path.clone());
        let mut plan = item.new_plan(
            PlanOp::CaseOnlyRename {
                target_path: src_path.clone(),
                rel_path: rename_rel,
            },
            src_path,
        );
        plan.is_no_op = true;
        plans.push(plan);
        return;
    }

    let real_path = canonicalize_target_path(&src_path);
    match read_and_plan_text_hunks(&real_path, item, true, options, conflicts) {
        Ok(planned) => plans.push(build_write_plan_from_hunks(real_path, item, planned)),
        Err(errs) => errors.extend(errs),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MoveStatus {
    Ready,
    PendingDep,
    Failed,
}

struct MoveRenameState<'a> {
    item: &'a MergedEditEntry,
    actual_src_path: PathBuf,
    src_key: String,
    dst_key: String,
    effective_dest_path: PathBuf,
    source: Option<MoveSourceState>,
    dest_info: Option<RenameDestInfo>,
    dep_src_key: Option<String>,
    status: MoveStatus,
}

fn resolve_move_destination(
    state: &mut MoveRenameState<'_>,
    errors: &mut Vec<EditFailure>,
    conflicts: &LockConflicts,
    dir_cache: &DirCaseCache,
    cancel: Option<&CancellationToken>,
) {
    match inspect_rename_destination(
        state.item,
        &state.effective_dest_path,
        conflicts,
        dir_cache,
        cancel,
    ) {
        Ok(info) => {
            state.dest_info = Some(info);
            state.status = MoveStatus::Ready;
        }
        Err(err) => {
            state.status = MoveStatus::Failed;
            errors.push(EditFailure::for_entry(state.item, err));
        }
    }
}

pub(crate) fn plan_rename_batch(
    rename_entries: &[&MergedEditEntry],
    plans: &mut Vec<PlannedWrite>,
    confirmed_vacated_keys: &mut HashSet<String>,
    errors: &mut Vec<EditFailure>,
    options: super::planner::HunkOptions<'_>,
    conflicts: &LockConflicts,
    dir_cache: &DirCaseCache,
) {
    let mut move_states: Vec<MoveRenameState<'_>> = Vec::new();
    let mut idx_by_src_key: HashMap<String, usize> = HashMap::new();

    for &item in rename_entries {
        let Some(ref ren_target) = item.rename_target_path else {
            continue;
        };
        let actual_src_path = dir_cache
            .resolve_actual_disk_path(&item.write_target_path)
            .unwrap_or_else(|| item.write_target_path.clone());
        let effective_dest_path = dir_cache
            .resolve_windows_short_alias_path(ren_target)
            .unwrap_or_else(|| ren_target.clone());
        let src_key = normalize_path_key(&actual_src_path);
        let dst_key = normalize_path_key(&effective_dest_path);
        if src_key == dst_key {
            let mut same_key_errors = Vec::new();
            plan_same_key_rename(
                item,
                plans,
                &mut same_key_errors,
                options,
                conflicts,
                dir_cache,
            );
            errors.extend(
                same_key_errors
                    .into_iter()
                    .map(|err| EditFailure::for_entry(item, err)),
            );
            continue;
        }
        idx_by_src_key.insert(src_key.clone(), move_states.len());
        move_states.push(MoveRenameState {
            item,
            actual_src_path,
            src_key,
            dst_key,
            effective_dest_path,
            source: None,
            dest_info: None,
            dep_src_key: None,
            status: MoveStatus::PendingDep,
        });
    }

    for state in &mut move_states {
        let actual_src = std::mem::take(&mut state.actual_src_path);
        match inspect_rename_source(state.item, actual_src, false, options, conflicts) {
            Ok(source) => state.source = Some(source),
            Err(errs) => {
                state.status = MoveStatus::Failed;
                errors.extend(
                    errs.into_iter()
                        .map(|err| EditFailure::for_entry(state.item, err)),
                );
                continue;
            }
        }

        if confirmed_vacated_keys.contains(&state.dst_key) {
            state.dest_info = Some(RenameDestInfo::vacated());
            state.status = MoveStatus::Ready;
        } else if idx_by_src_key.contains_key(&state.dst_key) {
            state.dep_src_key = Some(state.dst_key.clone());
            state.status = MoveStatus::PendingDep;
        } else {
            resolve_move_destination(state, errors, conflicts, dir_cache, options.cancel);
        }
    }

    loop {
        let mut changed = false;
        for i in 0..move_states.len() {
            if move_states[i].status != MoveStatus::PendingDep {
                continue;
            }
            let dep_failed = move_states[i]
                .dep_src_key
                .as_ref()
                .and_then(|k| idx_by_src_key.get(k))
                .is_none_or(|&dep_idx| move_states[dep_idx].status == MoveStatus::Failed);
            if dep_failed {
                resolve_move_destination(
                    &mut move_states[i],
                    errors,
                    conflicts,
                    dir_cache,
                    options.cancel,
                );
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    for mut state in move_states {
        if state.status == MoveStatus::PendingDep {
            state.dest_info = Some(RenameDestInfo::vacated());
            state.status = MoveStatus::Ready;
        }
        if state.status == MoveStatus::Ready
            && let (Some(source), Some(dest_info)) = (state.source, state.dest_info)
        {
            confirmed_vacated_keys.insert(state.src_key);
            plans.push(build_move_rename_plan(
                state.item,
                source,
                state.effective_dest_path,
                dest_info,
            ));
        }
    }
}
