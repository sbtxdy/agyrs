#[cfg(test)]
use super::Session;
pub(super) use super::snapshot::{
    RestoreScope, RollbackOptions, SessionSnapshot, bytes_for_dir, preview, resolve_selected_keys,
    since_selected, snapshot_from_session, summarize_snapshot,
};
use super::{Change, Image, digest};
use crate::commit::cas::{
    LockBoundaryPolicy, verify_plans_boundaries_under_lock, verify_plans_unchanged_on_disk,
};
use crate::commit::file_lock::{
    DEFAULT_LOCK_TIMEOUT, LockAcquireError, acquire_for_paths_with_timeout_cancellable,
};
use crate::commit::fs_ops::{
    DirCaseCache, canonicalize_link_path, collect_read_only_dir_boundaries, collect_writable_roots,
    format_capped_read_error, read_file_bytes_capped, resolve_actual_disk_path,
};
use crate::commit::identity::entry_path_key;
use crate::commit::transaction::{commit_planned_writes, rollback_committed_receipt};
use crate::lock_diagnostics::LockConflicts;
use crate::plan::planner::cas_meta_from_fs;
use crate::types::{
    CasMetadata, DiskSnapshot, MAX_EDIT_FILE_BYTES, MoveDestination, PlanOp, PlannedWrite,
};
use agyrs_core::ToolRuntimeConfig;
use agyrs_core::paths::strip_windows_verbatim;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;

