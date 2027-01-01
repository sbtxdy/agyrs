//! Phase 2 compare-and-swap (CAS) disk snapshot verification and vacate propagation.

use crate::commit::fs_ops::{
    CappedReadError, canonicalize_target_path, check_cancelled, find_matching_read_only_dir,
    is_git_internal_path, is_path_within_dir, normalize_path_key, read_file_bytes_capped_once,
    rename_with_retry_checked, resolve_actual_disk_path, resolve_windows_short_alias_path,
    retry_windows_sharing_cancellable,
};
use crate::commit::identity::reject_if_hardlinked;
use crate::lock_diagnostics::{LockConflicts, is_lock_conflict};
use crate::types::{CasMetadata, DiskSnapshot, EditFailure, PlanOp, PlannedWrite};
use agyrs_core::paths::{strip_windows_verbatim_if_short, to_posix_path, to_windows_io_path};
use agyrs_core::workspace::{FileChangeStamp, FileFingerprint};
use rayon::prelude::*;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use tokio_util::sync::CancellationToken;

/// Files modified within this safety window always fall back to a full-byte CAS comparison
/// to catch same-second/coarse-clock same-size concurrent overwrites.
const CAS_MTIME_FAST_WINDOW: Duration = Duration::from_secs(2);

pub(crate) struct LockBoundaryPolicy<'a> {
    pub(crate) writable_roots: Option<&'a [(PathBuf, PathBuf)]>,
    pub(crate) read_only_dirs: &'a [(PathBuf, PathBuf)],
}

pub(crate) struct CasVerificationResult {
    pub(crate) fresh_plans: Vec<PlannedWrite>,
    pub(crate) stale_paths: Vec<PathBuf>,
    pub(crate) failures: Vec<EditFailure>,
}

impl CasVerificationResult {
    pub(crate) fn distinct_messages(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        self.failures
            .iter()
            .filter(|failure| seen.insert(&failure.message))
            .map(|failure| failure.message.clone())
            .collect()
    }
}

pub(super) fn format_cas_conflict(rel_path: &str) -> String {
    format!("{rel_path} changed on disk since planning; re-read before retrying")
}

fn verify_regular_file_unchanged(
    path: &Path,
    expected_bytes: &[u8],
    expected_meta: Option<&CasMetadata>,
    preflight_time: Option<SystemTime>,
) -> io::Result<bool> {
    let io_path = to_windows_io_path(path);
    let lst = fs::symlink_metadata(io_path.as_ref())?;
    if !lst.is_file() || lst.len() != expected_bytes.len() as u64 {
        return Ok(false);
    }
    let current_modified = lst.modified().ok();
    if let Some(meta) = expected_meta {
        if meta.len != lst.len() || meta.modified != current_modified {
            return Ok(false);
        }
        // A restored mtime alone cannot prove identity. Missing stamps require byte CAS.
        if let Some(now) = preflight_time
            && meta.stamp != FileChangeStamp::default()
            && let Some(mtime) = current_modified
            && meta
                .captured_at
                .min(now)
                .duration_since(mtime)
                .is_ok_and(|age| age >= CAS_MTIME_FAST_WINDOW)
            && let Some((fingerprint, stamp)) =
                FileChangeStamp::probe_regular_file(io_path.as_ref())
            && stamp != FileChangeStamp::default()
        {
            if stamp != meta.stamp || fingerprint != FileFingerprint::from_metadata(&lst) {
                return Ok(false);
            }
            // Restoring an old mtime can leave two writes in the same change-clock
            // tick. Only skip byte comparison if both clocks were already stable.
            if stamp.is_stable_at(fingerprint, meta.captured_at.min(now)) {
                return Ok(true);
            }
        }
    }
    // During a sharing retry require bytes even with an old, restored mtime.
    // The caller owns the retry budget, including any failed reopens.
    match read_file_bytes_capped_once(path, expected_bytes.len() as u64) {
        Ok(cur) => Ok(cur == expected_bytes),
        Err(CappedReadError::Io(err)) => Err(err),
        Err(CappedReadError::IsDir | CappedReadError::TooLarge { .. }) => Ok(false),
    }
}

fn verify_symlink_unchanged(path: &Path, expected_target: &Path) -> io::Result<bool> {
    let io_path = to_windows_io_path(path);
    if !fs::symlink_metadata(io_path.as_ref())?
        .file_type()
        .is_symlink()
    {
        return Ok(false);
    }
    Ok(fs::read_link(io_path.as_ref())? == expected_target)
}

fn verify_path_absent(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(to_windows_io_path(path).as_ref()) {
        Ok(_) => Ok(false),
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(true)
        }
        Err(err) => Err(err),
    }
}

pub(super) fn check_commit_snapshot(
    path: &Path,
    snapshot: &DiskSnapshot,
    label: &str,
    cancel: Option<&CancellationToken>,
) -> io::Result<()> {
    check_cancelled(cancel)?;
    let unchanged = match snapshot {
        DiskSnapshot::RegularFile { bytes, meta } => {
            verify_regular_file_unchanged(path, bytes, meta.as_ref(), None)
        }
        DiskSnapshot::Symlink { target } => verify_symlink_unchanged(path, target),
        // At publication the earlier vacating step has already run.
        DiskSnapshot::Absent | DiskSnapshot::VacatedInBatch => verify_path_absent(path),
    };
    require_unchanged(unchanged, label)
}

/// Rollback compares against the published bytes or link, never the planning metadata.
pub(super) fn check_published(path: &Path, bytes: &[u8], link: Option<&Path>) -> io::Result<()> {
    let exact_name = || resolve_actual_disk_path(path).as_deref() == Some(path);
    let unchanged = match link {
        Some(target) => verify_symlink_unchanged(path, target).map(|same| same && exact_name()),
        None => stable_regular_file(path, || {
            Ok(verify_regular_file_unchanged(path, bytes, None, None)? && exact_name())
        }),
    };
    require_unchanged(unchanged, &path.display().to_string())
}

