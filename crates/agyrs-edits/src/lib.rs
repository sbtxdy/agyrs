//! Atomic CAS multi-file `apply_edits` engine with rollback and inline verify.

mod commit;
mod journal;
pub use journal::delta as verify_delta;
#[cfg(test)]
pub(crate) use journal::has_active_checkpoints;
#[cfg(test)]
pub(crate) use journal::has_ephemeral_checkpoints;
#[cfg(test)]
pub(crate) use journal::run_checkpoint_with_evidence;
pub use journal::{
    CheckpointEvidence, ExternalBeforeSnapshot, JournalEvent, JournalSource, ReadJournal,
    capture_external_before_blob, check_read_only_path, close_checkpoint_session,
    commit_external_after_snapshot, commit_external_batch, external_batch_transaction,
    read_checkpoint_evidence, register_workspace_session, resolve_session_id, run_checkpoint,
    run_checkpoint_with_evidence_and_mutation, run_checkpoint_with_services_and_mutation,
    sweep_orphan_tx_dirs,
};
mod lock_diagnostics;
mod parse;
mod plan;
mod preverify;
mod preview_cache;
pub use preverify::{
    MAX_PREVERIFY_FILES, PREVERIFY_KEYS, RESIDENT_EDIT_KEYS, cached_candidate_base,
};
pub use preview_cache::cached_base as cached_preview_base;
mod render;
mod services;
mod transaction_runner;
mod types;

#[cfg(test)]
mod tests;

use crate::render::format::CommittedRevisions;
use crate::render::inline_verify::with_log_reference;
use crate::types::{VerifyStatus, with_edit_state};
use agyrs_core::budget::clamp_output_to_bytes;
use agyrs_core::{AstAnalyzer, ToolOutput, ToolRuntimeConfig};
#[cfg(test)]
pub(crate) use commit::MutationNotice;
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;
#[cfg(test)]
pub(crate) use transaction_runner::handle_commit_write_error;

pub use crate::commit::fs_ops::{
    ENV_READ_ONLY_DIRS, ENV_WRITABLE_DIRS, FileIdentity, collect_read_only_dir_boundaries,
    is_outside_cwd_write_allowed, query_file_identity, set_process_read_only_dirs,
    set_process_writable_dirs,
};
pub use crate::journal::CHECKPOINT_KEYS;
pub use crate::parse::diagnostics::{
    AST_EDIT_KEYS, EDIT_ENTRY_KEYS, HUNK_KEYS, TOP_LEVEL_KEYS, VERIFY_SPEC_KEYS,
};
pub use crate::parse::validation::parse_apply_edits_from_json;
pub use crate::services::{
    EditServices, LockDiagnostics, LockOwner, VerifyLogHandle, VerifyRequest, VerifyResult,
    VerifyRunner, WorkspaceSessions, check_execution_permission, check_verify_handoff,
    environment_session_id,
};
pub use crate::types::{
    ApplyEditsRequest, AstEdit, EditEffects, EditHunk, FileEditInput, InsertMode,
    MAX_EDITS_PER_CALL, MutationSet, RollbackState, SymbolEditKind, SymbolEditOp, SyntaxCheckMode,
    VerifyShell, VerifySpec, without_edits,
};

pub async fn run_apply_edits(
    args: Value,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
) -> ToolOutput {
    run_apply_edits_with_provider(args, base_cwd, config, None).await
}

pub async fn run_apply_edits_with_provider(
    args: Value,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    ast_analyzer: Option<Arc<dyn AstAnalyzer>>,
) -> ToolOutput {
    run_apply_edits_with_services(
        args,
        base_cwd,
        config,
        ast_analyzer,
        EditServices::default(),
    )
    .await
}

