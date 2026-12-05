use super::{Change, Image, Session, digest};
use crate::commit::cas::{
    LockBoundaryPolicy, verify_plans_boundaries_under_lock, verify_plans_unchanged_on_disk,
};
use crate::commit::file_lock::{DEFAULT_LOCK_TIMEOUT, acquire_for_paths_with_timeout};
use crate::commit::fs_ops::{
    canonicalize_link_path, collect_read_only_dir_boundaries, collect_writable_roots,
    format_capped_read_error, is_path_within_dir, is_within_boundary_root, normalize_path_key,
    read_file_bytes_capped, resolve_actual_disk_path,
};
use crate::commit::transaction::{commit_planned_writes, rollback_committed_receipt};
use crate::lock_diagnostics::LockConflicts;
use crate::plan::planner::cas_meta_from_fs;
use crate::types::{CasMetadata, MAX_EDIT_FILE_BYTES, PlanKind, PlannedWrite};
use agyrs_core::ToolRuntimeConfig;
use agyrs_core::paths::{is_windows_unc_path, resolve_checked_path};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy)]
pub(super) struct RestoreScope<'a> {
    pub(super) norm_root: &'a Path,
    pub(super) canon_root: &'a Path,
    pub(super) allow_outside_cwd: bool,
    pub(super) extra_writable_dirs: &'a [PathBuf],
}

#[derive(Debug, Clone, Copy)]
pub(super) struct RollbackRange {
    pub(super) first_tx: u64,
    pub(super) last_tx: u64,
    pub(super) kept_baseline: u64,
}

