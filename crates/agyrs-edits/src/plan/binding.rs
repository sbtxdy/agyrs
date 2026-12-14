//! Content-addressed previews. Replanning keeps permissions and formatter output current.
use crate::types::{DiskSnapshot, PlanOp, PlannedWrite, PreparedBatch};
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

pub(crate) fn plan_id(
    batch: &PreparedBatch,
    auto_mark: bool,
    plans: &[PlannedWrite],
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
        "apply-edits-v1",
        &batch.canon_base,
        &batch.checkpoint_root,
        &batch.session_id,
        &batch.all_entries,
        batch.format,
        batch.syntax_check,
        batch.strict_rev,
        batch.rollback_on_verify_fail,
        &batch.verify,
        batch
            .verify
            .as_ref()
            .map(|_| (batch.verify_timeout_ms, batch.max_verify_chars)),
        auto_mark,
        files,
    ))
    .map_err(|err| format!("Cannot bind plan_id: {err}"))?;
    Ok(sha256_hex(&binding))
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