// An editor can replace the path while the byte comparison still reads the old handle.
fn stable_regular_file(
    path: &Path,
    compare: impl FnOnce() -> io::Result<bool>,
) -> io::Result<bool> {
    let io_path = to_windows_io_path(path);
    let probe = || FileChangeStamp::probe_regular_file(io_path.as_ref());
    let before = probe();
    Ok(compare()? && before == probe())
}

fn require_unchanged(unchanged: io::Result<bool>, label: &str) -> io::Result<()> {
    match unchanged {
        Ok(true) => Ok(()),
        Err(err)
            if !matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Err(err)
        }
        _ => Err(io::Error::other(format_cas_conflict(label))),
    }
}

// The batch CAS runs before staging and can precede a later swap by many
// milliseconds. Recheck on the first attempt as well as every sharing retry.
// Deny in-place writes while comparing, but allow the atomic rename itself.
fn pin_for_swap(
    path: &Path,
    snapshot: &DiskSnapshot,
    label: &str,
    cancel: Option<&CancellationToken>,
) -> io::Result<Option<fs::File>> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ_DELETE: u32 = 1 | 4;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    check_cancelled(cancel)?;
    let pin = if matches!(snapshot, DiskSnapshot::RegularFile { .. }) {
        Some(
            fs::File::options()
                .read(true)
                .share_mode(FILE_SHARE_READ_DELETE)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(to_windows_io_path(path))
                .map_err(|err| match err.kind() {
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => {
                        io::Error::other(format_cas_conflict(label))
                    }
                    _ => err,
                })?,
        )
    } else {
        None
    };
    check_commit_snapshot(path, snapshot, label, cancel)?;
    if let Some(file) = &pin {
        // A writer can publish a different entry with an atomic rename while
        // the handle still refers to the original file.
        let stamp = FileChangeStamp::capture(file);
        if stamp != FileChangeStamp::default()
            && !FileChangeStamp::probe_regular_file(to_windows_io_path(path).as_ref())
                .is_some_and(|(_, current)| current == stamp)
        {
            return Err(io::Error::other(format_cas_conflict(label)));
        }
    }
    Ok(pin)
}

pub(super) fn vacate_snapshot(
    path: &Path,
    backup: &Path,
    snapshot: &DiskSnapshot,
    label: &str,
    cancel: Option<&CancellationToken>,
) -> io::Result<()> {
    let result = rename_with_retry_checked(path, backup, false, cancel, |retrying| {
        if !verify_path_absent(backup)? {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("Backup already exists: {}", backup.display()),
            ));
        }
        // The retry loop has already admitted the first atomic operation.
        pin_for_swap(path, snapshot, label, cancel.filter(|_| retrying))
    });
    match result {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            Err(io::Error::other(format_cas_conflict(label)))
        }
        result => result,
    }
}

pub(super) fn replace_snapshot(
    staged: &Path,
    target: &Path,
    snapshot: &DiskSnapshot,
    label: &str,
    cancel: Option<&CancellationToken>,
) -> io::Result<()> {
    rename_with_retry_checked(staged, target, snapshot.existed(), cancel, |retrying| {
        // Preserve the handoff boundary for an admitted replacement. Creation
        // and retries keep their cancellation check immediately before swap.
        let check_cancel = cancel.filter(|_| retrying || !snapshot.existed());
        pin_for_swap(target, snapshot, label, check_cancel)
    })
    .map_err(|err| {
        if !snapshot.existed() && err.kind() == io::ErrorKind::AlreadyExists {
            io::Error::other(format_cas_conflict(label))
        } else {
            err
        }
    })
}

fn describe_cas_mismatch(
    unchanged: io::Result<bool>,
    path: &Path,
    label: &str,
    conflicts: &LockConflicts,
) -> Option<String> {
    match unchanged {
        Ok(true) => None,
        Err(err) if is_lock_conflict(&err) => Some(format!(
            "{label}: CAS could not re-read the file: {}",
            conflicts.format(path, &err)
        )),
        _ => Some(format_cas_conflict(label)),
    }
}

fn verify_snapshot_unchanged(
    path: &Path,
    snapshot: &DiskSnapshot,
    check_absent: bool,
    now: SystemTime,
    cancel: Option<&CancellationToken>,
) -> io::Result<bool> {
    match snapshot {
        DiskSnapshot::Symlink { target } => verify_symlink_unchanged(path, target),
        DiskSnapshot::RegularFile { bytes, meta } => {
            retry_windows_sharing_cancellable(cancel, || {
                verify_regular_file_unchanged(path, bytes, meta.as_ref(), Some(now))
            })
        }
        DiskSnapshot::Absent if check_absent => verify_path_absent(path),
        DiskSnapshot::Absent | DiskSnapshot::VacatedInBatch => Ok(true),
    }
}

fn check_single_plan_cas(
    plan: &PlannedWrite,
    conflicts: &LockConflicts,
    now: SystemTime,
    cancel: Option<&CancellationToken>,
) -> Option<EditFailure> {
    if !plan.needs_snapshot_check() {
        return None;
    }

    let path = &plan.write_target_path;
    let source = verify_snapshot_unchanged(path, &plan.source, plan.is_write(), now, cancel);
    if let Some(error) = describe_cas_mismatch(source, path, &plan.rel_path, conflicts) {
        return Some(EditFailure::for_plan(plan, &plan.rel_path, error));
    }

    let replaces_source_inode = match &plan.op {
        PlanOp::Write { .. } => matches!(plan.source, DiskSnapshot::RegularFile { .. }),
        PlanOp::CaseOnlyRename { .. } => {
            plan.hunk_count > 0 && plan.source.symlink_target().is_none()
        }
        PlanOp::MoveRename(_) => plan.source.symlink_target().is_none(),
        PlanOp::Delete => false,
    };
    if replaces_source_inode
        && let Err(err) = reject_if_hardlinked(path, false, &plan.rel_path, "modify")
    {
        return Some(EditFailure::for_plan(plan, &plan.rel_path, err));
    }

    if let PlanOp::MoveRename(dest) = &plan.op {
        let dest_res =
            verify_snapshot_unchanged(&dest.target_path, &dest.snapshot, true, now, cancel);
        if let Some(err) =
            describe_cas_mismatch(dest_res, &dest.target_path, &dest.rel_path, conflicts)
        {
            return Some(EditFailure::for_plan(plan, &dest.rel_path, err));
        }
        if matches!(dest.snapshot, DiskSnapshot::RegularFile { .. })
            && let Err(err) =
                reject_if_hardlinked(&dest.target_path, false, &dest.rel_path, "overwrite")
        {
            return Some(EditFailure::for_plan(plan, &dest.rel_path, err));
        }
    }
    None
}