/// A borrowed request exposes the resolved edit list to post-commit observers.
/// A resident dry run may consume the list to cache the preview.
pub async fn run_apply_edits_with_services_and_mutation(
    mut args: impl std::borrow::BorrowMut<Value>,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    ast_analyzer: Option<Arc<dyn AstAnalyzer>>,
    mut services: EditServices<'_>,
) -> (ToolOutput, MutationSet) {
    let args = args.borrow_mut();
    services
        .entered_at
        .get_or_insert_with(std::time::Instant::now);
    // Route by field presence before parsing ordinary edits. Even null or
    // malformed candidate requests must never fall through to a direct write.
    if RESIDENT_EDIT_KEYS
        .iter()
        .any(|key| args.get(*key).is_some())
    {
        let (request, state) = match preverify::open(args, base_cwd, config, services) {
            Ok(parsed) => parsed,
            Err(out) => {
                return (
                    without_edits(clamp_output_to_bytes(out, config.inline_max_bytes), false),
                    MutationSet::default(),
                );
            }
        };
        return run_apply_edits_request_inner(
            request,
            base_cwd,
            config,
            ast_analyzer,
            false,
            services,
            TransactionProgress {
                preverify: Some(state),
                ..Default::default()
            },
        )
        .await;
    }
    let verify_present = args.get("verify").is_some_and(|value| !value.is_null())
        || args.get("verify_cwd").is_some_and(|value| !value.is_null());
    let format_requested = args.get("format").and_then(Value::as_bool) == Some(true);
    if let Some(out) = check_execution_permission(
        services.command_execution_allowed,
        args.get("dry_run").and_then(Value::as_bool) == Some(true),
        verify_present,
        format_requested,
    ) {
        return (
            clamp_output_to_bytes(out, config.inline_max_bytes),
            MutationSet::default(),
        );
    }
    if config.workspace_engine.is_some()
        && let Err(message) = preview_cache::restore(args, base_cwd, services)
    {
        return (
            without_edits(
                clamp_output_to_bytes(ToolOutput::err(message), config.inline_max_bytes),
                verify_present,
            ),
            MutationSet::default(),
        );
    }
    let request = match parse_apply_edits_from_json(args, config.inline_max_bytes) {
        Ok(req) => req,
        Err(err_output) => {
            return (
                without_edits(
                    clamp_output_to_bytes(err_output, config.inline_max_bytes),
                    verify_present,
                ),
                MutationSet::default(),
            );
        }
    };
    let preview_edits =
        (config.workspace_engine.is_some() && request.dry_run && !request.best_effort)
            .then(|| args["edits"].take());
    run_apply_edits_request_inner(
        request,
        base_cwd,
        config,
        ast_analyzer,
        is_outside_cwd_write_allowed(),
        services,
        TransactionProgress {
            preview_edits,
            ..Default::default()
        },
    )
    .await
}

pub async fn run_apply_edits_with_services(
    args: impl std::borrow::BorrowMut<Value>,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    ast_analyzer: Option<Arc<dyn AstAnalyzer>>,
    services: EditServices<'_>,
) -> ToolOutput {
    run_apply_edits_with_services_and_mutation(args, base_cwd, config, ast_analyzer, services)
        .await
        .0
}

#[cfg(test)]
pub(crate) async fn run_apply_edits_request(
    request: ApplyEditsRequest,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    ast_analyzer: Option<Arc<dyn AstAnalyzer>>,
) -> ToolOutput {
    run_apply_edits_request_with_services(
        request,
        base_cwd,
        config,
        ast_analyzer,
        EditServices::default(),
    )
    .await
}

#[cfg(test)]
pub(crate) async fn run_apply_edits_request_with_services(
    request: ApplyEditsRequest,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    ast_analyzer: Option<Arc<dyn AstAnalyzer>>,
    services: EditServices<'_>,
) -> ToolOutput {
    run_apply_edits_request_with_services_and_mutation(
        request,
        base_cwd,
        config,
        ast_analyzer,
        services,
    )
    .await
    .0
}

pub async fn run_apply_edits_request_with_services_and_mutation(
    request: ApplyEditsRequest,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    ast_analyzer: Option<Arc<dyn AstAnalyzer>>,
    services: EditServices<'_>,
) -> (ToolOutput, MutationSet) {
    run_apply_edits_request_inner(
        request,
        base_cwd,
        config,
        ast_analyzer,
        is_outside_cwd_write_allowed(),
        services,
        TransactionProgress::default(),
    )
    .await
}

#[cfg(test)]
pub(crate) async fn run_apply_edits_request_with_read_only_dirs(
    request: ApplyEditsRequest,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    ast_analyzer: Option<Arc<dyn AstAnalyzer>>,
    extra_read_only_dirs: &[std::path::PathBuf],
) -> ToolOutput {
    run_apply_edits_request_with_services(
        request,
        base_cwd,
        config,
        ast_analyzer,
        EditServices {
            extra_read_only_dirs,
            ..Default::default()
        },
    )
    .await
}