impl RollbackRange {
    fn format_clause(self) -> String {
        let range = if self.first_tx == self.last_tx {
            format!("t{:03}", self.first_tx)
        } else {
            format!("t{:03}..=t{:03}", self.first_tx, self.last_tx)
        };
        let kept = if self.kept_baseline == 0 {
            "initial baseline kept".to_string()
        } else {
            format!("t{:03} kept", self.kept_baseline)
        };
        format!("{range} ({kept})")
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct RollbackOptions {
    pub(super) force: bool,
    pub(super) dry_run: bool,
    pub(super) range: Option<RollbackRange>,
}

pub(super) fn since(
    s: &Session,
    scope: RestoreScope<'_>,
    id: u64,
    paths: Option<&[String]>,
    force: bool,
    rolling: bool,
) -> Result<(Vec<Change>, Option<RollbackRange>), String> {
    let RestoreScope {
        norm_root,
        canon_root,
        allow_outside_cwd,
        extra_writable_dirs,
    } = scope;
    if paths.is_some_and(|p| p.is_empty() || p.len() > 500 || p.iter().any(|p| p.trim().is_empty()))
    {
        return Err("paths must contain 1-500 file paths".into());
    }
    let selected = if let Some(paths) = paths {
        let roots = (!allow_outside_cwd)
            .then(|| collect_writable_roots((norm_root, canon_root), extra_writable_dirs))
            .transpose()?;
        let mut keys = BTreeSet::new();
        for raw in paths {
            let path = resolve_checked_path(raw, norm_root)?;
            let entry = if let Some(roots) = roots.as_deref() {
                // Only probe parents inside an authorized spelling. A delete/rename
                // checkpoint records a leaf symlink as an entry, never as its referent.
                if is_windows_unc_path(&path.to_string_lossy())
                    && !roots.iter().any(|(norm, canon)| {
                        is_path_within_dir(&path, norm) || is_path_within_dir(&path, canon)
                    })
                {
                    return Err(format!(
                        "Path outside workspace and configured writable directories: {raw}"
                    ));
                }
                let entry = canonicalize_link_path(&path);
                if !roots.iter().any(|(norm, canon)| {
                    is_within_boundary_root(&path, norm, canon, is_path_within_dir(&entry, canon))
                }) {
                    return Err(format!(
                        "Path outside workspace and configured writable directories: {raw}"
                    ));
                }
                if !roots.iter().any(|(norm, canon)| {
                    let canon_ok = is_path_within_dir(&entry, canon);
                    is_within_boundary_root(&path, norm, canon, canon_ok) && canon_ok
                }) {
                    return Err(format!(
                        "Checkpoint path resolves outside its authorized directory: {raw}"
                    ));
                }
                entry
            } else {
                canonicalize_link_path(&path)
            };
            keys.insert(normalize_path_key(&entry));
        }
        Some(keys)
    } else {
        None
    };
    let mut net: BTreeMap<String, Change> = BTreeMap::new();
    let mut touched_tx: BTreeSet<u64> = BTreeSet::new();
    for record in s
        .records
        .iter()
        .filter(|r| r.id > id && r.root == canon_root)
    {
        for change in &record.changes {
            let key = normalize_path_key(&change.after_path);
            if selected.as_ref().is_some_and(|p| !p.contains(&key)) {
                continue;
            }
            if rolling && s.pending.contains(&record.id) {
                return Err(format!(
                    "t{:03} is still running inline verify; retry after it finishes",
                    record.id
                ));
            }
            touched_tx.insert(record.id);
            if let Some(previous) = net.get_mut(&key) {
                if rolling && !force && !previous.after.same_content(&change.before) {
                    return Err(format!(
                        "Conflict: {} was changed outside this session between transactions. No files restored.",
                        change.before_path.display()
                    ));
                }
                previous.after = change.after.clone();
                previous.after_path = change.after_path.clone();
            } else {
                net.insert(key, change.clone());
            }
        }
    }
    if let Some(sel) = selected
        && let Some(missing) = sel.iter().find(|key| !net.contains_key(*key))
    {
        return Err(format!(
            "Path has no changes since this checkpoint: {missing}"
        ));
    }
    let range = match (touched_tx.first().copied(), touched_tx.last().copied()) {
        (Some(first_tx), Some(last_tx)) => Some(RollbackRange {
            first_tx,
            last_tx,
            kept_baseline: id,
        }),
        _ => None,
    };
    Ok((net.into_values().collect(), range))
}

fn bytes_for(s: &Session, image: &Image) -> Result<Vec<u8>, String> {
    match image {
        Image::Absent => Ok(Vec::new()),
        Image::Directory => Ok(b"(directory)\n".to_vec()),
        Image::Link(path) => Ok(format!("symlink -> {}\n", path.display()).into_bytes()),
        Image::File(hash) => {
            let (bytes, _) = read_file_bytes_capped(&s.dir.join(hash), s.limit as u64)
                .map_err(|_| "Unreadable checkpoint blob".to_owned())?;
            if digest(&bytes).map_err(|e| e.to_string())? != *hash {
                return Err("Checkpoint blob hash mismatch; no files restored".into());
            }
            Ok(bytes)
        }
    }
}

fn preview(before: &[u8], after: &[u8], path: &Path, max: usize) -> String {
    // Avoid running a quadratic text diff or decoding megabytes just to generate an inline preview.
    if before.len().max(after.len()) > 128 * 1024 || before.contains(&0) || after.contains(&0) {
        return format!(
            "{}: {} -> {} bytes",
            path.display(),
            before.len(),
            after.len()
        );
    }
    let (Ok(old), Ok(new)) = (std::str::from_utf8(before), std::str::from_utf8(after)) else {
        return format!(
            "{}: {} -> {} bytes",
            path.display(),
            before.len(),
            after.len()
        );
    };
    let d = similar::TextDiff::configure()
        .timeout(std::time::Duration::from_millis(50))
        .diff_lines(old, new);
    let p = path.to_string_lossy();
    let text = d
        .unified_diff()
        .context_radius(2)
        .header(&p, &p)
        .to_string();
    agyrs_core::budget::truncate_with_byte_notice(&text, max)
}

pub(super) fn summarize(s: &Session, changes: &[Change], max: usize) -> Result<String, String> {
    let mut out = String::from("Changes since checkpoint:");
    for c in changes {
        if c.before.same_content(&c.after) && c.before_path == c.after_path {
            continue;
        }
        let rem = max.saturating_sub(out.len());
        if rem < 80 {
            out.push_str("\n...");
            break;
        }
        out.push('\n');
        if c.before_path != c.after_path {
            out.push_str(&format!(
                "{} -> {}\n",
                c.before_path.display(),
                c.after_path.display()
            ));
        }
        let diff = preview(
            &bytes_for(s, &c.before)?,
            &bytes_for(s, &c.after)?,
            &c.after_path,
            rem,
        );
        if diff.is_empty() {
            out.push_str(&format!("{}: changed file entry", c.after_path.display()));
        } else {
            out.push_str(&diff);
        }
    }
    Ok(out)
}

struct Disk {
    bytes: Option<Vec<u8>>,
    meta: Option<CasMetadata>,
    image: Image,
}
impl Disk {
    fn read(path: &Path, locks: &LockConflicts) -> Result<Self, String> {
        let meta = match fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(Disk {
                    bytes: None,
                    meta: None,
                    image: Image::Absent,
                });
            }
            Err(e) => {
                return Err(format!(
                    "Cannot inspect {}: {}",
                    path.display(),
                    locks.format(path, &e)
                ));
            }
        };
        if meta.file_type().is_symlink() {
            return fs::read_link(path)
                .map(|p| Disk {
                    bytes: None,
                    meta: None,
                    image: Image::Link(p),
                })
                .map_err(|e| locks.format(path, &e));
        }
        if meta.is_dir() {
            return Ok(Self {
                bytes: None,
                meta: None,
                image: Image::Directory,
            });
        }
        if !meta.is_file() {
            return Err(format!("{}: expected a regular file", path.display()));
        }
        let (bytes, meta) = read_file_bytes_capped(path, MAX_EDIT_FILE_BYTES).map_err(|e| {
            format_capped_read_error(
                &path.display().to_string(),
                path,
                "target path is a directory",
                "File",
                e,
                locks,
            )
        })?;
        let hash = digest(&bytes).map_err(|e| e.to_string())?;
        Ok(Disk {
            bytes: Some(bytes),
            meta: Some(cas_meta_from_fs(&meta)),
            image: Image::File(hash),
        })
    }
}