fn has_failed_vacated_ancestor(
    target: &Path,
    vacator_by_key: &HashMap<String, usize>,
    failures: &[Option<EditFailure>],
) -> bool {
    let mut cur = target.parent();
    while let Some(dir) = cur {
        if let Some(idx) = vacator_by_key.get(&normalize_path_key(dir))
            && failures[*idx].is_some()
        {
            return true;
        }
        cur = dir.parent();
    }
    false
}

fn insert_vacator_keys(vacator_by_key: &mut HashMap<String, usize>, path: &Path, idx: usize) {
    vacator_by_key.insert(normalize_path_key(path), idx);
    if let Some(resolved) = resolve_windows_short_alias_path(path) {
        vacator_by_key.insert(normalize_path_key(&resolved), idx);
    }
}

fn plan_vacator_failed(
    plan: &PlannedWrite,
    vacator_by_key: &HashMap<String, usize>,
    failures: &[Option<EditFailure>],
) -> bool {
    let dest_path = plan.effective_path();
    if plan.destination_vacated_in_batch() {
        let dep_key = normalize_path_key(dest_path);
        let matched = vacator_by_key.get(&dep_key).or_else(|| {
            resolve_windows_short_alias_path(dest_path)
                .and_then(|resolved| vacator_by_key.get(&normalize_path_key(&resolved)))
        });
        if matched.is_none_or(|idx| failures[*idx].is_some()) {
            return true;
        }
    }
    has_failed_vacated_ancestor(dest_path, vacator_by_key, failures)
}

fn check_plans_with_vacate_propagation(
    plans: &[PlannedWrite],
    parallel_at: usize,
    check_plan: impl Fn(&PlannedWrite) -> Option<EditFailure> + Sync,
    check_name: &str,
) -> Vec<Option<EditFailure>> {
    let mut vacator_by_key = HashMap::new();
    for (i, plan) in plans.iter().enumerate() {
        if plan.vacates_source() {
            insert_vacator_keys(&mut vacator_by_key, &plan.write_target_path, i);
        }
    }

    // Keep one slot per plan so a failed vacator can invalidate its dependents.
    let mut failures: Vec<_> = if plans.len() >= parallel_at {
        plans.par_iter().map(&check_plan).collect()
    } else {
        plans.iter().map(check_plan).collect()
    };
    loop {
        let mut changed = false;
        for (i, plan) in plans.iter().enumerate() {
            if failures[i].is_some() || plan.is_no_op {
                continue;
            }
            if plan_vacator_failed(plan, &vacator_by_key, &failures) {
                let target = plan.effective_rel_path();
                let message = format!(
                    "{target}: not vacated because a prerequisite edit failed its {check_name}"
                );
                failures[i] = Some(EditFailure::for_plan(plan, target, message));
                changed = true;
            }
        }
        if !changed {
            return failures;
        }
    }
}

fn partition_checked_plans(
    plans: Vec<PlannedWrite>,
    checks: Vec<Option<EditFailure>>,
) -> CasVerificationResult {
    let mut fresh_plans = Vec::with_capacity(plans.len());
    let mut failures = Vec::new();
    let mut stale_paths = Vec::new();
    for (plan, failure) in plans.into_iter().zip(checks) {
        if let Some(failure) = failure {
            if let Some(target) = plan.rename_target_path() {
                stale_paths.push(target.to_owned());
            }
            stale_paths.push(plan.write_target_path);
            failures.push(failure);
        } else {
            fresh_plans.push(plan);
        }
    }
    CasVerificationResult {
        fresh_plans,
        stale_paths,
        failures,
    }
}

pub(crate) fn verify_plans_unchanged_on_disk(
    plans: Vec<PlannedWrite>,
    conflicts: &LockConflicts,
) -> CasVerificationResult {
    verify_plans_unchanged_on_disk_cancellable(plans, conflicts, None)
}

pub(crate) fn verify_plans_unchanged_on_disk_cancellable(
    plans: Vec<PlannedWrite>,
    conflicts: &LockConflicts,
    cancel: Option<&CancellationToken>,
) -> CasVerificationResult {
    let now = SystemTime::now();
    let checks = check_plans_with_vacate_propagation(
        &plans,
        2,
        |plan| check_single_plan_cas(plan, conflicts, now, cancel),
        "disk check",
    );
    partition_checked_plans(plans, checks)
}

