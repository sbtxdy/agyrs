//! Phase 2 compare-and-swap (CAS) disk snapshot verification and vacate propagation.

use crate::commit::fs_ops::{
    CappedReadError, canonicalize_target_path, find_matching_read_only_dir, is_git_internal_path,
    is_path_within_dir, normalize_path_key, read_file_bytes_capped,
    resolve_windows_short_alias_path,
};
use crate::commit::identity::reject_if_hardlinked;
use crate::lock_diagnostics::{LockConflicts, is_lock_conflict};
use crate::types::{CasMetadata, PlanKind, PlannedWrite};
use agyrs_core::paths::{strip_windows_verbatim_if_short, to_posix_path, to_windows_io_path};
use rayon::prelude::*;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Files modified within this safety window always fall back to a full-byte CAS comparison
/// to catch same-second/coarse-clock same-size concurrent overwrites.
const CAS_MTIME_FAST_WINDOW: Duration = Duration::from_secs(2);

pub(crate) struct LockBoundaryPolicy<'a> {
    pub(crate) writable_roots: Option<&'a [(PathBuf, PathBuf)]>,
    pub(crate) read_only_dirs: &'a [(PathBuf, PathBuf)],
}

pub(crate) struct CasVerificationResult {
    pub(crate) fresh_plans: Vec<PlannedWrite>,
    pub(crate) stale_count: usize,
    pub(crate) errors: Vec<String>,
}

fn format_cas_conflict(rel_path: &str) -> String {
    format!("{rel_path} changed on disk since planning; re-read before retrying")
}