/// A created directory may be removed only if every entry is owned by this rollback.
fn check_directory_contents(dir: &Path, allowed: &BTreeSet<String>) -> Result<(), String> {
    for entry in fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
        let path = entry.map_err(|e| e.to_string())?.path();
        if !allowed.contains(&normalize_path_key(&path)) {
            return Err(format!(
                "Rollback conflict: untracked or unselected entry {}; no files restored.",
                path.display()
            ));
        }
    }
    Ok(())
}

pub(super) fn verify_committed_images(changes: &[Change]) -> Result<(), String> {
    let allowed = changes
        .iter()
        .filter(|c| !matches!(c.after, Image::Absent))
        .map(|c| normalize_path_key(&c.after_path))
        .collect();
    for c in changes {
        if matches!(c.after, Image::Directory) {
            check_directory_contents(&c.after_path, &allowed)?;
        }
        if !Disk::read(&c.after_path, &LockConflicts::default())?
            .image
            .same_content(&c.after)
        {
            return Err(format!(
                "{} was modified after commit",
                c.after_path.display()
            ));
        }
    }
    Ok(())
}

fn plan_restore(
    s: &Session,
    c: &Change,
    disk: Disk,
    actual_after: Option<&Path>,
) -> Result<PlannedWrite, String> {
    let has_entry = !matches!(disk.image, Image::Absent | Image::Directory);
    let disk_after_path = actual_after.unwrap_or(&c.after_path);
    let path = if has_entry {
        disk_after_path
    } else {
        &c.before_path
    };
    let kind = if matches!(c.before, Image::Absent | Image::Directory) {
        PlanKind::Delete
    } else if c.before_path != disk_after_path && has_entry {
        PlanKind::Rename
    } else {
        PlanKind::Write
    };
    let mut plan = PlannedWrite::new(kind, path.to_path_buf(), path.display().to_string());
    plan.existed = has_entry;
    plan.original_bytes = disk.bytes;
    plan.original_meta = disk.meta;
    let same_content = c.before.same_content(&disk.image);
    if let Image::Link(link) = disk.image {
        plan.original_symlink_target = Some(link);
        plan.replace_symlink_entry = true;
    }
    if kind == PlanKind::Rename {
        plan.rename_target_path = Some(c.before_path.clone());
        plan.rename_rel_path = Some(c.before_path.display().to_string());
        plan.is_case_only_rename =
            normalize_path_key(&c.before_path) == normalize_path_key(disk_after_path);
        plan.hunk_count = usize::from(
            matches!(c.before, Image::File(_)) && !(plan.is_case_only_rename && same_content),
        );
    }
    match &c.before {
        Image::File(_) => {
            plan.new_bytes = bytes_for(s, &c.before)?;
        }
        Image::Link(link) => {
            plan.restore_link = Some(link.clone());
            plan.replace_symlink_entry = true;
        }
        Image::Absent | Image::Directory => {}
    }
    Ok(plan)
}