fn check_target_boundary_under_lock(
    target: &Path,
    label: &str,
    operates_on_link: bool,
    check_real_target: bool,
    policy: &LockBoundaryPolicy<'_>,
    parent_canon_map: &HashMap<&Path, PathBuf>,
) -> Option<String> {
    let parent_real: Option<Cow<'_, Path>> = target.parent().map(|parent| {
        if let Some(cached) = parent_canon_map.get(parent) {
            Cow::Borrowed(cached.as_path())
        } else {
            Cow::Owned(canonicalize_target_path(parent))
        }
    });
    let link_path: Cow<'_, Path> = match (&parent_real, target.file_name()) {
        (Some(real_parent), Some(name)) if target.parent() != Some(target) => {
            Cow::Owned(strip_windows_verbatim_if_short(
                to_windows_io_path(&real_parent.join(name)).into_owned(),
            ))
        }
        (Some(real_parent), None) if target.parent() != Some(target) => {
            Cow::Borrowed(real_parent.as_ref())
        }
        _ => Cow::Borrowed(target),
    };

    let leaf_meta = fs::symlink_metadata(to_windows_io_path(target).as_ref());
    let is_leaf_symlink = leaf_meta.as_ref().is_ok_and(|m| m.file_type().is_symlink());
    let has_win_short_leaf = target
        .file_name()
        .is_some_and(|n| n.to_string_lossy().contains('~'));
    let leaf_needs_canonicalize = match &leaf_meta {
        Ok(m) => {
            m.file_type().is_symlink()
                || m.is_dir()
                || target.file_name().is_none()
                || has_win_short_leaf
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            target.file_name().is_none() || has_win_short_leaf
        }
        Err(_) => true,
    };
    let real_path: Cow<'_, Path> = if leaf_needs_canonicalize {
        Cow::Owned(canonicalize_target_path(target))
    } else {
        Cow::Borrowed(link_path.as_ref())
    };
    let same_real_and_link = real_path.as_ref() == link_path.as_ref();

    if is_git_internal_path(&link_path) || (!same_real_and_link && is_git_internal_path(&real_path))
    {
        return Some(format!(
            "{label}: target resolved into Git internal metadata (.git) before commit (TOCTOU guard)"
        ));
    }

    if let Some(roots) = policy.writable_roots {
        let check_real = check_real_target || (!operates_on_link && is_leaf_symlink);
        // Plans may carry either the lexical root spelling or canonical path (e.g. directory
        // junctions or Windows 8.3 short paths). Both the entry and its resolved parent/leaf
        // must still stay inside the same root captured at authorization time.
        let allowed = roots.iter().any(|(norm, canon)| {
            let canon_ok = is_path_within_dir(&link_path, canon)
                && parent_real
                    .as_deref()
                    .is_none_or(|parent| is_path_within_dir(parent, canon))
                && (!check_real || same_real_and_link || is_path_within_dir(&real_path, canon));
            canon_ok
                && crate::commit::fs_ops::is_within_boundary_root(target, norm, canon, canon_ok)
        });
        if !allowed {
            return Some(format!(
                "{label}: target escaped workspace cwd and configured writable directories before commit (TOCTOU boundary guard)"
            ));
        }
    }

    if !policy.read_only_dirs.is_empty()
        && let Some(ro_dir) = find_matching_read_only_dir(
            target,
            &real_path,
            (!same_real_and_link).then_some(link_path.as_ref()),
            policy.read_only_dirs,
        )
    {
        let ro_display = to_posix_path(&ro_dir.to_string_lossy());
        return Some(format!(
            "{label}: target resolved inside read-only directory ({ro_display}) before commit (TOCTOU guard)"
        ));
    }

    None
}

fn plan_boundary_check_flags(plan: &PlannedWrite) -> (bool, bool) {
    let operates_on_link = !plan.is_write() || plan.replace_symlink_entry;
    let check_real = !plan.replace_symlink_entry && (plan.is_write() || plan.hunk_count > 0);
    (operates_on_link, check_real)
}

fn check_single_plan_boundary_under_lock(
    plan: &PlannedWrite,
    policy: &LockBoundaryPolicy<'_>,
    parent_canon_map: &HashMap<&Path, PathBuf>,
) -> Option<EditFailure> {
    if !plan.needs_snapshot_check() {
        return None;
    }
    let (operates_on_link, check_real) = plan_boundary_check_flags(plan);
    if let Some(err) = check_target_boundary_under_lock(
        &plan.write_target_path,
        &plan.rel_path,
        operates_on_link,
        check_real,
        policy,
        parent_canon_map,
    ) {
        return Some(EditFailure::for_plan(plan, &plan.rel_path, err));
    }
    if let Some(dest_path) = plan.rename_target_path() {
        let dest_label = plan.effective_rel_path();
        if let Some(err) = check_target_boundary_under_lock(
            dest_path,
            dest_label,
            true,
            false,
            policy,
            parent_canon_map,
        ) {
            return Some(EditFailure::for_plan(plan, dest_label, err));
        }
    }
    None
}