fn verify_regular_file_unchanged(
    path: &Path,
    expected_bytes: &[u8],
    expected_meta: Option<&CasMetadata>,
    now: SystemTime,
) -> io::Result<bool> {
    let lst = fs::symlink_metadata(to_windows_io_path(path).as_ref())?;
    if !lst.is_file() || lst.len() != expected_bytes.len() as u64 {
        return Ok(false);
    }
    let current_modified = lst.modified().ok();
    if let Some(meta) = expected_meta {
        if meta.len != lst.len() || meta.modified != current_modified {
            return Ok(false);
        }
        if let Some(mtime) = current_modified
            && meta
                .captured_at
                .duration_since(mtime)
                .is_ok_and(|age| age >= CAS_MTIME_FAST_WINDOW)
            && now
                .duration_since(mtime)
                .is_ok_and(|age| age >= CAS_MTIME_FAST_WINDOW)
        {
            return Ok(true);
        }
    }
    match read_file_bytes_capped(path, expected_bytes.len() as u64) {
        Ok((cur, _)) => Ok(cur == expected_bytes),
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
    orig_symlink: Option<&Path>,
    existed: bool,
    orig_bytes: Option<&[u8]>,
    orig_meta: Option<&CasMetadata>,
    check_absent: bool,
    now: SystemTime,
) -> io::Result<bool> {
    if let Some(link) = orig_symlink {
        verify_symlink_unchanged(path, link)
    } else if existed && let Some(bytes) = orig_bytes {
        verify_regular_file_unchanged(path, bytes, orig_meta, now)
    } else if check_absent {
        verify_path_absent(path)
    } else {
        Ok(true)
    }
}

fn check_single_plan_cas(
    plan: &PlannedWrite,
    conflicts: &LockConflicts,
    now: SystemTime,
) -> Option<String> {
    if plan.is_no_op {
        return None;
    }

    let path = &plan.write_target_path;
    let source = verify_snapshot_unchanged(
        path,
        plan.original_symlink_target.as_deref(),
        plan.existed,
        plan.original_bytes.as_deref(),
        plan.original_meta.as_ref(),
        plan.kind == PlanKind::Write && !plan.existed && !plan.dest_was_vacated_in_batch,
        now,
    );
    if let Some(error) = describe_cas_mismatch(source, path, &plan.rel_path, conflicts) {
        return Some(error);
    }

    let replaces_source_inode = match plan.kind {
        PlanKind::Write => {
            plan.existed
                && !plan.dest_was_vacated_in_batch
                && plan.original_symlink_target.is_none()
        }
        PlanKind::Rename => {
            (!plan.is_case_only_rename || plan.hunk_count > 0)
                && plan.original_symlink_target.is_none()
        }
        PlanKind::Delete => false,
    };
    if replaces_source_inode
        && let Err(err) = reject_if_hardlinked(path, false, &plan.rel_path, "modify")
    {
        return Some(err);
    }

    if plan.kind == PlanKind::Rename
        && !plan.is_case_only_rename
        && !plan.dest_was_vacated_in_batch
        && let Some(ref dest_path) = plan.rename_target_path
    {
        let label = plan.rename_rel_path.as_deref().unwrap_or(&plan.rel_path);
        let dest = verify_snapshot_unchanged(
            dest_path,
            plan.dest_original_symlink_target.as_deref(),
            plan.dest_existed,
            plan.dest_original_bytes.as_deref(),
            plan.dest_original_meta.as_ref(),
            !plan.dest_existed,
            now,
        );
        if let Some(err) = describe_cas_mismatch(dest, dest_path, label, conflicts) {
            return Some(err);
        }
        if plan.dest_existed
            && plan.dest_original_symlink_target.is_none()
            && let Err(err) = reject_if_hardlinked(dest_path, false, label, "overwrite")
        {
            return Some(err);
        }
    }
    None
}

fn has_failed_vacated_ancestor(
    target: &Path,
    vacator_by_key: &HashMap<String, usize>,
    failed_indices: &HashSet<usize>,
) -> bool {
    let mut cur = target.parent();
    while let Some(dir) = cur {
        if let Some(idx) = vacator_by_key.get(&normalize_path_key(dir))
            && failed_indices.contains(idx)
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
    failed_indices: &HashSet<usize>,
) -> bool {
    let dest_path = if plan.kind == PlanKind::Rename
        && let Some(ref ren_dst) = plan.rename_target_path
    {
        ren_dst.as_path()
    } else {
        plan.write_target_path.as_path()
    };
    if plan.dest_was_vacated_in_batch {
        let dep_key = normalize_path_key(dest_path);
        let matched = vacator_by_key.get(&dep_key).or_else(|| {
            resolve_windows_short_alias_path(dest_path)
                .and_then(|resolved| vacator_by_key.get(&normalize_path_key(&resolved)))
        });
        if matched.is_none_or(|idx| failed_indices.contains(idx)) {
            return true;
        }
    }
    has_failed_vacated_ancestor(dest_path, vacator_by_key, failed_indices)
}

fn propagate_vacate_failures_and_partition<E>(
    plans: Vec<PlannedWrite>,
    vacator_by_key: HashMap<String, usize>,
    mut failed_indices: HashSet<usize>,
    mut error_by_index: HashMap<usize, String>,
    vacate_err: E,
) -> CasVerificationResult
where
    E: Fn(&PlannedWrite) -> String,
{
    loop {
        let mut changed = false;
        for (i, plan) in plans.iter().enumerate() {
            if failed_indices.contains(&i) || plan.is_no_op {
                continue;
            }
            if plan_vacator_failed(plan, &vacator_by_key, &failed_indices) {
                failed_indices.insert(i);
                error_by_index.insert(i, vacate_err(plan));
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    let mut fresh_plans = Vec::with_capacity(plans.len());
    let mut errors = Vec::new();
    let mut seen_errors = HashSet::new();
    let mut stale_count = 0usize;

    for (i, plan) in plans.into_iter().enumerate() {
        if failed_indices.contains(&i) {
            stale_count += 1;
            if let Some(msg) = error_by_index.remove(&i)
                && seen_errors.insert(msg.clone())
            {
                errors.push(msg);
            }
        } else {
            fresh_plans.push(plan);
        }
    }

    CasVerificationResult {
        fresh_plans,
        stale_count,
        errors,
    }
}

fn filter_plans_with_vacate_propagation<F, E>(
    plans: Vec<PlannedWrite>,
    parallel: bool,
    check_plan: F,
    vacate_err: E,
) -> CasVerificationResult
where
    F: Fn(&PlannedWrite) -> Option<String> + Sync,
    E: Fn(&PlannedWrite) -> String,
{
    let mut failed_indices = HashSet::new();
    let mut error_by_index: HashMap<usize, String> = HashMap::new();
    let mut vacator_by_key: HashMap<String, usize> = HashMap::new();

    for (i, plan) in plans.iter().enumerate() {
        if !plan.is_no_op
            && (plan.kind == PlanKind::Delete
                || (plan.kind == PlanKind::Rename && !plan.is_case_only_rename))
        {
            insert_vacator_keys(&mut vacator_by_key, &plan.write_target_path, i);
        }
    }

    let initial_checks: Vec<Option<String>> = if parallel && plans.len() >= 2 {
        plans.par_iter().map(&check_plan).collect()
    } else {
        plans.iter().map(&check_plan).collect()
    };
    for (i, err_opt) in initial_checks.into_iter().enumerate() {
        if let Some(err) = err_opt {
            failed_indices.insert(i);
            error_by_index.insert(i, err);
        }
    }

    propagate_vacate_failures_and_partition(
        plans,
        vacator_by_key,
        failed_indices,
        error_by_index,
        vacate_err,
    )
}

pub(crate) fn verify_plans_unchanged_on_disk(
    plans: Vec<PlannedWrite>,
    conflicts: &LockConflicts,
) -> CasVerificationResult {
    let now = SystemTime::now();
    let parallel = plans.len() >= 2;
    filter_plans_with_vacate_propagation(
        plans,
        parallel,
        |plan| check_single_plan_cas(plan, conflicts, now),
        |plan| format_cas_conflict(&plan.rel_path),
    )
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
    let operates_on_link = plan.kind != PlanKind::Write || plan.replace_symlink_entry;
    let check_real =
        !plan.replace_symlink_entry && (plan.kind == PlanKind::Write || plan.hunk_count > 0);
    (operates_on_link, check_real)
}

fn check_single_plan_boundary_under_lock(
    plan: &PlannedWrite,
    policy: &LockBoundaryPolicy<'_>,
    parent_canon_map: &HashMap<&Path, PathBuf>,
) -> Option<String> {
    if plan.is_no_op {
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
        return Some(err);
    }
    if plan.kind == PlanKind::Rename
        && let Some(ref dest_path) = plan.rename_target_path
    {
        let dest_label = plan.rename_rel_path.as_deref().unwrap_or(&plan.rel_path);
        if let Some(err) = check_target_boundary_under_lock(
            dest_path,
            dest_label,
            true,
            false,
            policy,
            parent_canon_map,
        ) {
            return Some(err);
        }
    }
    None
}

/// Re-verifies workspace confinement, `.git` protection, and `--read-only-dir` boundaries while
/// holding the transaction mutex and file locks, immediately before committing writes to disk.
pub(crate) fn verify_plans_boundaries_under_lock(
    plans: Vec<PlannedWrite>,
    policy: &LockBoundaryPolicy<'_>,
) -> CasVerificationResult {
    let mut unique_parents: Vec<&Path> = Vec::new();
    let mut seen_parents: HashSet<&Path> = HashSet::new();
    for plan in &plans {
        if plan.is_no_op {
            continue;
        }
        if let Some(parent) = plan.write_target_path.parent()
            && parent != plan.write_target_path.as_path()
            && seen_parents.insert(parent)
        {
            unique_parents.push(parent);
        }
        if plan.kind == PlanKind::Rename
            && let Some(ref dest) = plan.rename_target_path
            && let Some(parent) = dest.parent()
            && parent != dest.as_path()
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

    let parallel = plans.len() >= 4;
    let check_plan = |plan: &PlannedWrite| {
        check_single_plan_boundary_under_lock(plan, policy, &parent_canon_map)
    };
    let mut failed_indices = HashSet::new();
    let mut error_by_index: HashMap<usize, String> = HashMap::new();
    let mut vacator_by_key: HashMap<String, usize> = HashMap::new();

    for (i, plan) in plans.iter().enumerate() {
        if !plan.is_no_op
            && (plan.kind == PlanKind::Delete
                || (plan.kind == PlanKind::Rename && !plan.is_case_only_rename))
        {
            insert_vacator_keys(&mut vacator_by_key, &plan.write_target_path, i);
        }
    }

    let initial_checks: Vec<Option<String>> = if parallel {
        plans.par_iter().map(check_plan).collect()
    } else {
        plans.iter().map(check_plan).collect()
    };
    for (i, err_opt) in initial_checks.into_iter().enumerate() {
        if let Some(err) = err_opt {
            failed_indices.insert(i);
            error_by_index.insert(i, err);
        }
    }

    drop(parent_canon_map);
    drop(unique_parents);
    drop(seen_parents);

    propagate_vacate_failures_and_partition(
        plans,
        vacator_by_key,
        failed_indices,
        error_by_index,
        |plan| {
            format!(
                "{}: aborted because preceding vacate operation failed TOCTOU boundary check",
                plan.rel_path
            )
        },
    )
}

#[cfg(test)]
mod tests {
    use super::plan_boundary_check_flags;
    use crate::types::{PlanKind, PlannedWrite};
    use std::path::PathBuf;

    #[test]
    fn boundary_check_flags_do_not_check_real_target_when_replacing_symlink_entry() {
        let mut create_overwrite = PlannedWrite::new(
            PlanKind::Write,
            PathBuf::from("link.txt"),
            "link.txt".to_string(),
        );
        create_overwrite.hunk_count = 1;
        create_overwrite.replace_symlink_entry = true;
        assert_eq!(plan_boundary_check_flags(&create_overwrite), (true, false));

        let mut hunk_edit = PlannedWrite::new(
            PlanKind::Write,
            PathBuf::from("link.txt"),
            "link.txt".to_string(),
        );
        hunk_edit.hunk_count = 1;
        assert_eq!(plan_boundary_check_flags(&hunk_edit), (false, true));

        let delete_link = PlannedWrite::new(
            PlanKind::Delete,
            PathBuf::from("link.txt"),
            "link.txt".to_string(),
        );
        assert_eq!(plan_boundary_check_flags(&delete_link), (true, false));

        let rename_only = PlannedWrite::new(
            PlanKind::Rename,
            PathBuf::from("link.txt"),
            "link.txt".to_string(),
        );
        assert_eq!(plan_boundary_check_flags(&rename_only), (true, false));

        let mut rename_with_hunks = PlannedWrite::new(
            PlanKind::Rename,
            PathBuf::from("link.txt"),
            "link.txt".to_string(),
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
        let mut ok_plan = PlannedWrite::new(
            PlanKind::Write,
            alias_ws.join("ok.txt"),
            "ok.txt".to_string(),
        );
        ok_plan.hunk_count = 1;
        let ok_res = verify_plans_boundaries_under_lock(
            vec![ok_plan],
            &LockBoundaryPolicy {
                writable_roots: Some(&[(norm_ws.clone(), canon_ws.clone())]),
                read_only_dirs: &[],
            },
        );
        assert_eq!(ok_res.stale_count, 0, "errors={:?}", ok_res.errors);

        let escape_dir = real_ws.join("escape_dir");
        create_dir_alias(&real_other, &escape_dir);
        fs::write(real_other.join("secret.txt"), "secret").expect("seed secret");
        let mut escape_plan = PlannedWrite::new(
            PlanKind::Write,
            alias_ws.join("escape_dir").join("secret.txt"),
            "escape_dir/secret.txt".to_string(),
        );
        escape_plan.hunk_count = 1;
        let escape_res = verify_plans_boundaries_under_lock(
            vec![escape_plan],
            &LockBoundaryPolicy {
                writable_roots: Some(&[(norm_ws, canon_ws), (norm_other, canon_other)]),
                read_only_dirs: &[],
            },
        );
        assert_eq!(escape_res.stale_count, 1);
        assert!(
            escape_res.errors[0].contains("TOCTOU boundary guard"),
            "unexpected errors: {:?}",
            escape_res.errors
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
        let mut ok_plan = PlannedWrite::new(
            PlanKind::Write,
            alias_ws.join("ok.txt"),
            "ok.txt".to_string(),
        );
        ok_plan.hunk_count = 1;
        let ok_res = verify_plans_boundaries_under_lock(
            vec![ok_plan],
            &LockBoundaryPolicy {
                writable_roots: Some(&[(norm_ws.clone(), canon_ws.clone())]),
                read_only_dirs: &[],
            },
        );
        assert_eq!(ok_res.stale_count, 0, "errors={:?}", ok_res.errors);

        let escape_dir = real_ws.join("escape_dir");
        create_dir_alias(&real_other, &escape_dir);
        fs::write(real_other.join("secret.txt"), "secret").expect("seed secret");
        let mut escape_plan = PlannedWrite::new(
            PlanKind::Write,
            alias_ws.join("escape_dir").join("secret.txt"),
            "escape_dir/secret.txt".to_string(),
        );
        escape_plan.hunk_count = 1;
        let escape_res = verify_plans_boundaries_under_lock(
            vec![escape_plan],
            &LockBoundaryPolicy {
                writable_roots: Some(&[(norm_ws, canon_ws), (norm_other, canon_other)]),
                read_only_dirs: &[],
            },
        );
        assert_eq!(escape_res.stale_count, 1);
        assert!(
            escape_res.errors[0].contains("TOCTOU boundary guard"),
            "unexpected errors: {:?}",
            escape_res.errors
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

        let mut create_race = PlannedWrite::new(
            PlanKind::Write,
            existing_file.clone(),
            "already.txt".to_string(),
        );
        create_race.existed = false;
        let create_res = verify_plans_unchanged_on_disk(vec![create_race], &conflicts);
        assert_eq!(create_res.stale_count, 1);

        let ren_src = root.join("ren_src.txt");
        fs::write(&ren_src, "src").expect("seed ren_src");
        let mut rename_dest_race =
            PlannedWrite::new(PlanKind::Rename, ren_src.clone(), "ren_src.txt".to_string());
        rename_dest_race.original_bytes = Some(b"src".to_vec());
        rename_dest_race.rename_target_path = Some(existing_file.clone());
        rename_dest_race.rename_rel_path = Some("already.txt".to_string());
        rename_dest_race.dest_existed = false;
        let ren_dest_res = verify_plans_unchanged_on_disk(vec![rename_dest_race], &conflicts);
        assert_eq!(ren_dest_res.stale_count, 1);

        let mut delete_absent = PlannedWrite::new(
            PlanKind::Delete,
            absent_file.clone(),
            "never.txt".to_string(),
        );
        delete_absent.existed = false;
        assert_eq!(
            verify_plans_unchanged_on_disk(vec![delete_absent], &conflicts).stale_count,
            0
        );

        // 2. `verify_symlink_unchanged`: plan expecting symlink must fail when disk entry is regular file.
        let mut link_expectation = PlannedWrite::new(
            PlanKind::Write,
            existing_file.clone(),
            "already.txt".to_string(),
        );
        link_expectation.original_symlink_target = Some(PathBuf::from("other_target"));
        let link_res = verify_plans_unchanged_on_disk(vec![link_expectation], &conflicts);
        assert_eq!(link_res.stale_count, 1);

        // 3. `plan_vacator_failed` + `has_failed_vacated_ancestor` propagation (CAS and TOCTOU).
        let vac_dir = root.join("vac_target");
        fs::create_dir_all(&vac_dir).expect("mkdir vac_dir");
        let vac_old = vac_dir.join("old.txt");
        fs::write(&vac_old, "old-disk").expect("seed vac_old");

        let mut vac_delete = PlannedWrite::new(
            PlanKind::Delete,
            vac_old.clone(),
            "vac_target/old.txt".to_string(),
        );
        vac_delete.original_bytes = Some(b"stale-expectation".to_vec());
        let mut vacated_recreate = PlannedWrite::new(
            PlanKind::Write,
            vac_old.clone(),
            "vac_target/old.txt".to_string(),
        );
        vacated_recreate.existed = false;
        vacated_recreate.dest_was_vacated_in_batch = true;
        let mut child_under_vac = PlannedWrite::new(
            PlanKind::Write,
            vac_old.join("child.txt"),
            "vac_target/old.txt/child.txt".to_string(),
        );
        child_under_vac.existed = false;

        let cas_prop = verify_plans_unchanged_on_disk(
            vec![
                vac_delete.clone(),
                vacated_recreate.clone(),
                child_under_vac.clone(),
            ],
            &conflicts,
        );
        assert_eq!(cas_prop.stale_count, 3);
        assert!(cas_prop.fresh_plans.is_empty());

        // Control: when vacator matches disk, neither dependent is falsely marked stale.
        vac_delete.original_bytes = Some(b"old-disk".to_vec());
        let cas_ok = verify_plans_unchanged_on_disk(
            vec![
                vac_delete.clone(),
                vacated_recreate.clone(),
                child_under_vac.clone(),
            ],
            &conflicts,
        );
        assert_eq!(cas_ok.stale_count, 0, "errors={:?}", cas_ok.errors);
        assert_eq!(cas_ok.fresh_plans.len(), 3);

        // Rename vacator propagates to rename-into-vacated destination; case-only rename does NOT vacate.
        let mut vac_rename = PlannedWrite::new(
            PlanKind::Rename,
            vac_old.clone(),
            "vac_target/old.txt".to_string(),
        );
        vac_rename.original_bytes = Some(b"stale".to_vec());
        vac_rename.rename_target_path = Some(root.join("vac_moved.txt"));
        vac_rename.rename_rel_path = Some("vac_moved.txt".to_string());
        let mut ren_into_vac =
            PlannedWrite::new(PlanKind::Rename, ren_src.clone(), "ren_src.txt".to_string());
        ren_into_vac.original_bytes = Some(b"src".to_vec());
        ren_into_vac.rename_target_path = Some(vac_old.clone());
        ren_into_vac.rename_rel_path = Some("vac_target/old.txt".to_string());
        ren_into_vac.dest_was_vacated_in_batch = true;
        let ren_prop = verify_plans_unchanged_on_disk(vec![vac_rename, ren_into_vac], &conflicts);
        assert_eq!(ren_prop.stale_count, 2);

        let mut case_only_fail = PlannedWrite::new(
            PlanKind::Rename,
            vac_old.clone(),
            "vac_target/old.txt".to_string(),
        );
        case_only_fail.is_case_only_rename = true;
        case_only_fail.original_bytes = Some(b"stale".to_vec());
        case_only_fail.rename_target_path = Some(vac_dir.join("OLD.txt"));
        let mut innocent_child = PlannedWrite::new(
            PlanKind::Write,
            vac_old.join("sibling.txt"),
            "vac_target/old.txt/sibling.txt".to_string(),
        );
        innocent_child.existed = false;
        let case_prop =
            verify_plans_unchanged_on_disk(vec![case_only_fail, innocent_child], &conflicts);
        assert_eq!(case_prop.stale_count, 1);
        assert_eq!(case_prop.fresh_plans.len(), 1);

        // 4. `check_single_plan_boundary_under_lock` for Rename dest + TOCTOU vacate propagation.
        let (norm_root, canon_root) = anchor_workspace_boundary(root);
        let ro_sub = root.join("ro_dir");
        fs::create_dir_all(&ro_sub).expect("mkdir ro_dir");
        let ro_target = ro_sub.join("locked.txt");
        fs::write(&ro_target, "ro").expect("seed ro");
        let (_, canon_ro) = anchor_workspace_boundary(&ro_sub);

        let outside_dir = TestDir::new("cas-outside");
        let mut rename_escape =
            PlannedWrite::new(PlanKind::Rename, ren_src.clone(), "ren_src.txt".to_string());
        rename_escape.rename_target_path = Some(outside_dir.path().join("escaped.txt"));
        rename_escape.rename_rel_path = Some("../escaped.txt".to_string());
        let ren_esc_res = verify_plans_boundaries_under_lock(
            vec![rename_escape],
            &LockBoundaryPolicy {
                writable_roots: Some(&[(norm_root.clone(), canon_root.clone())]),
                read_only_dirs: &[],
            },
        );
        assert_eq!(ren_esc_res.stale_count, 1);

        let mut rename_into_ro =
            PlannedWrite::new(PlanKind::Rename, ren_src.clone(), "ren_src.txt".to_string());
        rename_into_ro.rename_target_path = Some(ro_sub.join("into_ro.txt"));
        rename_into_ro.rename_rel_path = Some("ro_dir/into_ro.txt".to_string());
        let ren_ro_res = verify_plans_boundaries_under_lock(
            vec![rename_into_ro],
            &LockBoundaryPolicy {
                writable_roots: Some(&[(norm_root.clone(), canon_root.clone())]),
                read_only_dirs: &[(ro_sub.clone(), canon_ro.clone())],
            },
        );
        assert_eq!(ren_ro_res.stale_count, 1);

        let toctou_vac_del = PlannedWrite::new(
            PlanKind::Delete,
            ro_target.clone(),
            "ro_dir/locked.txt".to_string(),
        );
        let mut toctou_vac_recreate = PlannedWrite::new(
            PlanKind::Write,
            ro_target.clone(),
            "ro_dir/locked.txt".to_string(),
        );
        toctou_vac_recreate.existed = false;
        toctou_vac_recreate.dest_was_vacated_in_batch = true;
        let toctou_prop = verify_plans_boundaries_under_lock(
            vec![toctou_vac_del, toctou_vac_recreate],
            &LockBoundaryPolicy {
                writable_roots: Some(&[(norm_root, canon_root)]),
                read_only_dirs: &[(ro_sub, canon_ro)],
            },
        );
        assert_eq!(toctou_prop.stale_count, 2);

        // 5. Hardlink check on Rename (source non-case-only, case-only with hunks, dest overwrite, and allowed pure case-only).
        use crate::commit::fs_ops::{
            FileIdentity, PlatformFsBackend, register_platform_fs_backend,
        };
        use parking_lot::Mutex;
        use std::path::Path;

        static SIMULATED_HARDLINKS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
        struct TestHardlinkBackend;
        impl PlatformFsBackend for TestHardlinkBackend {
            fn atomic_replace(&self, src: &Path, dst: &Path) -> io::Result<()> {
                fs::rename(src, dst)
            }
            fn file_identity(
                &self,
                path: &Path,
                _follow_symlinks: bool,
            ) -> io::Result<FileIdentity> {
                if SIMULATED_HARDLINKS.lock().iter().any(|p| p == path) {
                    Ok(FileIdentity {
                        device_id: 1,
                        file_id: 77,
                        n_links: 2,
                    })
                } else {
                    Err(io::Error::new(io::ErrorKind::Unsupported, "test"))
                }
            }
        }
        register_platform_fs_backend(TestHardlinkBackend);

        let hl_src = root.join("hl_src.txt");
        let hl_alias = root.join("hl_alias.txt");
        fs::write(&hl_src, "hardlink-body").expect("seed hl_src");
        fs::hard_link(&hl_src, &hl_alias).expect("hard_link src");
        let hl_dst = root.join("hl_dst.txt");
        let hl_dst_alias = root.join("hl_dst_alias.txt");
        fs::write(&hl_dst, "dst-body").expect("seed hl_dst");
        fs::hard_link(&hl_dst, &hl_dst_alias).expect("hard_link dst");
        {
            let mut guard = SIMULATED_HARDLINKS.lock();
            guard.push(hl_src.clone());
            guard.push(hl_dst.clone());
        }

        let mut hl_ren =
            PlannedWrite::new(PlanKind::Rename, hl_src.clone(), "hl_src.txt".to_string());
        hl_ren.original_bytes = Some(b"hardlink-body".to_vec());
        hl_ren.rename_target_path = Some(root.join("hl_moved.txt"));
        hl_ren.rename_rel_path = Some("hl_moved.txt".to_string());
        assert_eq!(
            verify_plans_unchanged_on_disk(vec![hl_ren], &conflicts).stale_count,
            1
        );

        let mut hl_case_only_plain =
            PlannedWrite::new(PlanKind::Rename, hl_src.clone(), "hl_src.txt".to_string());
        hl_case_only_plain.is_case_only_rename = true;
        hl_case_only_plain.original_bytes = Some(b"hardlink-body".to_vec());
        hl_case_only_plain.rename_target_path = Some(root.join("HL_SRC.txt"));
        assert_eq!(
            verify_plans_unchanged_on_disk(vec![hl_case_only_plain.clone()], &conflicts)
                .stale_count,
            0
        );

        hl_case_only_plain.hunk_count = 1;
        assert_eq!(
            verify_plans_unchanged_on_disk(vec![hl_case_only_plain], &conflicts).stale_count,
            1
        );

        let mut hl_ren_over_dst =
            PlannedWrite::new(PlanKind::Rename, ren_src, "ren_src.txt".to_string());
        hl_ren_over_dst.original_bytes = Some(b"src".to_vec());
        hl_ren_over_dst.rename_target_path = Some(hl_dst);
        hl_ren_over_dst.rename_rel_path = Some("hl_dst.txt".to_string());
        hl_ren_over_dst.dest_existed = true;
        hl_ren_over_dst.dest_original_bytes = Some(b"dst-body".to_vec());
        assert_eq!(
            verify_plans_unchanged_on_disk(vec![hl_ren_over_dst], &conflicts).stale_count,
            1
        );
        SIMULATED_HARDLINKS.lock().clear();
    }
}