// Journal blobs are deduplicated on disk, but each atomic plan holds its own
// current and restored bytes. Bound the whole batch before allocating its images.
pub(super) fn preflight_restore_size(
    s: &Session,
    changes: &[Change],
    budget: u64,
) -> Result<(), String> {
    let vacated_after_keys: BTreeSet<String> = changes
        .iter()
        .filter(|c| {
            matches!(c.before, Image::Absent | Image::Directory)
                || normalize_path_key(&c.before_path) != normalize_path_key(&c.after_path)
        })
        .map(|c| normalize_path_key(&c.after_path))
        .collect();
    let mut bytes = 0u64;
    for change in changes {
        if let Image::File(hash) = &change.before {
            let (size, _) = s.blobs.get(hash).ok_or("Missing checkpoint blob")?;
            bytes = bytes.saturating_add(*size as u64);
        }
        if let Ok(meta) = fs::symlink_metadata(&change.after_path)
            && meta.is_file()
        {
            bytes = bytes.saturating_add(meta.len());
        }
        let before_key = normalize_path_key(&change.before_path);
        let after_key = normalize_path_key(&change.after_path);
        if before_key != after_key
            && !matches!(change.before, Image::Absent | Image::Directory)
            && !vacated_after_keys.contains(&before_key)
            && let Ok(meta) = fs::symlink_metadata(&change.before_path)
            && meta.is_file()
        {
            bytes = bytes.saturating_add(meta.len());
        }
        if bytes > budget {
            return Err(
                "Rollback exceeds the in-memory restore budget. Select fewer paths in each call."
                    .into(),
            );
        }
    }
    Ok(())
}