struct Disk {
    bytes: Option<Vec<u8>>,
    meta: Option<CasMetadata>,
    image: Image,
}
impl Disk {
    fn into_snapshot(self) -> DiskSnapshot {
        match self.image {
            Image::Link(target) => DiskSnapshot::symlink(target),
            Image::File(_) => match self.bytes {
                Some(bytes) => DiskSnapshot::regular(bytes, self.meta),
                None => DiskSnapshot::Absent,
            },
            Image::Absent | Image::Directory => DiskSnapshot::Absent,
        }
    }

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

pub(super) fn read_entry(path: &Path) -> Result<(Image, Option<Vec<u8>>), String> {
    let disk = Disk::read(path, &LockConflicts::default())?;
    Ok((disk.image, disk.bytes))
}

/// A created directory may be removed only if every entry is owned by this rollback.
fn check_directory_contents(dir: &Path, allowed: &BTreeSet<PathBuf>) -> Result<(), String> {
    for entry in fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
        let path = strip_windows_verbatim(entry.map_err(|e| e.to_string())?.path());
        if !allowed.contains(&path) {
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
        .map(|c| strip_windows_verbatim(c.after_path.clone()))
        .collect();
    let cases = DirCaseCache::default();
    let locks = LockConflicts::default();
    for c in changes {
        let disk = Disk::read(&c.after_path, &locks)?;
        let actual = cases.resolve_actual_disk_path(&canonicalize_link_path(&c.after_path));
        if !c.matches_after(&disk.image, actual.as_deref()) {
            return Err(format!(
                "{} was modified after commit",
                c.after_path.display()
            ));
        }
        if matches!(c.after, Image::Directory) {
            check_directory_contents(&c.after_path, &allowed)?;
        }
    }
    Ok(())
}

fn plan_restore(
    dir: &Path,
    limit: usize,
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
    let is_case_only_rename = entry_path_key(&c.before_path) == entry_path_key(disk_after_path);
    let op = if matches!(c.before, Image::Absent | Image::Directory) {
        PlanOp::Delete
    } else if c.before_path != disk_after_path && has_entry {
        let dest_rel = c.before_path.display().to_string();
        if is_case_only_rename {
            PlanOp::CaseOnlyRename {
                target_path: c.before_path.clone(),
                rel_path: dest_rel,
            }
        } else {
            PlanOp::MoveRename(Box::new(MoveDestination::new(
                c.before_path.clone(),
                dest_rel,
                DiskSnapshot::Absent,
            )))
        }
    } else {
        // Restoring a file into an absent entry creates that directory entry
        // from the perspective of downstream invalidation consumers. Keep the
        // distinction so MutationSet can report creations accurately.
        PlanOp::Write {
            created: matches!(disk.image, Image::Absent),
        }
    };
    let same_content = c.before.same_content(&disk.image);
    let mut plan = PlannedWrite::new(op, path.to_path_buf(), path.display().to_string());
    if matches!(disk.image, Image::Link(_)) {
        plan.replace_symlink_entry = true;
    }
    plan.source = disk.into_snapshot();
    if plan.is_rename() {
        plan.hunk_count = usize::from(
            matches!(c.before, Image::File(_)) && !(is_case_only_rename && same_content),
        );
    }
    match &c.before {
        Image::File(_) => {
            plan.new_bytes = bytes_for_dir(dir, limit, &c.before)?;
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
fn preflight_restore_size_with(
    mut blob_size: impl FnMut(&str) -> Option<usize>,
    changes: &[Change],
    budget: u64,
) -> Result<(), String> {
    let vacated_after_keys: BTreeSet<String> = changes
        .iter()
        .filter(|c| {
            matches!(c.before, Image::Absent | Image::Directory)
                || entry_path_key(&c.before_path) != entry_path_key(&c.after_path)
        })
        .map(|c| entry_path_key(&c.after_path))
        .collect();
    let mut bytes = 0u64;
    for change in changes {
        if let Image::File(hash) = &change.before {
            let size = blob_size(hash).ok_or("Missing checkpoint blob")?;
            bytes = bytes.saturating_add(size as u64);
        }
        if let Ok(meta) = fs::symlink_metadata(&change.after_path)
            && meta.is_file()
        {
            bytes = bytes.saturating_add(meta.len());
        }
        let before_key = entry_path_key(&change.before_path);
        let after_key = entry_path_key(&change.after_path);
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

#[cfg(test)]
pub(super) fn preflight_restore_size(
    s: &Session,
    changes: &[Change],
    budget: u64,
) -> Result<(), String> {
    preflight_restore_size_with(
        |hash| s.blobs.get(hash).map(|(size, _)| *size),
        changes,
        budget,
    )
}

pub(super) struct RollbackCommitted {
    pub(super) plans: Vec<PlannedWrite>,
    pub(super) created_dirs: Vec<PathBuf>,
    pub(super) remove_dirs: Vec<PathBuf>,
    pub(super) count: usize,
    pub(super) paths_text: String,
    pub(super) warnings: Vec<String>,
    clause: Option<String>,
}

pub(super) enum RollbackExecOutcome {
    Cancelled,
    NoOp(String),
    DryRun(String, String),
    Committed(RollbackCommitted),
}

pub(super) fn format_rollback_committed(committed: RollbackCommitted, suffix: &str) -> String {
    let header = match committed.clause {
        Some(clause) => format!(
            "Restored {} path(s) — Rolled back {clause}{suffix}",
            committed.count
        ),
        None => format!("Restored {} path(s){suffix}", committed.count),
    };
    let warnings = committed.warnings.join("\n");
    format!("{header}\n{}\n{warnings}", committed.paths_text)
        .trim_end()
        .to_owned()
}

fn append_conflict_diff(
    snapshot: &SessionSnapshot,
    diffs: &mut String,
    inline_max_bytes: usize,
    path: &Path,
    expected: &Image,
    actual: &Disk,
    header: Option<&str>,
) -> Result<(), String> {
    let rem = inline_max_bytes.saturating_sub(diffs.len());
    if rem <= 100 {
        return Ok(());
    }
    if let Some(hdr) = header {
        diffs.push_str(hdr);
    }
    let rem = inline_max_bytes.saturating_sub(diffs.len());
    if rem > 80 {
        let current = match &actual.image {
            Image::File(_) => actual.bytes.as_deref().unwrap_or_default().to_vec(),
            _ => bytes_for_dir(&snapshot.dir, snapshot.limit, &actual.image)?,
        };
        let diff = preview(
            &bytes_for_dir(&snapshot.dir, snapshot.limit, expected)?,
            &current,
            path,
            rem,
        );
        if !diff.is_empty() || header.is_none() {
            diffs.push_str(&diff);
            diffs.push('\n');
        }
    }
    Ok(())
}

#[derive(Default)]
struct PreviewEntry<'a> {
    current: Option<(&'a Path, Cow<'a, [u8]>)>,
    restored: Option<(&'a Path, Cow<'a, [u8]>)>,
}

fn entry_bytes<'a>(bytes: &'a [u8], link: Option<&Path>) -> Cow<'a, [u8]> {
    match link {
        Some(target) => Cow::Owned(format!("symlink -> {}\n", target.display()).into_bytes()),
        None => Cow::Borrowed(bytes),
    }
}

// Compare the exact CAS snapshots to the final state per path. A rename can
// overwrite an external file or reuse a path vacated by a different plan.
fn preview_path_key(path: &Path) -> PathBuf {
    PathBuf::from(entry_path_key(path))
}

fn append_force_preview(
    out: &mut String,
    plans: &[PlannedWrite],
    remove_dirs: &[PathBuf],
    restore_dirs: &[PathBuf],
    max_bytes: usize,
) {
    let mut entries = BTreeMap::<PathBuf, PreviewEntry>::new();
    for plan in plans {
        let source = &plan.write_target_path;
        let target = plan.effective_path();
        let destination = plan
            .destination_snapshot()
            .map(|snapshot| (target, snapshot));
        for (path, snapshot) in std::iter::once((source.as_path(), &plan.source)).chain(destination)
        {
            if snapshot.existed() {
                let bytes = entry_bytes(
                    snapshot.bytes().unwrap_or_default(),
                    snapshot.symlink_target(),
                );
                entries.entry(preview_path_key(path)).or_default().current = Some((path, bytes));
            }
        }
        if !matches!(&plan.op, &PlanOp::Delete) {
            let bytes = entry_bytes(&plan.new_bytes, plan.restore_link.as_deref());
            entries
                .entry(preview_path_key(target))
                .or_default()
                .restored = Some((target, bytes));
        }
    }
    for path in remove_dirs {
        entries.entry(preview_path_key(path)).or_default().current =
            Some((path, Cow::Borrowed(b"(directory)\n")));
    }
    for path in restore_dirs {
        entries.entry(preview_path_key(path)).or_default().restored =
            Some((path, Cow::Borrowed(b"(directory)\n")));
    }
    out.push_str("\nCurrent disk -> restore target:");
    for entry in entries.into_values() {
        let remaining = max_bytes.saturating_sub(out.len());
        if remaining < 80 {
            out.push_str("\n...");
            break;
        }
        let (path, old, new): (&Path, &[u8], &[u8]) = match (&entry.current, &entry.restored) {
            (Some((from, old)), Some((to, new))) => {
                if from != to {
                    out.push_str(&format!("\n{} -> {}", from.display(), to.display()));
                }
                (to, old, new)
            }
            (Some((from, old)), None) if old.is_empty() => {
                out.push_str(&format!("\n{}: empty file -> absent", from.display()));
                continue;
            }
            (None, Some((to, new))) if new.is_empty() => {
                out.push_str(&format!("\n{}: absent -> empty file", to.display()));
                continue;
            }
            (Some((from, old)), None) => (from, old, &[]),
            (None, Some((to, new))) => (to, &[], new),
            (None, None) => continue,
        };
        let diff = preview(old, new, path, remaining);
        out.push('\n');
        if diff.is_empty() {
            out.push_str(&format!("{}: changed file entry", path.display()));
        } else {
            out.push_str(diff.trim_end_matches('\n'));
        }
    }
}

pub(super) const STALE_PLAN: &str =
    "Stale rollback plan_rev. Obtain a fresh dry_run before retrying.";

pub(super) fn execute_rollback_snapshot(
    snapshot: &SessionSnapshot,
    scope: RestoreScope<'_>,
    opts: RollbackOptions<'_>,
    cfg: ToolRuntimeConfig,
    locks: &LockConflicts,
    changed_paths: &mut Vec<PathBuf>,
    cancel: Option<&CancellationToken>,
) -> Result<RollbackExecOutcome, String> {
    let RollbackOptions {
        force,
        dry_run: dry,
        range,
        request,
    } = opts;
    let expected = request.and_then(|req| req.plan_rev.as_deref());
    let mut observations = Vec::new();
    let RestoreScope {
        norm_root,
        canon_root,
        allow_outside_cwd,
        extra_writable_dirs,
    } = scope;
    let changes = &snapshot.changes;
    let mut refs = Vec::new();
    for c in changes {
        refs.extend([c.before_path.as_path(), c.after_path.as_path()]);
    }
    let file_locks =
        match acquire_for_paths_with_timeout_cancellable(&refs, DEFAULT_LOCK_TIMEOUT, cancel) {
            Ok(held) => held,
            Err(LockAcquireError::Cancelled) => return Ok(RollbackExecOutcome::Cancelled),
            Err(LockAcquireError::Failed(message)) => return Err(message),
        };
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
        .map(|p| PlannedWrite::new_delete(p.to_path_buf(), p.display().to_string()))
        .collect();
    let checked = verify_plans_boundaries_under_lock(checks, &policy);
    if !checked.failures.is_empty() {
        return Err(checked.distinct_messages().join("\n"));
    }
    let restore_budget = (snapshot.limit as u64).saturating_mul(2);
    preflight_restore_size_with(
        |hash| snapshot.blob_sizes.get(hash).copied(),
        changes,
        restore_budget,
    )?;
    struct PreparedRestore<'a> {
        change: &'a Change,
        disk: Disk,
        actual_after: Option<PathBuf>,
        before_key: String,
        is_cross_path: bool,
    }

    let mut allowed = BTreeSet::new();
    let mut remove_dirs = Vec::new();
    let mut restore_dirs = Vec::new();
    let mut prepared = Vec::new();
    let mut vacated_keys = BTreeSet::new();
    let mut conflicts = Vec::new();
    let mut diffs = String::new();
    for c in changes {
        let disk = Disk::read(&c.after_path, locks)?;
        // The leaf lookup preserves its input parent. Bind the full spelling
        // without turning an external parent rename into a file move on force.
        let actual_after = resolve_actual_disk_path(&c.after_path);
        let spelling = actual_after.as_deref().map(canonicalize_link_path);
        let matches = c.matches_after(&disk.image, spelling.as_deref());
        if dry || expected.is_some() {
            observations.push((spelling, disk.image.clone()));
        }
        if !force && !matches {
            conflicts.push(c.after_path.display().to_string());
            append_conflict_diff(
                snapshot,
                &mut diffs,
                cfg.inline_max_bytes,
                &c.after_path,
                &c.after,
                &disk,
                None,
            )?;
            continue;
        }
        if !matches!(c.after, Image::Absent)
            && !matches!(c.before, Image::File(_) | Image::Link(_))
            && let Some(path) = &actual_after
        {
            allowed.insert(strip_windows_verbatim(path.clone()));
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
        let after_key = entry_path_key(&c.after_path);
        let before_key = entry_path_key(&c.before_path);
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
    for dir in &remove_dirs {
        check_directory_contents(dir, &allowed)?;
    }
    let dir_keys: BTreeSet<_> = remove_dirs.iter().map(|p| entry_path_key(p)).collect();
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
                if dry || expected.is_some() {
                    observations.push((
                        resolve_actual_disk_path(&canonicalize_link_path(&c.before_path)),
                        disk_at_before.image.clone(),
                    ));
                }
                if matches!(disk_at_before.image, Image::Directory) {
                    return Err(format!(
                        "Rollback conflict: {} is an external directory",
                        c.before_path.display()
                    ));
                }
                if !matches!(disk_at_before.image, Image::Absent) {
                    if !force {
                        conflicts.push(c.before_path.display().to_string());
                        let hdr = format!(
                            "External file exists at original path {}:\n",
                            c.before_path.display()
                        );
                        append_conflict_diff(
                            snapshot,
                            &mut diffs,
                            cfg.inline_max_bytes,
                            &c.before_path,
                            &c.before,
                            &disk_at_before,
                            Some(&hdr),
                        )?;
                        continue;
                    }
                    before_disk = Some(disk_at_before);
                }
            }
        }
        let mut plan = plan_restore(
            &snapshot.dir,
            snapshot.limit,
            c,
            item.disk,
            item.actual_after.as_deref(),
        )?;
        if before_vacated {
            match &mut plan.op {
                PlanOp::MoveRename(dest) => dest.snapshot = DiskSnapshot::VacatedInBatch,
                PlanOp::Write { .. } => plan.source = DiskSnapshot::VacatedInBatch,
                PlanOp::Delete | PlanOp::CaseOnlyRename { .. } => {}
            }
        } else if let Some(dest_disk) = before_disk {
            let snap = dest_disk.into_snapshot();
            match &mut plan.op {
                PlanOp::MoveRename(dest) => {
                    dest.original_path = resolve_actual_disk_path(&c.before_path);
                    dest.snapshot = snap;
                }
                PlanOp::Write { .. } => {
                    if snap.symlink_target().is_some() {
                        plan.replace_symlink_entry = true;
                    }
                    plan.source = snap;
                }
                PlanOp::Delete | PlanOp::CaseOnlyRename { .. } => {}
            }
        }
        let snap_bytes = |s: &DiskSnapshot| s.bytes().map_or(0, |v| v.len() as u64);
        plan_bytes = plan_bytes
            .saturating_add(plan.new_bytes.len() as u64)
            .saturating_add(snap_bytes(&plan.source))
            .saturating_add(plan.destination_snapshot().map_or(0, snap_bytes));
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
    if !checked.failures.is_empty() {
        return Err(checked.distinct_messages().join("\n"));
    }
    let plans = checked.fresh_plans;
    // Recheck file CAS before any mutation. Directory-to-file destinations are
    // checked as directories above, then checked for absence after removing the tree.
    let (held_dirs, other): (Vec<_>, Vec<_>) = plans.into_iter().partition(|p| {
        dir_keys.contains(&entry_path_key(&p.write_target_path))
            || p.rename_target_path()
                .is_some_and(|dest| dir_keys.contains(&entry_path_key(dest)))
    });
    let checked = verify_plans_unchanged_on_disk(other, locks);
    if !checked.failures.is_empty() {
        return Err(checked.distinct_messages().join("\n"));
    }
    let mut plans = checked.fresh_plans;
    plans.extend(held_dirs);

    // Bind the preview to the same bytes and entry spellings used by the locked CAS,
    // including forced overwrites, untouched selections and rename destinations.
    let mut rev = String::new();
    if dry || expected.is_some() {
        let binding = serde_json::to_vec(&(
            "rollback-v1",
            canon_root,
            &snapshot.dir,
            snapshot.latest,
            &snapshot.transactions,
            range,
            request.map(|r| (&r.target, &r.paths)),
            force,
            changes,
            observations,
        ))
        .map_err(|err| err.to_string())?;
        rev = agyrs_core::rev::sha256_hex(&binding);
        if expected.is_some_and(|expected| expected != rev) {
            return Err(STALE_PLAN.into());
        }
    }
    if plans.is_empty() && remove_dirs.is_empty() && restore_dirs.is_empty() {
        return Ok(RollbackExecOutcome::NoOp("No changes to restore.".into()));
    }
    let paths: BTreeSet<_> = plans
        .iter()
        .map(|p| match &p.op {
            PlanOp::CaseOnlyRename { target_path, .. } => target_path.as_path(),
            _ => p.write_target_path.as_path(),
        })
        .chain(remove_dirs.iter().map(PathBuf::as_path))
        .chain(restore_dirs.iter().map(PathBuf::as_path))
        .collect();
    let count = paths.len();
    let paths_text = || {
        paths
            .into_iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join("\n")
    };
    let clause = range.map(|r| {
        r.format_clause(
            &snapshot.transactions,
            request.is_some_and(|req| req.paths.is_some()),
        )
    });
    if dry {
        drop(file_locks);
        let mut message = match clause {
            Some(clause) => format!("Would restore {count} path(s) — Would roll back {clause}:"),
            None => format!("Would restore {count} path(s):"),
        };
        if force {
            // Each diff names its path. A separate list can exhaust the entire preview budget.
            append_force_preview(
                &mut message,
                &plans,
                &remove_dirs,
                &restore_dirs,
                cfg.inline_max_bytes,
            );
        } else {
            message.push('\n');
            message.push_str(&paths_text());
        }
        return Ok(RollbackExecOutcome::DryRun(message, rev));
    }
    let paths = paths_text();
    let affected: BTreeSet<_> = plans
        .iter()
        .flat_map(|p| std::iter::once(p.write_target_path.as_path()).chain(p.rename_target_path()))
        .chain(remove_dirs.iter().map(PathBuf::as_path))
        .chain(restore_dirs.iter().map(PathBuf::as_path))
        .map(Path::to_path_buf)
        .collect();
    let affected: Vec<_> = affected.into_iter().collect();
    // Check after any wait for the journal lock. Once disk changes start, finish
    // the entire transaction and publish its receipt even if the caller cancels.
    let commit = || {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return None;
        }
        Some(commit_with_directory_changes(
            plans,
            &mut remove_dirs,
            &mut restore_dirs,
            locks,
        ))
    };
    let result = if expected.is_some() {
        // A hook in another process can append while we wait for file locks. Recheck
        // the journal under its transaction lock only after all file locks were taken.
        let scope = super::resolve_scope(canon_root, request.and_then(|r| r.session_id.as_deref()));
        super::registry::with_existing_scope(&scope, |session| {
            if session.dir != snapshot.dir || session.latest != snapshot.latest {
                return Err(STALE_PLAN.into());
            }
            Ok(commit())
        })?
    } else {
        commit()
    };
    let Some(result) = result else {
        return Ok(RollbackExecOutcome::Cancelled);
    };
    let (plans, created_dirs, warnings) = match result {
        Ok(res) => res,
        Err(err) => {
            if err.maybe_mutated {
                *changed_paths = affected;
                if let Some(engine) = cfg.workspace_engine {
                    engine.notify_paths_mutated(changed_paths);
                }
            }
            return Err(err.message);
        }
    };
    *changed_paths = affected;
    if let Some(engine) = cfg.workspace_engine {
        engine.notify_paths_mutated(changed_paths);
    }
    Ok(RollbackExecOutcome::Committed(RollbackCommitted {
        plans,
        created_dirs,
        remove_dirs,
        count,
        paths_text: paths,
        warnings,
        clause,
    }))
}

#[cfg(test)]
pub(super) fn rollback(
    s: &mut Session,
    scope: RestoreScope<'_>,
    changes: &[Change],
    opts: RollbackOptions<'_>,
    cfg: ToolRuntimeConfig,
    locks: &LockConflicts,
) -> Result<String, String> {
    let snapshot = snapshot_from_session(s, changes.to_vec(), opts.range);
    match execute_rollback_snapshot(&snapshot, scope, opts, cfg, locks, &mut Vec::new(), None)? {
        RollbackExecOutcome::Cancelled => unreachable!("test rollback has no cancellation token"),
        RollbackExecOutcome::NoOp(msg) | RollbackExecOutcome::DryRun(msg, _) => Ok(msg),
        RollbackExecOutcome::Committed(committed) => {
            let suffix = match s.record(
                scope.canon_root,
                &committed.plans,
                &committed.created_dirs,
                &committed.remove_dirs,
            ) {
                Ok(id) => format!(" [tx: t{id:03}]"),
                Err(e) => format!(" [checkpoint unavailable: {e}]"),
            };
            Ok(format_rollback_committed(committed, &suffix))
        }
    }
}

type RestoredBatch = (Vec<PlannedWrite>, Vec<PathBuf>, Vec<String>);

struct CommitDirError {
    message: String,
    maybe_mutated: bool,
}

/// Delete recorded descendants before converting their directory back into a file.
/// remove_dir is deliberately nonrecursive: a racing insertion aborts the batch.
/// Both file phases use the regular atomic write engine and retain receipts for undo.
fn commit_with_directory_changes(
    plans: Vec<PlannedWrite>,
    remove_dirs: &mut [PathBuf],
    restore_dirs: &mut [PathBuf],
    conflicts: &LockConflicts,
) -> Result<RestoredBatch, CommitDirError> {
    if remove_dirs.is_empty() && restore_dirs.is_empty() {
        let receipt = commit_planned_writes(&plans, conflicts).map_err(|e| CommitDirError {
            maybe_mutated: !e.rollback_failures.is_empty(),
            message: e.to_string(),
        })?;
        return Ok((plans, receipt.created_dirs(), receipt.cleanup_warnings));
    }
    remove_dirs.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    restore_dirs.sort_by_key(|p| p.components().count());
    let (mut early, mut later): (Vec<_>, Vec<_>) =
        plans.into_iter().partition(PlannedWrite::is_delete);
    let early_vacated_keys: BTreeSet<String> = early
        .iter()
        .map(|p| entry_path_key(&p.write_target_path))
        .collect();
    let first = commit_planned_writes(&early, conflicts).map_err(|e| CommitDirError {
        maybe_mutated: !e.rollback_failures.is_empty(),
        message: e.to_string(),
    })?;
    let mut removed = Vec::new();
    let mut created = Vec::new();
    let mut later_rollback_failed = false;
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
            match &mut plan.op {
                PlanOp::MoveRename(dest)
                    if dest.snapshot.is_vacated_in_batch()
                        && early_vacated_keys.contains(&entry_path_key(&dest.target_path)) =>
                {
                    dest.snapshot = DiskSnapshot::Absent;
                }
                PlanOp::Write { .. }
                    if plan.source.is_vacated_in_batch()
                        && early_vacated_keys
                            .contains(&entry_path_key(&plan.write_target_path)) =>
                {
                    plan.source = DiskSnapshot::Absent;
                }
                _ => {}
            }
        }
        let checked = verify_plans_unchanged_on_disk(later, conflicts);
        if !checked.failures.is_empty() {
            return Err(checked.distinct_messages().join("\n"));
        }
        let later = checked.fresh_plans;
        let receipt = commit_planned_writes(&later, conflicts).map_err(|e| {
            later_rollback_failed = !e.rollback_failures.is_empty();
            e.to_string()
        })?;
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
            let had_prior_disk_mutation =
                !early.is_empty() || !removed.is_empty() || !created.is_empty();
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
            let maybe_mutated =
                later_rollback_failed || !recovery.is_empty() || had_prior_disk_mutation;
            let message = if recovery.is_empty() {
                error
            } else {
                format!("{error}; incomplete rollback: {}", recovery.join(", "))
            };
            Err(CommitDirError {
                message,
                maybe_mutated,
            })
        }
    }
}
