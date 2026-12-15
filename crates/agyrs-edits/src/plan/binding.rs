//! Content-addressed previews. Replanning keeps permissions and formatter output current.
use crate::types::{DiskSnapshot, PlanOp, PlannedWrite, PreparedBatch, VerifyShell, VerifySpec};
use agyrs_core::rev::sha256_hex;

fn snapshot_id(snapshot: &DiskSnapshot) -> String {
    match snapshot {
        DiskSnapshot::Absent => "absent".into(),
        DiskSnapshot::VacatedInBatch => "vacated".into(),
        DiskSnapshot::RegularFile { bytes, .. } => sha256_hex(bytes),
        DiskSnapshot::Symlink { target } => {
            format!("link:{}", sha256_hex(target.as_os_str().as_encoded_bytes()))
        }
    }
}

// A late verification request must be a single, non-mutating check. Tests, build
// scripts and arbitrary shell expressions can still be bound at preview time.
fn read_only_check(spec: &VerifySpec) -> bool {
    if spec.shell == Some(VerifyShell::Python)
        || spec.cwd.as_deref().is_some_and(|cwd| cwd != ".")
        || spec.foreground_wait_ms.is_some()
        || !spec
            .command
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b' ' | b'-' | b'_' | b'.' | b'/'))
    {
        return false;
    }
    let words: Vec<_> = spec.command.split_ascii_whitespace().collect();
    match words.as_slice() {
        ["git", "diff", "--check"] | ["git", "diff", "--cached" | "--staged", "--check"] => true,
        ["node" | "git" | "rustc" | "cargo" | "python", "--version"] => true,
        ["node", "--check", path] => {
            !path.starts_with(['-', '/']) && !path.split('/').any(|part| part == "..")
        }
        _ => false,
    }
}

pub(crate) fn plan_id(
    batch: &PreparedBatch,
    auto_mark: bool,
    allow_outside_cwd: bool,
    plans: &[PlannedWrite],
    expected: Option<&str>,
) -> Result<String, String> {
    let files = plans
        .iter()
        .map(|plan| {
            let destination = match &plan.op {
                PlanOp::MoveRename(dest) => {
                    Some((dest.restore_path(), snapshot_id(&dest.snapshot)))
                }
                _ => None,
            };
            (
                &plan.write_target_path,
                plan.effective_path(),
                snapshot_id(&plan.source),
                destination,
                sha256_hex(&plan.new_bytes),
                plan.is_no_op,
            )
        })
        .collect::<Vec<_>>();
    let binding = serde_json::to_vec(&(
        "apply-edits-v3",
        &batch.canon_base,
        &batch.checkpoint_root,
        allow_outside_cwd,
        &batch.writable_roots,
        &batch.read_only_dirs,
        &batch.session_id,
        &batch.all_entries,
        batch.format,
        batch.syntax_check,
        batch.strict_rev,
        batch.rollback_on_verify_fail,
        batch.best_effort,
        files,
    ))
    .map_err(|err| format!("Cannot bind plan_id: {err}"))?;
    let writes = sha256_hex(&binding);
    let digest = |mark: bool, verify: Option<&VerifySpec>| {
        let options = verify.map(|spec| (spec, batch.verify_timeout_ms, batch.max_verify_chars));
        serde_json::to_vec(&(&writes, mark, options))
            .map(|bytes| sha256_hex(&bytes))
            .map_err(|err| format!("Cannot bind plan_id: {err}"))
    };
    let verify = batch.verify.as_ref();
    let id = digest(auto_mark, verify)?;
    let Some(expected) = expected else {
        return Ok(id);
    };
    // Only reconstruct possible *earlier* options. A previewed command or mark
    // cannot be removed, and swapping two read-only commands also fails.
    if expected == id
        || (auto_mark && expected == digest(false, verify)?)
        || (verify.is_some_and(read_only_check)
            && (expected == digest(auto_mark, None)?
                || (auto_mark && expected == digest(false, None)?)))
    {
        return Ok(id);
    }
    Err("Stale plan_id: scope, files, options or final bytes changed. Include custom verify commands in dry_run.".into())
}

/// A guarded commit must check even no-op entries and bypass mtime shortcuts.
pub(crate) fn require_byte_cas(plans: &mut [PlannedWrite]) {
    for plan in plans {
        plan.bound_preview = true;
        if let DiskSnapshot::RegularFile { meta, .. } = &mut plan.source {
            *meta = None;
        }
        if let PlanOp::MoveRename(dest) = &mut plan.op
            && let DiskSnapshot::RegularFile { meta, .. } = &mut dest.snapshot
        {
            *meta = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::plan_id;
    use crate::parse::validation::prepare_batch_entries;
    use crate::plan::planner::plan_batch_entries;
    use agyrs_core::ToolRuntimeConfig;
    use serde_json::json;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn plan_id_binds_best_effort_policy() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock after epoch")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "agyrs-plan-best-effort-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&root).expect("create temporary workspace");
        fs::write(root.join("file.txt"), "old\n").expect("seed source");

        let args = json!({"edits":[{"path":"file.txt","target":"old","replacement":"new"}]});
        let batch = prepare_batch_entries(&args, &root, ToolRuntimeConfig::default())
            .expect("prepare batch");
        let (plans, errors) =
            plan_batch_entries(&batch.all_entries, Default::default(), &Default::default());
        assert!(errors.is_empty(), "plan errors: {errors:?}");

        let original_id = plan_id(&batch, false, false, &plans, None).expect("bind original");
        let mut partial_batch = batch;
        partial_batch.best_effort = true;
        let partial_id =
            plan_id(&partial_batch, false, false, &plans, None).expect("bind best-effort policy");
        assert_ne!(original_id, partial_id);

        let _ = fs::remove_dir_all(root);
    }
}