pub(super) fn rollback(
    s: &mut Session,
    scope: RestoreScope<'_>,
    changes: &[Change],
    opts: RollbackOptions,
    cfg: ToolRuntimeConfig,
    locks: &LockConflicts,
) -> Result<String, String> {
    let RollbackOptions {
        force,
        dry_run: dry,
        range,
    } = opts;
    let RestoreScope {
        norm_root,
        canon_root,
        allow_outside_cwd,
        extra_writable_dirs,
    } = scope;
    let mut refs = Vec::new();
    for c in changes {
        refs.extend([c.before_path.as_path(), c.after_path.as_path()]);
    }
    let _locks = acquire_for_paths_with_timeout(&refs, DEFAULT_LOCK_TIMEOUT)?;
    let readonly = collect_read_only_dir_boundaries(norm_root, &[]);
    let writable_roots = (!allow_outside_cwd)
        .then(|| collect_writable_roots((norm_root, canon_root), extra_writable_dirs))
        .transpose()?;
    let policy = LockBoundaryPolicy {
        writable_roots: writable_roots.as_deref(),
        read_only_dirs: &readonly,
    };
    // Check parent confinement and read-only roots before reading potentially retargeted paths.
    let checks = refs
        .iter()
        .map(|p| PlannedWrite::new(PlanKind::Delete, p.to_path_buf(), p.display().to_string()))
        .collect();
    let checked = verify_plans_boundaries_under_lock(checks, &policy);
    if checked.stale_count > 0 {
        return Err(checked.errors.join("\n"));
    }
    let restore_budget = (s.limit as u64).saturating_mul(2);
    preflight_restore_size(s, changes, restore_budget)?;
    struct PreparedRestore<'a> {
        change: &'a Change,
        disk: Disk,
        actual_after: Option<PathBuf>,
        before_key: String,
        is_cross_path: bool,
    }

    let allowed = changes
        .iter()
        .filter(|c| {
            !matches!(c.after, Image::Absent)
                && !matches!(c.before, Image::File(_) | Image::Link(_))
        })
        .map(|c| normalize_path_key(&c.after_path))
        .collect();
    let mut remove_dirs = Vec::new();
    let mut restore_dirs = Vec::new();
    let mut prepared = Vec::new();
    let mut vacated_keys = BTreeSet::new();
    let mut conflicts = Vec::new();
    let mut diffs = String::new();
    for c in changes {
        let disk = Disk::read(&c.after_path, locks)?;
        let actual_after = resolve_actual_disk_path(&c.after_path);
        let changed_case = actual_after
            .as_deref()
            .is_some_and(|actual| actual != c.after_path);
        if !force && (!disk.image.same_content(&c.after) || changed_case) {
            conflicts.push(c.after_path.display().to_string());
            let rem = cfg.inline_max_bytes.saturating_sub(diffs.len());
            if rem > 100 {
                let current = match &disk.image {
                    Image::File(_) => disk.bytes.unwrap_or_default(),
                    _ => bytes_for(s, &disk.image)?,
                };
                diffs.push_str(&preview(
                    &bytes_for(s, &c.after)?,
                    &current,
                    &c.after_path,
                    rem,
                ));
                diffs.push('\n');
            }
            continue;
        }
        if c.before.same_content(&disk.image)
            && actual_after.as_deref().unwrap_or(&c.after_path) == c.before_path
        {
            continue;
        }
        if matches!(disk.image, Image::Directory) {
            if !matches!(c.after, Image::Directory) {
                return Err(format!(
                    "Rollback conflict: {} is an external directory",
                    c.after_path.display()
                ));
            }
            check_directory_contents(&c.after_path, &allowed)?;
            remove_dirs.push(c.after_path.clone());
            if matches!(c.before, Image::Absent) {
                continue;
            }
        }
        if matches!(c.before, Image::Directory) {
            restore_dirs.push(c.before_path.clone());
            if matches!(disk.image, Image::Absent | Image::Directory) {
                continue;
            }
        }
        if matches!(c.before, Image::Absent) && matches!(disk.image, Image::Absent) {
            continue;
        }
        let has_entry = !matches!(disk.image, Image::Absent | Image::Directory);
        let after_key = normalize_path_key(&c.after_path);
        let before_key = normalize_path_key(&c.before_path);
        let is_cross_path = before_key != after_key;
        let vacates_after =
            has_entry && (matches!(c.before, Image::Absent | Image::Directory) || is_cross_path);
        if vacates_after {
            vacated_keys.insert(after_key);
        }
        prepared.push(PreparedRestore {
            change: c,
            disk,
            actual_after,
            before_key,
            is_cross_path,
        });
    }
    let dir_keys: BTreeSet<_> = remove_dirs.iter().map(|p| normalize_path_key(p)).collect();
    let mut plan_bytes = 0u64;
    let mut plans = Vec::new();
    for item in prepared {
        let c = item.change;
        let restores_entry_to_other_path =
            item.is_cross_path && !matches!(c.before, Image::Absent | Image::Directory);
        let mut before_vacated = false;
        let mut before_disk = None;
        if restores_entry_to_other_path {
            if vacated_keys.contains(&item.before_key) {
                before_vacated = true;
            } else if !dir_keys.contains(&item.before_key) {
                let disk_at_before = Disk::read(&c.before_path, locks)?;
                if matches!(disk_at_before.image, Image::Directory) {
                    return Err(format!(
                        "Rollback conflict: {} is an external directory",
                        c.before_path.display()
                    ));
                }
                if !matches!(disk_at_before.image, Image::Absent) {
                    if !force {
                        conflicts.push(c.before_path.display().to_string());
                        let rem = cfg.inline_max_bytes.saturating_sub(diffs.len());
                        if rem > 100 {
                            diffs.push_str(&format!(
                                "External file exists at original path {}:\n",
                                c.before_path.display()
                            ));
                            let rem = cfg.inline_max_bytes.saturating_sub(diffs.len());
                            if rem > 80 {
                                let current = match &disk_at_before.image {
                                    Image::File(_) => disk_at_before.bytes.unwrap_or_default(),
                                    _ => bytes_for(s, &disk_at_before.image)?,
                                };
                                let diff = preview(
                                    &bytes_for(s, &c.before)?,
                                    &current,
                                    &c.before_path,
                                    rem,
                                );
                                if !diff.is_empty() {
                                    diffs.push_str(&diff);
                                    diffs.push('\n');
                                }
                            }
                        }
                        continue;
                    }
                    before_disk = Some(disk_at_before);
                }
            }
        }
        let mut plan = plan_restore(s, c, item.disk, item.actual_after.as_deref())?;
        if before_vacated {
            plan.dest_was_vacated_in_batch = true;
        } else if let Some(dest_disk) = before_disk {
            if plan.kind == PlanKind::Rename {
                plan.dest_existed = true;
                plan.dest_original_path = resolve_actual_disk_path(&c.before_path);
                plan.dest_original_bytes = dest_disk.bytes;
                plan.dest_original_meta = dest_disk.meta;
                if let Image::Link(link) = dest_disk.image {
                    plan.dest_original_symlink_target = Some(link);
                }
            } else {
                plan.existed = true;
                plan.original_bytes = dest_disk.bytes;
                plan.original_meta = dest_disk.meta;
                if let Image::Link(link) = dest_disk.image {
                    plan.original_symlink_target = Some(link);
                    plan.replace_symlink_entry = true;
                }
            }
        }
        plan_bytes = plan_bytes
            .saturating_add(plan.new_bytes.len() as u64)
            .saturating_add(
                plan.original_bytes
                    .as_ref()
                    .map_or(0, |bytes| bytes.len() as u64),
            )
            .saturating_add(
                plan.dest_original_bytes
                    .as_ref()
                    .map_or(0, |bytes| bytes.len() as u64),
            );
        if plan_bytes > restore_budget {
            return Err(
                "Rollback exceeds the in-memory restore budget. Select fewer paths in each call."
                    .into(),
            );
        }
        plans.push(plan);
    }
    if !conflicts.is_empty() {
        return Err(format!(
            "Rollback conflict; no files restored: {}\n{diffs}",
            conflicts.join(", ")
        ));
    }
    let checked = verify_plans_boundaries_under_lock(plans, &policy);
    if checked.stale_count > 0 {
        return Err(checked.errors.join("\n"));
    }
    let plans = checked.fresh_plans;
    // Recheck file CAS before any mutation. Directory-to-file destinations are
    // checked as directories above, then checked for absence after removing the tree.
    let (held_dirs, other): (Vec<_>, Vec<_>) = plans.into_iter().partition(|p| {
        dir_keys.contains(&normalize_path_key(&p.write_target_path))
            || p.rename_target_path
                .as_deref()
                .is_some_and(|dest| dir_keys.contains(&normalize_path_key(dest)))
    });
    let checked = verify_plans_unchanged_on_disk(other, locks);
    if checked.stale_count > 0 {
        return Err(checked.errors.join("\n"));
    }
    let mut plans = checked.fresh_plans;
    plans.extend(held_dirs);

    if plans.is_empty() && remove_dirs.is_empty() && restore_dirs.is_empty() {
        return Ok("No changes to restore.".into());
    }
    let paths: BTreeSet<_> = plans
        .iter()
        .map(|p| {
            if p.is_case_only_rename {
                p.rename_target_path
                    .as_ref()
                    .unwrap_or(&p.write_target_path)
            } else {
                &p.write_target_path
            }
        })
        .chain(remove_dirs.iter())
        .chain(restore_dirs.iter())
        .collect();
    let count = paths.len();
    let paths = paths
        .into_iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join("\n");
    if dry {
        let header = match range {
            Some(r) => format!(
                "Would restore {count} path(s) — Would roll back {}:",
                r.format_clause()
            ),
            None => format!("Would restore {count} path(s):"),
        };
        return Ok(format!("{header}\n{paths}"));
    }
    let (plans, created_dirs, warnings) =
        commit_with_directory_changes(plans, &mut remove_dirs, &mut restore_dirs, locks)?;
    if let Some(engine) = cfg.workspace_engine {
        engine.notify_paths_mutated(&refs.iter().map(|p| p.to_path_buf()).collect::<Vec<_>>());
    }
    let suffix = match s.record(canon_root, &plans, &created_dirs, &remove_dirs) {
        Ok(id) => format!(" [tx: t{id:03}]"),
        Err(e) => format!(" [checkpoint unavailable: {e}]"),
    };
    let header = match range {
        Some(r) => format!(
            "Restored {count} path(s) — Rolled back {}{suffix}",
            r.format_clause()
        ),
        None => format!("Restored {count} path(s){suffix}"),
    };
    let warnings = warnings.join("\n");
    Ok(format!("{header}\n{paths}\n{warnings}")
        .trim_end()
        .to_owned())
}