/// Re-verifies workspace confinement, `.git` protection, and `--read-only-dir` boundaries while
/// holding the commit guard and file locks, immediately before committing writes to disk.
pub(crate) fn verify_plans_boundaries_under_lock(
    plans: Vec<PlannedWrite>,
    policy: &LockBoundaryPolicy<'_>,
) -> CasVerificationResult {
    let mut unique_parents: Vec<&Path> = Vec::new();
    let mut seen_parents: HashSet<&Path> = HashSet::new();
    for plan in &plans {
        if !plan.needs_snapshot_check() {
            continue;
        }
        if let Some(parent) = plan.write_target_path.parent()
            && parent != plan.write_target_path.as_path()
            && seen_parents.insert(parent)
        {
            unique_parents.push(parent);
        }
        if let Some(dest) = plan.rename_target_path()
            && let Some(parent) = dest.parent()
            && parent != dest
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

    let checks = check_plans_with_vacate_propagation(
        &plans,
        4,
        |plan| check_single_plan_boundary_under_lock(plan, policy, &parent_canon_map),
        "TOCTOU boundary check",
    );
    partition_checked_plans(plans, checks)
}

#[cfg(test)]
mod tests {
    use super::plan_boundary_check_flags;
    use crate::types::{DiskSnapshot, MoveDestination, PlannedWrite};
    use std::path::PathBuf;

    #[test]
    fn missing_staged_source_is_not_a_changed_target() {
        let dir = crate::tests::TestDir::new("missing-stage");
        let target = dir.path().join("target.txt");
        std::fs::write(&target, "seed").unwrap();
        let err = super::replace_snapshot(
            &dir.path().join("absent-stage"),
            &target,
            &DiskSnapshot::regular(b"seed".to_vec(), None),
            "target.txt",
            None,
        )
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(std::fs::read(target).unwrap(), b"seed");
    }

    #[test]
    fn rollback_rejects_a_replacement_while_comparing_published_bytes() {
        use std::fs;
        use std::io::Read;

        let dir = crate::tests::TestDir::new("rollback-replace-open");
        let path = dir.path().join("current");
        let saved = dir.path().join("save");
        fs::write(&path, b"ours").unwrap();
        fs::write(&saved, b"peer").unwrap();
        let matches = super::stable_regular_file(&path, || {
            let mut open = fs::File::open(&path)?;
            agyrs_win32::win32::replace_file_posix(&saved, &path)?;
            let mut bytes = Vec::new();
            open.read_to_end(&mut bytes)?;
            assert_eq!(bytes, b"ours");
            Ok(true)
        })
        .unwrap();
        assert!(!matches);
        assert_eq!(fs::read(path).unwrap(), b"peer");
    }

    #[test]
    fn boundary_check_flags_do_not_check_real_target_when_replacing_symlink_entry() {
        let mut create_overwrite =
            PlannedWrite::new_write(PathBuf::from("link.txt"), "link.txt".to_string(), false);
        create_overwrite.hunk_count = 1;
        create_overwrite.replace_symlink_entry = true;
        assert_eq!(plan_boundary_check_flags(&create_overwrite), (true, false));

        let mut hunk_edit =
            PlannedWrite::new_write(PathBuf::from("link.txt"), "link.txt".to_string(), false);
        hunk_edit.hunk_count = 1;
        assert_eq!(plan_boundary_check_flags(&hunk_edit), (false, true));

        let delete_link =
            PlannedWrite::new_delete(PathBuf::from("link.txt"), "link.txt".to_string());
        assert_eq!(plan_boundary_check_flags(&delete_link), (true, false));

        let rename_only = PlannedWrite::new_move_rename(
            PathBuf::from("link.txt"),
            "link.txt".to_string(),
            MoveDestination::new(
                PathBuf::from("dest.txt"),
                "dest.txt".to_string(),
                DiskSnapshot::Absent,
            ),
        );
        assert_eq!(plan_boundary_check_flags(&rename_only), (true, false));

        let mut rename_with_hunks = PlannedWrite::new_move_rename(
            PathBuf::from("link.txt"),
            "link.txt".to_string(),
            MoveDestination::new(
                PathBuf::from("dest.txt"),
                "dest.txt".to_string(),
                DiskSnapshot::Absent,
            ),
        );
        rename_with_hunks.hunk_count = 1;
        assert_eq!(plan_boundary_check_flags(&rename_with_hunks), (true, true));
    }

    #[test]
    fn verify_plans_boundaries_allows_aliased_root_but_blocks_cross_root_escape() {
        use super::{LockBoundaryPolicy, verify_plans_boundaries_under_lock};
        use crate::commit::fs_ops::{
            anchor_workspace_boundary, create_dir_alias, remove_dir_alias,
        };
        use crate::tests::TestDir;
        use std::fs;

        let dir = TestDir::new("cas-aliased-root");
        let real_ws = dir.path().join("real_ws");
        let real_other = dir.path().join("real_other");
        let alias_ws = dir.path().join("alias_ws");
        let alias_other = dir.path().join("alias_other");
        fs::create_dir_all(&real_ws).expect("mkdir real_ws");
        fs::create_dir_all(&real_other).expect("mkdir real_other");
        create_dir_alias(&real_ws, &alias_ws);
        create_dir_alias(&real_other, &alias_other);

        let (norm_ws, canon_ws) = anchor_workspace_boundary(&alias_ws);
        let (norm_other, canon_other) = anchor_workspace_boundary(&alias_other);
        assert_ne!(norm_ws, canon_ws);

        fs::write(real_ws.join("ok.txt"), "hello").expect("seed ok");
        let mut ok_plan =
            PlannedWrite::new_write(alias_ws.join("ok.txt"), "ok.txt".to_string(), false);
        ok_plan.hunk_count = 1;
        let ok_res = verify_plans_boundaries_under_lock(
            vec![ok_plan],
            &LockBoundaryPolicy {
                writable_roots: Some(&[(norm_ws.clone(), canon_ws.clone())]),
                read_only_dirs: &[],
            },
        );
        assert_eq!(ok_res.failures.len(), 0, "errors={:?}", ok_res.failures);

        let escape_dir = real_ws.join("escape_dir");
        create_dir_alias(&real_other, &escape_dir);
        fs::write(real_other.join("secret.txt"), "secret").expect("seed secret");
        let mut escape_plan = PlannedWrite::new_write(
            alias_ws.join("escape_dir").join("secret.txt"),
            "escape_dir/secret.txt".to_string(),
            false,
        );
        escape_plan.hunk_count = 1;
        let escape_res = verify_plans_boundaries_under_lock(
            vec![escape_plan],
            &LockBoundaryPolicy {
                writable_roots: Some(&[(norm_ws, canon_ws), (norm_other, canon_other)]),
                read_only_dirs: &[],
            },
        );
        assert_eq!(escape_res.failures.len(), 1);
        assert!(
            escape_res.failures[0]
                .message
                .contains("TOCTOU boundary guard"),
            "unexpected errors: {:?}",
            escape_res.failures
        );

        remove_dir_alias(&escape_dir);
        remove_dir_alias(&alias_ws);
        remove_dir_alias(&alias_other);
    }

    #[test]
    fn verify_plans_boundaries_blocks_cross_root_escape_under_tilde_ancestor() {
        use super::{LockBoundaryPolicy, verify_plans_boundaries_under_lock};
        use crate::commit::fs_ops::{
            anchor_workspace_boundary, create_dir_alias, remove_dir_alias,
        };
        use crate::tests::TestDir;
        use std::fs;

        let dir = TestDir::new("cas-tilde-ancestor");
        let tilde_parent = dir.path().join("runner~1");
        let real_ws = tilde_parent.join("real_ws");
        let real_other = tilde_parent.join("real_other");
        let alias_ws = tilde_parent.join("alias_ws");
        let alias_other = tilde_parent.join("alias_other");
        fs::create_dir_all(&real_ws).expect("mkdir real_ws");
        fs::create_dir_all(&real_other).expect("mkdir real_other");
        create_dir_alias(&real_ws, &alias_ws);
        create_dir_alias(&real_other, &alias_other);

        let (norm_ws, canon_ws) = anchor_workspace_boundary(&alias_ws);
        let (norm_other, canon_other) = anchor_workspace_boundary(&alias_other);

        fs::write(real_ws.join("ok.txt"), "hello").expect("seed ok");
        let mut ok_plan =
            PlannedWrite::new_write(alias_ws.join("ok.txt"), "ok.txt".to_string(), false);
        ok_plan.hunk_count = 1;
        let ok_res = verify_plans_boundaries_under_lock(
            vec![ok_plan],
            &LockBoundaryPolicy {
                writable_roots: Some(&[(norm_ws.clone(), canon_ws.clone())]),
                read_only_dirs: &[],
            },
        );
        assert_eq!(ok_res.failures.len(), 0, "errors={:?}", ok_res.failures);

        let escape_dir = real_ws.join("escape_dir");
        create_dir_alias(&real_other, &escape_dir);
        fs::write(real_other.join("secret.txt"), "secret").expect("seed secret");
        let mut escape_plan = PlannedWrite::new_write(
            alias_ws.join("escape_dir").join("secret.txt"),
            "escape_dir/secret.txt".to_string(),
            false,
        );
        escape_plan.hunk_count = 1;
        let escape_res = verify_plans_boundaries_under_lock(
            vec![escape_plan],
            &LockBoundaryPolicy {
                writable_roots: Some(&[(norm_ws, canon_ws), (norm_other, canon_other)]),
                read_only_dirs: &[],
            },
        );
        assert_eq!(escape_res.failures.len(), 1);
        assert!(
            escape_res.failures[0]
                .message
                .contains("TOCTOU boundary guard"),
            "unexpected errors: {:?}",
            escape_res.failures
        );

        remove_dir_alias(&escape_dir);
        remove_dir_alias(&alias_ws);
        remove_dir_alias(&alias_other);
    }

    #[test]
    fn is_lexical_boundary_ok_handles_genuine_8dot3_short_ancestors_without_junction_escape() {
        use crate::commit::fs_ops::{create_dir_alias, is_lexical_boundary_ok, remove_dir_alias};
        use crate::tests::TestDir;
        use std::fs;
        use std::path::Path;

        fn query_short_leaf(dir: &Path, long_leaf: &str) -> Option<String> {
            let cmd = format!("for %I in ({long_leaf}) do @echo %~sI");
            let output = std::process::Command::new("cmd")
                .args(["/d", "/c", &cmd])
                .current_dir(dir)
                .output()
                .ok()?;
            if !output.status.success() {
                return None;
            }
            let line = output
                .stdout
                .split(|&b| b == b'\r' || b == b'\n')
                .find(|s| !s.is_empty())?;
            let leaf_bytes = line.rsplit(|&b| b == b'\\' || b == b'/').next()?;
            let short_leaf = std::str::from_utf8(leaf_bytes).ok()?.trim().to_owned();
            if !short_leaf.contains('~') || short_leaf.eq_ignore_ascii_case(long_leaf) {
                return None;
            }
            fs::symlink_metadata(dir.join(&short_leaf))
                .is_ok()
                .then_some(short_leaf)
        }

        let dir = TestDir::new("fs-8dot3-boundary");
        let canon_dir = agyrs_core::paths::canonicalize_best_effort(dir.path());
        let long_ws = canon_dir.join("verylongworkspace_8dot3_dir");
        let long_other = canon_dir.join("verylongother_8dot3_dir");
        fs::create_dir_all(long_ws.join("sub")).expect("mkdir long_ws");
        fs::create_dir_all(&long_other).expect("mkdir long_other");

        let junc_tilde = canon_dir.join("junc~1");
        create_dir_alias(&long_other, &junc_tilde);
        assert!(!is_lexical_boundary_ok(
            &junc_tilde.join("escape.txt"),
            &long_other,
            true
        ));
        remove_dir_alias(&junc_tilde);

        let Some(short_leaf) = query_short_leaf(&canon_dir, "verylongworkspace_8dot3_dir") else {
            eprintln!(
                "[SKIP] is_lexical_boundary_ok_handles_genuine_8dot3_short_ancestors_without_junction_escape: volume has 8.3 short names disabled"
            );
            return;
        };
        let short_ws = canon_dir.join(short_leaf);
        assert!(is_lexical_boundary_ok(
            &short_ws.join("sub").join("file.txt"),
            &long_ws,
            true
        ));
        assert!(is_lexical_boundary_ok(
            &long_ws.join("sub").join("file.txt"),
            &short_ws,
            true
        ));
        assert!(!is_lexical_boundary_ok(
            &short_ws.join("sub").join("file.txt"),
            &long_ws,
            false
        ));
        assert!(!is_lexical_boundary_ok(
            &short_ws.join("escape.txt"),
            &long_other,
            true
        ));
    }

    #[test]
    fn cas_phase2_catches_concurrent_create_symlink_change_vacate_propagation_and_rename_boundary()
    {
        use super::{
            LockBoundaryPolicy, describe_cas_mismatch, verify_path_absent,
            verify_plans_boundaries_under_lock, verify_plans_unchanged_on_disk,
        };
        use crate::commit::fs_ops::anchor_workspace_boundary;
        use crate::lock_diagnostics::LockConflicts;
        use crate::tests::TestDir;
        use std::fs;
        use std::io;

        let dir = TestDir::new("cas-mutation-gaps");
        let root = dir.path();

        // 1. `verify_path_absent` + `Write(existed=false)` + `Rename(dest_existed=false)` collision.
        let existing_file = root.join("already.txt");
        fs::write(&existing_file, "present\n").expect("seed existing");
        let absent_file = root.join("never.txt");
        assert!(verify_path_absent(&absent_file).expect("absent ok"));
        assert!(!verify_path_absent(&existing_file).expect("existing false"));
        assert!(
            verify_path_absent(&existing_file.join("child")).expect("under regular file is absent")
        );
        assert!(verify_path_absent(std::path::Path::new("bad\0path")).is_err());

        let conflicts = LockConflicts::default();
        assert!(
            describe_cas_mismatch(
                Err(io::Error::new(io::ErrorKind::NotFound, "gone")),
                &existing_file,
                "already.txt",
                &conflicts,
            )
            .expect("error msg")
            .contains("changed on disk")
        );
        assert!(
            describe_cas_mismatch(
                Err(io::Error::from_raw_os_error(32)),
                &existing_file,
                "already.txt",
                &conflicts,
            )
            .expect("lock msg")
            .contains("CAS could not re-read the file")
        );

        let create_race =
            PlannedWrite::new_write(existing_file.clone(), "already.txt".to_string(), true);
        let create_res = verify_plans_unchanged_on_disk(vec![create_race], &conflicts);
        assert_eq!(create_res.failures.len(), 1);

        let ren_src = root.join("ren_src.txt");
        fs::write(&ren_src, "src").expect("seed ren_src");
        let mut rename_dest_race = PlannedWrite::new_move_rename(
            ren_src.clone(),
            "ren_src.txt".to_string(),
            MoveDestination::new(
                existing_file.clone(),
                "already.txt".to_string(),
                DiskSnapshot::Absent,
            ),
        );
        rename_dest_race.source = DiskSnapshot::regular(b"src".to_vec(), None);
        let ren_dest_res = verify_plans_unchanged_on_disk(vec![rename_dest_race], &conflicts);
        assert_eq!(ren_dest_res.failures.len(), 1);

        let delete_absent = PlannedWrite::new_delete(absent_file, "never.txt".to_string());
        assert_eq!(
            verify_plans_unchanged_on_disk(vec![delete_absent], &conflicts)
                .failures
                .len(),
            0
        );

        // 2. `verify_symlink_unchanged`: plan expecting symlink must fail when disk entry is regular file.
        let mut link_expectation =
            PlannedWrite::new_write(existing_file, "already.txt".to_string(), false);
        link_expectation.source = DiskSnapshot::symlink(PathBuf::from("other_target"));
        let link_res = verify_plans_unchanged_on_disk(vec![link_expectation], &conflicts);
        assert_eq!(link_res.failures.len(), 1);

        // 3. `plan_vacator_failed` + `has_failed_vacated_ancestor` propagation (CAS and TOCTOU).
        let vac_dir = root.join("vac_target");
        fs::create_dir_all(&vac_dir).expect("mkdir vac_dir");
        let vac_old = vac_dir.join("old.txt");
        fs::write(&vac_old, "old-disk").expect("seed vac_old");

        let mut vac_delete =
            PlannedWrite::new_delete(vac_old.clone(), "vac_target/old.txt".to_string());
        vac_delete.source = DiskSnapshot::regular(b"stale-expectation".to_vec(), None);
        let mut vacated_recreate =
            PlannedWrite::new_write(vac_old.clone(), "vac_target/old.txt".to_string(), true);
        vacated_recreate.source = DiskSnapshot::VacatedInBatch;
        let child_under_vac = PlannedWrite::new_write(
            vac_old.join("child.txt"),
            "vac_target/old.txt/child.txt".to_string(),
            true,
        );

        let cas_prop = verify_plans_unchanged_on_disk(
            vec![
                vac_delete.clone(),
                vacated_recreate.clone(),
                child_under_vac.clone(),
            ],
            &conflicts,
        );
        assert_eq!(cas_prop.failures.len(), 3);
        // The stale delete and the blocked recreate have distinct causes on the same path.
        assert_eq!(cas_prop.distinct_messages().len(), 3);
        assert!(cas_prop.failures[1].message.contains("not vacated"));
        assert!(cas_prop.fresh_plans.is_empty());

        // Control: when vacator matches disk, neither dependent is falsely marked stale.
        vac_delete.source = DiskSnapshot::regular(b"old-disk".to_vec(), None);
        let cas_ok = verify_plans_unchanged_on_disk(
            vec![vac_delete, vacated_recreate, child_under_vac],
            &conflicts,
        );
        assert_eq!(cas_ok.failures.len(), 0, "errors={:?}", cas_ok.failures);
        assert_eq!(cas_ok.fresh_plans.len(), 3);

        // Rename vacator propagates to rename-into-vacated destination; case-only rename does NOT vacate.
        let mut vac_rename = PlannedWrite::new_move_rename(
            vac_old.clone(),
            "vac_target/old.txt".to_string(),
            MoveDestination::new(
                root.join("vac_moved.txt"),
                "vac_moved.txt".to_string(),
                DiskSnapshot::Absent,
            ),
        );
        vac_rename.source = DiskSnapshot::regular(b"stale".to_vec(), None);
        let mut ren_into_vac = PlannedWrite::new_move_rename(
            ren_src.clone(),
            "ren_src.txt".to_string(),
            MoveDestination::new(
                vac_old.clone(),
                "vac_target/old.txt".to_string(),
                DiskSnapshot::VacatedInBatch,
            ),
        );
        ren_into_vac.source = DiskSnapshot::regular(b"src".to_vec(), None);
        let ren_prop = verify_plans_unchanged_on_disk(vec![vac_rename, ren_into_vac], &conflicts);
        assert_eq!(ren_prop.failures.len(), 2);

        let mut case_only_fail = PlannedWrite::new_case_rename(
            vac_old.clone(),
            "vac_target/old.txt".to_string(),
            vac_dir.join("OLD.txt"),
            "vac_target/OLD.txt".to_string(),
        );
        case_only_fail.source = DiskSnapshot::regular(b"stale".to_vec(), None);
        let innocent_child = PlannedWrite::new_write(
            vac_old.join("sibling.txt"),
            "vac_target/old.txt/sibling.txt".to_string(),
            true,
        );
        let case_prop =
            verify_plans_unchanged_on_disk(vec![case_only_fail, innocent_child], &conflicts);
        assert_eq!(case_prop.failures.len(), 1);
        assert_eq!(case_prop.fresh_plans.len(), 1);

        // 4. `check_single_plan_boundary_under_lock` for Rename dest + TOCTOU vacate propagation.
        let (norm_root, canon_root) = anchor_workspace_boundary(root);
        let ro_sub = root.join("ro_dir");
        fs::create_dir_all(&ro_sub).expect("mkdir ro_dir");
        let ro_target = ro_sub.join("locked.txt");
        fs::write(&ro_target, "ro").expect("seed ro");
        let (_, canon_ro) = anchor_workspace_boundary(&ro_sub);

        let outside_dir = TestDir::new("cas-outside");
        let rename_escape = PlannedWrite::new_move_rename(
            ren_src.clone(),
            "ren_src.txt".to_string(),
            MoveDestination::new(
                outside_dir.path().join("escaped.txt"),
                "../escaped.txt".to_string(),
                DiskSnapshot::Absent,
            ),
        );
        let ren_esc_res = verify_plans_boundaries_under_lock(
            vec![rename_escape],
            &LockBoundaryPolicy {
                writable_roots: Some(&[(norm_root.clone(), canon_root.clone())]),
                read_only_dirs: &[],
            },
        );
        assert_eq!(ren_esc_res.failures.len(), 1);

        let rename_into_ro = PlannedWrite::new_move_rename(
            ren_src.clone(),
            "ren_src.txt".to_string(),
            MoveDestination::new(
                ro_sub.join("into_ro.txt"),
                "ro_dir/into_ro.txt".to_string(),
                DiskSnapshot::Absent,
            ),
        );
        let ren_ro_res = verify_plans_boundaries_under_lock(
            vec![rename_into_ro],
            &LockBoundaryPolicy {
                writable_roots: Some(&[(norm_root.clone(), canon_root.clone())]),
                read_only_dirs: &[(ro_sub.clone(), canon_ro.clone())],
            },
        );
        assert_eq!(ren_ro_res.failures.len(), 1);

        let toctou_vac_del =
            PlannedWrite::new_delete(ro_target.clone(), "ro_dir/locked.txt".to_string());
        let mut toctou_vac_recreate =
            PlannedWrite::new_write(ro_target, "ro_dir/locked.txt".to_string(), true);
        toctou_vac_recreate.source = DiskSnapshot::VacatedInBatch;
        let toctou_prop = verify_plans_boundaries_under_lock(
            vec![toctou_vac_del, toctou_vac_recreate],
            &LockBoundaryPolicy {
                writable_roots: Some(&[(norm_root, canon_root)]),
                read_only_dirs: &[(ro_sub, canon_ro)],
            },
        );
        assert_eq!(toctou_prop.failures.len(), 2);
        // Both operations hit the same read-only guard. Atomic diagnostics report it once.
        assert_eq!(toctou_prop.distinct_messages().len(), 1);

        // 5. Hardlink check on Rename (source non-case-only, case-only with hunks, dest overwrite, and allowed pure case-only).
        let hl_src = root.join("hl_src.txt");
        let hl_alias = root.join("hl_alias.txt");
        fs::write(&hl_src, "hardlink-body").expect("seed hl_src");
        fs::hard_link(&hl_src, &hl_alias).expect("hard_link src");
        let hl_dst = root.join("hl_dst.txt");
        let hl_dst_alias = root.join("hl_dst_alias.txt");
        fs::write(&hl_dst, "dst-body").expect("seed hl_dst");
        fs::hard_link(&hl_dst, &hl_dst_alias).expect("hard_link dst");
        let identity = crate::query_file_identity(&hl_src, false)
            .expect("query hardlink source")
            .expect("Windows file ID");
        assert_eq!(identity.n_links, 2);
        assert_eq!(
            crate::query_file_identity(&hl_alias, false).expect("query alias"),
            Some(identity)
        );

        let mut hl_ren = PlannedWrite::new_move_rename(
            hl_src.clone(),
            "hl_src.txt".to_string(),
            MoveDestination::new(
                root.join("hl_moved.txt"),
                "hl_moved.txt".to_string(),
                DiskSnapshot::Absent,
            ),
        );
        hl_ren.source = DiskSnapshot::regular(b"hardlink-body".to_vec(), None);
        assert_eq!(
            verify_plans_unchanged_on_disk(vec![hl_ren], &conflicts)
                .failures
                .len(),
            1
        );

        let mut hl_case_only_plain = PlannedWrite::new_case_rename(
            hl_src,
            "hl_src.txt".to_string(),
            root.join("HL_SRC.txt"),
            "HL_SRC.txt".to_string(),
        );
        hl_case_only_plain.source = DiskSnapshot::regular(b"hardlink-body".to_vec(), None);
        assert_eq!(
            verify_plans_unchanged_on_disk(vec![hl_case_only_plain.clone()], &conflicts)
                .failures
                .len(),
            0
        );

        hl_case_only_plain.hunk_count = 1;
        assert_eq!(
            verify_plans_unchanged_on_disk(vec![hl_case_only_plain], &conflicts)
                .failures
                .len(),
            1
        );

        let mut hl_ren_over_dst = PlannedWrite::new_move_rename(
            ren_src,
            "ren_src.txt".to_string(),
            MoveDestination::new(
                hl_dst,
                "hl_dst.txt".to_string(),
                DiskSnapshot::regular(b"dst-body".to_vec(), None),
            ),
        );
        hl_ren_over_dst.source = DiskSnapshot::regular(b"src".to_vec(), None);
        assert_eq!(
            verify_plans_unchanged_on_disk(vec![hl_ren_over_dst], &conflicts)
                .failures
                .len(),
            1
        );
    }
}