#[cfg(test)]
pub(crate) async fn run_apply_edits_with_outside_cwd(
    args: Value,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    allow_outside_cwd: bool,
) -> ToolOutput {
    let request = match parse_apply_edits_from_json(&args, config.inline_max_bytes) {
        Ok(req) => req,
        Err(err_output) => {
            return with_edit_state(
                clamp_output_to_bytes(err_output, config.inline_max_bytes),
                EditEffects::None,
                VerifyStatus::NotRun,
            );
        }
    };
    run_apply_edits_request_inner(
        request,
        base_cwd,
        config,
        None,
        allow_outside_cwd,
        EditServices::default(),
        TransactionProgress::default(),
    )
    .await
    .0
}

#[derive(Default)]
struct TransactionProgress {
    preverify: Option<Box<preverify::State>>,
    conflicts: lock_diagnostics::LockConflicts,
    plan_id: Option<String>,
    preview_edits: Option<Value>,
    cached: bool,
    syntax: Option<&'static str>,
    revisions: CommittedRevisions,
    applied_indices: Vec<usize>,
    verify_log: Option<(VerifyResult, bool)>,
    mutation_set: MutationSet,
}

async fn run_apply_edits_request_inner(
    request: ApplyEditsRequest,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    ast_analyzer: Option<Arc<dyn AstAnalyzer>>,
    allow_outside_cwd: bool,
    services: EditServices<'_>,
    mut progress: TransactionProgress,
) -> (ToolOutput, MutationSet) {
    if let Some(out) = check_execution_permission(
        services.command_execution_allowed,
        request.dry_run && !request.preview_format,
        request.verify.is_some(),
        request.format,
    ) {
        return (
            clamp_output_to_bytes(out, config.inline_max_bytes),
            MutationSet::default(),
        );
    }
    let requested_verify = request.verify.is_some();
    if !request.dry_run
        && services.verify_runner.is_none()
        && request
            .verify
            .as_ref()
            .is_some_and(|spec| spec.shell.is_some())
    {
        return (
            with_edit_state(
                ToolOutput::err(format!(
                    "verify_shell requires a host interpreter service {}",
                    EditEffects::None.text_tag()
                )),
                EditEffects::None,
                VerifyStatus::Skipped,
            ),
            MutationSet::default(),
        );
    }
    if let Some(out) = check_verify_handoff(
        request.verify.as_ref(),
        request.dry_run,
        services
            .verify_runner
            .is_some_and(VerifyRunner::can_handoff),
    ) {
        return (out, MutationSet::default());
    }
    let dry_run = request.dry_run;
    let committing_preview = request.plan_id.is_some();
    let out = transaction_runner::run_transaction(
        request,
        base_cwd,
        config,
        ast_analyzer,
        allow_outside_cwd,
        services,
        &mut progress,
    )
    .await;
    let mut out = if out
        .structured_content
        .as_ref()
        .and_then(|v| v.get("effects"))
        .is_none()
    {
        without_edits(out, requested_verify)
    } else {
        out
    };
    let data = out.structured_content.get_or_insert_default();
    if let Some(syntax) = progress.syntax {
        data["syntax"] = syntax.into();
    }
    if dry_run && !out.is_error {
        data["write"] = "preview".into();
        if let Some(plan_id) = progress.plan_id {
            data["plan_id"] = plan_id.into();
            if progress.cached {
                data["edits_cached"] = true.into();
            }
        }
    } else if matches!(data["effects"].as_str(), Some("applied" | "partial")) {
        progress.revisions.attach(data);
        if !progress.applied_indices.is_empty() {
            data["applied_edit_indices"] = progress.applied_indices.into();
        }
    }
    if committing_preview && out.is_error && data["effects"] == "none" {
        out.text
            .push_str("\nObtain a fresh plan_id with dry_run before retrying.");
        out = clamp_output_to_bytes(out, config.inline_max_bytes);
    }
    let out = progress
        .conflicts
        .annotate(out, services.lock_diagnostics, config.inline_max_bytes)
        .await;
    let out = if let Some(state) = progress.preverify {
        state.finish(out, dry_run, services, config.inline_max_bytes)
    } else {
        out
    };
    let out = render::format::fit_edit_receipt(out, config.inline_max_bytes);
    let out = if let Some((result, clipped)) = progress.verify_log {
        with_log_reference(out, result, clipped, config.inline_max_bytes)
    } else {
        out
    };
    (out, progress.mutation_set)
}