type RestoredBatch = (Vec<PlannedWrite>, Vec<PathBuf>, Vec<String>);

/// Delete recorded descendants before converting their directory back into a file.
/// remove_dir is deliberately nonrecursive: a racing insertion aborts the batch.
/// Both file phases use the regular atomic write engine and retain receipts for undo.
fn commit_with_directory_changes(
    plans: Vec<PlannedWrite>,
    remove_dirs: &mut [PathBuf],
    restore_dirs: &mut [PathBuf],
    conflicts: &LockConflicts,
) -> Result<RestoredBatch, String> {
    if remove_dirs.is_empty() && restore_dirs.is_empty() {
        let receipt = commit_planned_writes(&plans, conflicts).map_err(|e| e.to_string())?;
        return Ok((plans, receipt.created_dirs(), receipt.cleanup_warnings));
    }
    remove_dirs.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    restore_dirs.sort_by_key(|p| p.components().count());
    let (mut early, mut later): (Vec<_>, Vec<_>) =
        plans.into_iter().partition(|p| p.kind == PlanKind::Delete);
    let early_vacated_keys: BTreeSet<String> = early
        .iter()
        .map(|p| normalize_path_key(&p.write_target_path))
        .collect();
    let first = commit_planned_writes(&early, conflicts).map_err(|e| e.to_string())?;
    let mut removed = Vec::new();
    let mut created = Vec::new();
    let result = (|| {
        for dir in remove_dirs.iter() {
            fs::remove_dir(dir).map_err(|e| format!("Cannot remove {}: {e}", dir.display()))?;
            removed.push(dir);
        }
        for dir in restore_dirs.iter() {
            fs::create_dir(dir).map_err(|e| format!("Cannot restore {}: {e}", dir.display()))?;
            created.push(dir.clone());
        }
        for plan in &mut later {
            if plan.dest_was_vacated_in_batch {
                let dest = plan
                    .rename_target_path
                    .as_deref()
                    .unwrap_or(&plan.write_target_path);
                if early_vacated_keys.contains(&normalize_path_key(dest)) {
                    plan.dest_was_vacated_in_batch = false;
                }
            }
        }
        let checked = verify_plans_unchanged_on_disk(later, conflicts);
        if checked.stale_count > 0 {
            return Err(checked.errors.join("\n"));
        }
        let later = checked.fresh_plans;
        let receipt = commit_planned_writes(&later, conflicts).map_err(|e| e.to_string())?;
        Ok((later, receipt))
    })();
    match result {
        Ok((later, receipt)) => {
            created.extend(receipt.created_dirs());
            let mut warnings = first.cleanup_warnings;
            warnings.extend(receipt.cleanup_warnings);
            early.extend(later);
            Ok((early, created, warnings))
        }
        Err(error) => {
            let mut recovery = Vec::new();
            for dir in created.iter().rev() {
                if let Err(e) = fs::remove_dir(dir) {
                    recovery.push(format!("{}: {e}", dir.display()));
                }
            }
            for dir in removed.iter().rev() {
                if let Err(e) = fs::create_dir(dir) {
                    recovery.push(format!("{}: {e}", dir.display()));
                }
            }
            recovery.extend(
                rollback_committed_receipt(&first, &early, conflicts)
                    .into_iter()
                    .map(|f| format!("{}: {}", f.path, f.reason)),
            );
            if recovery.is_empty() {
                Err(error)
            } else {
                Err(format!(
                    "{error}; incomplete rollback: {}",
                    recovery.join(", ")
                ))
            }
        }
    }
}
