//! Atomic CAS multi-file `apply_edits` engine with rollback and inline verify.

mod commit;
mod journal;
pub use journal::delta as verify_delta;
#[cfg(test)]
pub(crate) use journal::has_active_checkpoints;
pub use journal::{
    CheckpointEvidence, ExternalBeforeSnapshot, JournalEvent, JournalSource, ReadJournal,
    capture_external_before_blob, check_read_only_path, close_checkpoint_session,
    commit_external_after_snapshot, commit_external_batch, external_batch_transaction,
    has_ephemeral_checkpoints, read_checkpoint_evidence, register_workspace_session,
    resolve_session_id, run_checkpoint, run_checkpoint_with_evidence, run_checkpoint_with_services,
    sweep_orphan_tx_dirs,
};
mod lock_diagnostics;
mod parse;
mod plan;
mod preview_cache;
pub use preview_cache::cached_base as cached_preview_base;
mod render;
mod services;
mod types;

#[cfg(test)]
mod tests;

use crate::commit::MutationNotice;
use crate::commit::cas::{
    CasVerificationResult, LockBoundaryPolicy, verify_plans_boundaries_under_lock,
    verify_plans_unchanged_on_disk_cancellable,
};
use crate::commit::file_lock::{
    LockAcquireError, acquire_commit, acquire_for_plans_cancellable, dispatch_commit,
};
use crate::commit::transaction::{CommitReceipt, commit_planned_writes_cancellable};
use crate::parse::validation::prepare_request_batch;
use crate::plan::planner::plan_batch_entries;
use crate::plan::sig_impact::{collect_exported_sig_deltas, prefetch_cached_old_symbols};
use crate::plan::syntax_check::{retain_warnings_for_plans, run_syntax_preflight};
use crate::render::diff::build_plans_diff_section;
use crate::render::format::{
    CommittedRevisions, PartialResultParams, format_abort_result,
    format_best_effort_partial_result, format_error_bullets_within_bytes,
    format_plan_summary_lines, format_write_failure_text,
};
use crate::render::inline_verify::{InlineVerifyContext, run_inline_verify, with_log_reference};
use crate::render::{
    SuccessFormatParams, format_success_without_verify, render_cleanup_warnings_budgeted,
    render_syntax_warnings_budgeted,
};
use crate::types::{EditEffects, VerifyStatus, with_edit_state};
use agyrs_core::budget::clamp_output_to_bytes;
use agyrs_core::{AstAnalyzer, ToolOutput, ToolRuntimeConfig};
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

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
    ApplyEditsRequest, AstEdit, EditHunk, FileEditInput, InsertMode, MAX_EDITS_PER_CALL,
    SymbolEditKind, SymbolEditOp, SyntaxCheckMode, VerifyShell, VerifySpec, without_edits,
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
pub async fn run_apply_edits_with_services(
    mut args: impl std::borrow::BorrowMut<Value>,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    ast_analyzer: Option<Arc<dyn AstAnalyzer>>,
    mut services: EditServices<'_>,
) -> ToolOutput {
    let args = args.borrow_mut();
    services
        .entered_at
        .get_or_insert_with(std::time::Instant::now);
    let verify_present = args.get("verify").is_some_and(|value| !value.is_null())
        || args.get("verify_cwd").is_some_and(|value| !value.is_null());
    let format_requested = args.get("format").and_then(Value::as_bool) == Some(true);
    if let Some(out) = check_execution_permission(
        services.command_execution_allowed,
        args.get("dry_run").and_then(Value::as_bool) == Some(true),
        verify_present,
        format_requested,
    ) {
        return clamp_output_to_bytes(out, config.inline_max_bytes);
    }
    if config.workspace_engine.is_some()
        && let Err(message) = preview_cache::restore(args, base_cwd, services)
    {
        return without_edits(
            clamp_output_to_bytes(ToolOutput::err(message), config.inline_max_bytes),
            verify_present,
        );
    }
    let request = match parse_apply_edits_from_json(args, config.inline_max_bytes) {
        Ok(req) => req,
        Err(err_output) => {
            return without_edits(
                clamp_output_to_bytes(err_output, config.inline_max_bytes),
                verify_present,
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
        preview_edits,
    )
    .await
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

pub async fn run_apply_edits_request_with_services(
    request: ApplyEditsRequest,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    ast_analyzer: Option<Arc<dyn AstAnalyzer>>,
    services: EditServices<'_>,
) -> ToolOutput {
    run_apply_edits_request_inner(
        request,
        base_cwd,
        config,
        ast_analyzer,
        is_outside_cwd_write_allowed(),
        services,
        None,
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
        None,
    )
    .await
}

#[derive(Default)]
struct TransactionProgress {
    conflicts: lock_diagnostics::LockConflicts,
    plan_id: Option<String>,
    preview_edits: Option<Value>,
    cached: bool,
    syntax: Option<&'static str>,
    revisions: CommittedRevisions,
    verify_log: Option<(VerifyResult, bool)>,
}

async fn run_apply_edits_request_inner(
    request: ApplyEditsRequest,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    ast_analyzer: Option<Arc<dyn AstAnalyzer>>,
    allow_outside_cwd: bool,
    services: EditServices<'_>,
    preview_edits: Option<Value>,
) -> ToolOutput {
    if let Some(out) = check_execution_permission(
        services.command_execution_allowed,
        request.dry_run && !request.preview_format,
        request.verify.is_some(),
        request.format,
    ) {
        return clamp_output_to_bytes(out, config.inline_max_bytes);
    }
    let requested_verify = request.verify.is_some();
    if !request.dry_run
        && services.verify_runner.is_none()
        && request
            .verify
            .as_ref()
            .is_some_and(|spec| spec.shell.is_some())
    {
        return with_edit_state(
            ToolOutput::err(format!(
                "verify_shell requires a host interpreter service {}",
                EditEffects::None.text_tag()
            )),
            EditEffects::None,
            VerifyStatus::Skipped,
        );
    }
    if let Some(out) = check_verify_handoff(
        request.verify.as_ref(),
        request.dry_run,
        services
            .verify_runner
            .is_some_and(VerifyRunner::can_handoff),
    ) {
        return out;
    }
    let dry_run = request.dry_run;
    let committing_preview = request.plan_id.is_some();
    let mut progress = TransactionProgress {
        preview_edits,
        ..Default::default()
    };
    let out = run_transaction(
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
    if dry_run && (!out.is_error || data.get("failed_edit_indices").is_some()) {
        data["write"] = "preview".into();
        if let Some(plan_id) = progress.plan_id {
            data["plan_id"] = plan_id.into();
            if progress.cached {
                data["edits_cached"] = true.into();
            }
        }
    } else if matches!(data["effects"].as_str(), Some("applied" | "partial")) {
        progress.revisions.attach(data);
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
    let out = render::format::fit_edit_receipt(out, config.inline_max_bytes);
    if let Some((result, clipped)) = progress.verify_log {
        with_log_reference(out, result, clipped, config.inline_max_bytes)
    } else {
        out
    }
}

fn apply_lock_check(
    check: CasVerificationResult,
    best_effort: bool,
    max_bytes: usize,
    errors: &mut Vec<String>,
    syntax_warnings: &mut Vec<crate::plan::syntax_check::SyntaxWarningEntry>,
) -> Result<Vec<crate::types::PlannedWrite>, ToolOutput> {
    if check.stale_count == 0 {
        return Ok(check.fresh_plans);
    }
    if !best_effort {
        return Err(format_abort_result(&check.errors, false, max_bytes));
    }
    errors.extend(check.errors);
    if check.fresh_plans.is_empty() {
        return Err(format_abort_result(errors, true, max_bytes));
    }
    *syntax_warnings =
        retain_warnings_for_plans(std::mem::take(syntax_warnings), &check.fresh_plans);
    Ok(check.fresh_plans)
}

fn cancelled_before_commit_output(verify_status: VerifyStatus, max_bytes: usize) -> ToolOutput {
    let out = clamp_output_to_bytes(
        ToolOutput::err(format!(
            "Edit cancelled before commit (0 files modified) {}",
            EditEffects::None.text_tag()
        )),
        max_bytes,
    );
    with_edit_state(out, EditEffects::None, verify_status)
}

pub(crate) fn handle_commit_write_error(
    commit_err: crate::commit::CommitWriteError,
    active_plans: &[crate::types::PlannedWrite],
    workspace_engine: Option<&'static agyrs_core::workspace::WorkspaceEngine>,
    conflicts: &lock_diagnostics::LockConflicts,
    verify_status: VerifyStatus,
    max_bytes: usize,
) -> ToolOutput {
    if let Some(path) = &commit_err.conflicting_path {
        conflicts.record(path);
    }
    if !commit_err.rollback_failures.is_empty()
        && let Some(engine) = workspace_engine
    {
        let mutated = crate::commit::file_lock::collect_plan_lock_paths(active_plans);
        if !mutated.is_empty() {
            engine.notify_paths_mutated(&mutated);
        }
    }
    let output = clamp_output_to_bytes(
        ToolOutput::err(format_write_failure_text(&commit_err, max_bytes)),
        max_bytes,
    );
    let mut output = with_edit_state(
        output,
        if commit_err.rollback_failures.is_empty() {
            EditEffects::None
        } else {
            EditEffects::Unknown
        },
        verify_status,
    );
    output.structured_content.get_or_insert_default()["rollback"] =
        if commit_err.rollback_failures.is_empty() {
            "completed"
        } else {
            "incomplete"
        }
        .into();
    output
}

async fn run_transaction(
    request: ApplyEditsRequest,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    ast_analyzer: Option<Arc<dyn AstAnalyzer>>,
    allow_outside_cwd: bool,
    services: EditServices<'_>,
    progress: &mut TransactionProgress,
) -> ToolOutput {
    let conflicts = &progress.conflicts;
    let call_started = services.entered_at.unwrap_or_else(std::time::Instant::now);
    let max_bytes = config.inline_max_bytes;
    let workspace_engine = config.workspace_engine;

    // Phase 0: validate cwd, verify_cwd, path safety, read-only dirs, and batch collisions.
    let preview_format = request.preview_format;
    let auto_mark = request.auto_mark;
    let expected_plan = request.plan_id.clone();
    let mut batch =
        match prepare_request_batch(request, base_cwd, config, allow_outside_cwd, services) {
            Ok(b) => b,
            Err(err_output) => return clamp_output_to_bytes(err_output, max_bytes),
        };
    let scope_receipt = match journal::bind_checkpoint(services.sessions, &mut batch) {
        Ok(receipt) => receipt,
        Err(err) => return ToolOutput::err(err),
    };

    let verify_status = if batch.verify.is_some() {
        VerifyStatus::Skipped
    } else {
        VerifyStatus::NotRun
    };

    // Phase 1: plan every file in memory and capture CAS snapshots.
    if services.cancel.is_some_and(CancellationToken::is_cancelled) {
        return cancelled_before_commit_output(verify_status, max_bytes);
    }
    let (plans, mut errors) = plan_batch_entries(
        &batch.all_entries,
        plan::planner::HunkOptions {
            strict_rev: batch.strict_rev,
            analyzer: ast_analyzer.as_deref(),
            cancel: services.cancel,
        },
        conflicts,
    );
    if !errors.is_empty()
        && let Some(engine) = workspace_engine
    {
        // A rejected CAS can be the first evidence of an external write, before
        // the watcher delivers its event. Refresh only failed revision-guarded inputs.
        let planned: std::collections::HashSet<_> = plans
            .iter()
            .flat_map(|plan| plan.request_indices.iter().copied())
            .collect();
        let paths: Vec<_> = batch
            .all_entries
            .iter()
            .filter(|entry| {
                entry.expected_rev.is_some()
                    && !entry.request_indices.iter().any(|i| planned.contains(i))
            })
            .map(|entry| entry.write_target_path.clone())
            .collect();
        engine.invalidate_paths(&paths);
    }
    if services.cancel.is_some_and(CancellationToken::is_cancelled) {
        return cancelled_before_commit_output(verify_status, max_bytes);
    }
    if !errors.is_empty() && (!batch.best_effort || plans.is_empty()) {
        return format_abort_result(&errors, batch.best_effort, max_bytes);
    }

    // Phase 1.5: optional Tree-sitter delta syntax preflight (runs for both dry_run and live writes).
    let mut check_syntax = |plans| {
        let Some(analyzer) = ast_analyzer
            .as_ref()
            .filter(|_| batch.syntax_check != SyntaxCheckMode::Off)
        else {
            return Ok((plans, Vec::new()));
        };
        let res = run_syntax_preflight(
            plans,
            batch.syntax_check,
            analyzer.as_ref(),
            batch.best_effort,
        );
        if progress.syntax != Some("failed") {
            progress.syntax = Some(res.status);
        }
        if !res.errors.is_empty() {
            let had_errors = !errors.is_empty();
            errors.extend(res.errors);
            if !batch.best_effort || res.valid_plans.is_empty() {
                if had_errors {
                    return Err(format_abort_result(&errors, true, max_bytes));
                }
                return Err(clamp_output_to_bytes(
                    ToolOutput::err(format_error_bullets_within_bytes(
                        &format!(
                            "Syntax check failed (strict) {}:",
                            EditEffects::None.text_tag()
                        ),
                        &errors,
                        max_bytes,
                    )),
                    max_bytes,
                ));
            }
        }
        Ok((res.valid_plans, res.warnings))
    };
    let (mut active_plans, mut syntax_warnings) = match check_syntax(plans) {
        Ok(checked) => checked,
        Err(output) => return output,
    };

    let skipped_format = batch.format && batch.dry_run && !preview_format;
    if batch.format && !skipped_format {
        if services.cancel.is_some_and(CancellationToken::is_cancelled) {
            return cancelled_before_commit_output(verify_status, max_bytes);
        }
        let format_ws = batch.canon_base.clone();
        let extra_format_roots = services.extra_writable_dirs.to_vec();
        let cancel_bg = services.cancel.cloned();
        let format_task = tokio::task::spawn_blocking(move || {
            let changed = crate::commit::formatter::format_planned_writes(
                &mut active_plans,
                &format_ws,
                &extra_format_roots,
                cancel_bg.as_ref(),
            );
            (active_plans, changed)
        });
        let format_outcome = if let Some(cancel) = services.cancel {
            tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    return cancelled_before_commit_output(verify_status, max_bytes);
                }
                res = format_task => res,
            }
        } else {
            format_task.await
        };
        let (formatted, changed) = match format_outcome {
            Ok(result) => result,
            Err(join_err) => {
                let msg = format!("Failed to join formatter task: {join_err}");
                return with_edit_state(
                    clamp_output_to_bytes(
                        ToolOutput::err(format!("{msg} {}", EditEffects::None.text_tag())),
                        max_bytes,
                    ),
                    EditEffects::None,
                    verify_status,
                );
            }
        };
        if services.cancel.is_some_and(CancellationToken::is_cancelled) {
            return cancelled_before_commit_output(verify_status, max_bytes);
        }
        if changed {
            // Recheck the batch together so best-effort renames still honour dependencies.
            (active_plans, syntax_warnings) = match check_syntax(formatted) {
                Ok(checked) => checked,
                Err(output) => return output,
            };
        } else {
            active_plans = formatted;
        }
    }

    if (batch.dry_run && !batch.best_effort && !skipped_format) || expected_plan.is_some() {
        let id = match plan::binding::plan_id(
            &batch,
            auto_mark,
            allow_outside_cwd,
            &active_plans,
            expected_plan.as_deref(),
        ) {
            Ok(id) => id,
            Err(err) => return format_abort_result(&[err], false, max_bytes),
        };
        if expected_plan.is_some() {
            plan::binding::require_byte_cas(&mut active_plans);
        } else {
            if let Some(edits) = progress.preview_edits.take() {
                progress.cached = preview_cache::remember(&batch, &id, edits);
            }
            progress.plan_id = Some(id);
        }
    }

    // Phase 2: transaction-gated commit with parallel CAS verification, parallel boundary checks,
    // parallel temp staging/cleanup, atomic swap, and reverse rollback — executed on a blocking
    // thread so synchronous disk I/O and Windows sharing retry sleeps never stall Tokio workers.
    let mut commit_receipt: Option<CommitReceipt> = None;
    let mut mutation_notice = None;
    let mut tx = journal::Recorded::empty();
    if !batch.dry_run {
        let pending_verify =
            batch.verify.is_some() && batch.rollback_on_verify_fail && errors.is_empty();
        let best_effort = batch.best_effort;
        let writable_roots = batch.writable_roots.clone();
        let canon_base = batch.checkpoint_root.clone();
        let read_only_dirs = batch.read_only_dirs.clone();
        let session_id_bg = batch.session_id.clone();
        let conflicts_bg = conflicts.clone();
        let mark = if auto_mark && active_plans.iter().any(|plan| !plan.is_no_op) {
            if workspace_engine.is_none() {
                Some(Err("requires a resident MCP session".to_owned()))
            } else {
                let root = canon_base.clone();
                let session_id = session_id_bg.clone();
                let capture = services.capture_inventory;
                Some(
                    tokio::task::spawn_blocking(move || {
                        journal::AutoMark::prepare(&root, session_id.as_deref(), capture)
                    })
                    .await
                    .unwrap_or_else(|err| Err(err.to_string())),
                )
            }
        } else {
            None
        };
        let acquire = acquire_commit(&active_plans, auto_mark);
        let reservation = if let Some(cancel) = services.cancel {
            tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    return cancelled_before_commit_output(verify_status, max_bytes);
                }
                guard = acquire => guard,
            }
        } else {
            acquire.await
        };
        let Some(phase2_outcome) = dispatch_commit(services.cancel, move |cancel_bg| {
            // Declare before the locks so even an early abort invalidates only after unlock.
            let mut stale = workspace_engine.map(|engine| MutationNotice {
                engine,
                paths: Vec::new(),
            });
            let Some(_guard) = reservation.enter(&cancel_bg) else {
                return Err(cancelled_before_commit_output(verify_status, max_bytes));
            };
            let _file_locks = match acquire_for_plans_cancellable(&active_plans, Some(&cancel_bg)) {
                Ok(locks) => locks,
                Err(LockAcquireError::Cancelled) => {
                    return Err(cancelled_before_commit_output(verify_status, max_bytes));
                }
                Err(LockAcquireError::Failed(lock_err)) => {
                    return Err(format_abort_result(&[lock_err], best_effort, max_bytes));
                }
            };

            let mut check = verify_plans_unchanged_on_disk_cancellable(
                active_plans,
                &conflicts_bg,
                Some(&cancel_bg),
            );
            if let Some(notice) = &mut stale {
                notice.paths = std::mem::take(&mut check.stale_paths);
            }
            if cancel_bg.is_cancelled() {
                return Err(cancelled_before_commit_output(verify_status, max_bytes));
            }
            let active_plans = apply_lock_check(
                check,
                best_effort,
                max_bytes,
                &mut errors,
                &mut syntax_warnings,
            )?;

            let boundary_policy = LockBoundaryPolicy {
                writable_roots: (!allow_outside_cwd).then_some(&writable_roots),
                read_only_dirs: &read_only_dirs,
            };
            let active_plans = apply_lock_check(
                verify_plans_boundaries_under_lock(active_plans, &boundary_policy),
                best_effort,
                max_bytes,
                &mut errors,
                &mut syntax_warnings,
            )?;

            if cancel_bg.is_cancelled() {
                return Err(cancelled_before_commit_output(verify_status, max_bytes));
            }

            let committed =
                commit_planned_writes_cancellable(&active_plans, &conflicts_bg, Some(&cancel_bg));
            // The snapshot predates the write. Publish its anchor before recording this
            // transaction, only if the commit succeeded or rollback left uncertain effects.
            let mark_note = mark
                .filter(|_| match &committed {
                    Ok(_) => active_plans.iter().any(|plan| !plan.is_no_op),
                    Err(err) => !err.rollback_failures.is_empty(),
                })
                .map(|mark| {
                    mark.and_then(|mark| mark.publish(&canon_base, session_id_bg.as_deref()))
                        .unwrap_or_else(|err| format!("unavailable ({err})"))
                });
            let receipt = committed.map_err(|commit_err| {
                // A clean rollback can still follow an external CAS change or a
                // parallel swap. Invalidate both sides after releasing the locks.
                if commit_err.rollback_failures.is_empty()
                    && let Some(notice) = &mut stale
                {
                    notice
                        .paths
                        .extend(crate::commit::file_lock::collect_plan_lock_paths(
                            &active_plans,
                        ));
                }
                let mut output = handle_commit_write_error(
                    commit_err,
                    &active_plans,
                    workspace_engine,
                    &conflicts_bg,
                    verify_status,
                    max_bytes,
                );
                if let Some(note) = &mark_note {
                    let detail = format!(
                        "{note}. Partial changes are unjournaled. Inspect disk before recovery."
                    );
                    output.text.push_str(&format!("\n[auto_mark: {detail}]"));
                    output.structured_content.get_or_insert_default()["auto_mark"] = detail.into();
                    output = clamp_output_to_bytes(output, max_bytes);
                }
                output
            })?;

            let notice = workspace_engine.map(|engine| {
                let mut paths = Vec::with_capacity(active_plans.len());
                for plan in active_plans.iter().filter(|plan| !plan.is_no_op) {
                    paths.push(plan.write_target_path.clone());
                    if let Some(target) = plan.rename_target_path() {
                        paths.push(target.to_path_buf());
                    }
                }
                MutationNotice { engine, paths }
            });
            let mut tx = journal::Recorded::capture_for_scope(
                &active_plans,
                &receipt.created_dirs(),
                &canon_base,
                session_id_bg.as_deref(),
                workspace_engine.is_some(),
                pending_verify,
            );
            if let Some(note) = mark_note {
                tx.suffix.push_str(&format!(" [auto_mark: {note}]"));
            }
            Ok::<_, ToolOutput>((active_plans, errors, syntax_warnings, receipt, tx, notice))
        })
        .await
        else {
            return cancelled_before_commit_output(verify_status, max_bytes);
        };

        match phase2_outcome {
            Ok(Ok((plans_back, errors_back, warnings_back, receipt, recorded, notice))) => {
                mutation_notice = notice;
                tx = recorded;
                active_plans = plans_back;
                errors = errors_back;
                syntax_warnings = warnings_back;
                commit_receipt = Some(receipt);
            }
            Ok(Err(abort_or_err)) => return abort_or_err,
            Err(join_err) => {
                let msg = format!("Failed to join edit commit task: {join_err}");
                let out = clamp_output_to_bytes(
                    ToolOutput::err(format!("{msg} {}", EditEffects::Unknown.text_tag())),
                    max_bytes,
                );
                return with_edit_state(
                    out,
                    EditEffects::Unknown,
                    if batch.verify.is_some() {
                        VerifyStatus::Skipped
                    } else {
                        VerifyStatus::NotRun
                    },
                );
            }
        }
    }

    if batch.dry_run || tx.id().is_some() {
        tx.suffix.push(' ');
        tx.suffix.push_str(&scope_receipt);
    }
    let will_compute_sig_deltas =
        ast_analyzer.is_some() && !(batch.best_effort && !errors.is_empty());
    let cached_old_syms = if will_compute_sig_deltas
        && let Some(engine) = workspace_engine
        && let Some(analyzer) = ast_analyzer.as_ref()
    {
        prefetch_cached_old_symbols(&active_plans, analyzer.as_ref(), engine.ast_cache())
    } else {
        Vec::new()
    };

    let mutated_paths = mutation_notice
        .as_mut()
        .map(MutationNotice::notify)
        .unwrap_or_default();

    let summary_lines = format_plan_summary_lines(
        &active_plans,
        batch.dry_run,
        max_bytes,
        &mut progress.revisions,
    );
    let no_op_count = active_plans.iter().filter(|p| p.is_no_op).count();
    let written_count = active_plans.len().saturating_sub(no_op_count);

    if batch.best_effort && !errors.is_empty() {
        let total_files = batch.all_entries.len();
        let failed_file_count = total_files.saturating_sub(active_plans.len()).max(1);
        let unchanged_suffix = if no_op_count > 0 {
            format!(", {no_op_count} unchanged")
        } else {
            String::new()
        };
        let partial_header = if batch.dry_run {
            format!(
                "Partial dry-run ({}/{total_files} file(s) valid; {failed_file_count} file(s) failed):",
                active_plans.len()
            )
        } else {
            format!(
                "Partial edit applied ({written_count}/{total_files} file(s) written{unchanged_suffix}; {failed_file_count} file(s) failed — do NOT re-send applied files):"
            )
        };
        let dry_format_note = if skipped_format {
            " [format: skipped in dry_run]"
        } else {
            ""
        };
        let partial_header = format!("{partial_header}{}{dry_format_note}", tx.suffix);
        let cleanup_warnings: &[String] = commit_receipt
            .as_ref()
            .map(|r| r.cleanup_warnings.as_slice())
            .unwrap_or(&[]);
        let cleanup_section = render_cleanup_warnings_budgeted(cleanup_warnings, max_bytes);
        let warnings_section =
            render_syntax_warnings_budgeted(&syntax_warnings, max_bytes, 25, 140, max_bytes / 3);
        let partial_budget = max_bytes
            .saturating_sub(warnings_section.len() + cleanup_section.len())
            .max(256);
        let mut partial_text = format_best_effort_partial_result(&PartialResultParams {
            partial_header: &partial_header,
            errors: &errors,
            summary_lines: &summary_lines,
            no_op_count,
            dry_run: batch.dry_run,
            verify_skipped: !batch.dry_run && batch.verify.is_some(),
            max_bytes: partial_budget,
        });
        if batch.show_diff {
            let rem_for_diff = max_bytes.saturating_sub(
                partial_text.len() + warnings_section.len() + cleanup_section.len(),
            );
            if rem_for_diff >= 140 {
                let fitted_diff = build_plans_diff_section(&active_plans, rem_for_diff);
                if !fitted_diff.is_empty() {
                    partial_text.push_str(&fitted_diff);
                }
            }
        }
        if !warnings_section.is_empty() {
            partial_text.push_str(&warnings_section);
        }
        if !cleanup_section.is_empty() {
            partial_text.push_str(&cleanup_section);
        }
        let effects = if batch.dry_run || written_count == 0 {
            EditEffects::None
        } else {
            EditEffects::Partial
        };
        let verify_status = if batch.verify.is_some() {
            VerifyStatus::Skipped
        } else {
            VerifyStatus::NotRun
        };
        let mut out = with_edit_state(
            clamp_output_to_bytes(ToolOutput::err(partial_text), max_bytes),
            effects,
            verify_status,
        );
        render::format::add_partial_paths(
            &mut out,
            &batch.all_entries,
            &active_plans,
            batch.dry_run,
            max_bytes,
        );
        return out;
    }

    let header = if batch.dry_run {
        format!(
            "Dry run validated {} file(s) (0 files modified):",
            active_plans.len()
        )
    } else if no_op_count > 0 {
        format!("Applied edits to {written_count} file(s) ({no_op_count} unchanged):")
    } else {
        format!("Applied edits to {} file(s):", active_plans.len())
    };
    let dry_format_note = if skipped_format {
        " [format: skipped in dry_run]"
    } else {
        ""
    };
    let mut header = format!("{header}{}{dry_format_note}", tx.suffix);
    if let Some(id) = &progress.plan_id {
        header.push_str(&format!(" [plan_id: {id}]"));
    }
    let applied_full = format!("{header}\n{}", summary_lines.join("\n"));
    let sig_deltas = if let Some(analyzer) = ast_analyzer.as_ref() {
        collect_exported_sig_deltas(
            &active_plans,
            analyzer.as_ref(),
            &cached_old_syms,
            workspace_engine,
        )
    } else {
        Vec::new()
    };

    // Phase 3: optional inline verify (only when not dry_run and all writes succeeded).
    // Reserve cleanup/rollback headroom inside `MCP_CALL_BUDGET_SEC` so process-tree teardown
    // and `rollback_on_verify_fail` always finish before an outer MCP timeout can drop the future.
    const INLINE_VERIFY_CLEANUP_HEADROOM_SECS: u64 = 5;
    if !batch.dry_run
        && let Some(ref verify_spec) = batch.verify
    {
        let effective_call_budget = if config.call_timeout_secs > 0 {
            config.call_timeout_secs
        } else {
            agyrs_core::limits::MCP_CALL_BUDGET_SEC
        };
        let safe_budget_cap_ms = if effective_call_budget > INLINE_VERIFY_CLEANUP_HEADROOM_SECS {
            effective_call_budget - INLINE_VERIFY_CLEANUP_HEADROOM_SECS
        } else {
            effective_call_budget.saturating_sub(1).max(1)
        }
        .saturating_mul(1_000);
        let deadline = call_started
            + std::time::Duration::from_millis(batch.verify_timeout_ms.min(safe_budget_cap_ms));
        let output = run_inline_verify(InlineVerifyContext {
            spec: verify_spec,
            session_id: batch.session_id.as_deref(),
            norm_base: &batch.norm_base,
            checkpoint_root: &batch.checkpoint_root,
            writable_roots: (!allow_outside_cwd).then_some(batch.writable_roots.as_slice()),
            read_only_dirs: &batch.read_only_dirs,
            deadline,
            runner: services
                .verify_runner
                .unwrap_or(&services::LocalVerifyRunner),
            log_read_enabled: services.log_read_enabled,
            verify_log: &mut progress.verify_log,
            max_verify_chars: batch.max_verify_chars,
            show_diff: batch.show_diff,
            rollback_on_verify_fail: batch.rollback_on_verify_fail,
            commit_receipt,
            tx_id: tx.id(),
            tx_scope: tx.scope().cloned(),
            plans: &active_plans,
            header: &header,
            applied_full: &applied_full,
            summary_lines: &summary_lines,
            no_op_count,
            syntax_warnings: &syntax_warnings,
            sig_deltas: &sig_deltas,
            conflicts,
            max_bytes,
            workspace_engine,
            mutated_paths,
        })
        .await;
        return tx.finish_read_tracking(output).await;
    }

    let cleanup_warnings: &[String] = commit_receipt
        .as_ref()
        .map(|r| r.cleanup_warnings.as_slice())
        .unwrap_or(&[]);
    let out = format_success_without_verify(&SuccessFormatParams {
        dry_run: batch.dry_run,
        show_diff: batch.show_diff,
        plans: &active_plans,
        header: &header,
        applied_full: &applied_full,
        summary_lines: &summary_lines,
        no_op_count,
        syntax_warnings: &syntax_warnings,
        sig_deltas: &sig_deltas,
        cleanup_warnings,
        max_bytes,
    });
    let output = with_edit_state(
        out,
        if batch.dry_run || written_count == 0 {
            EditEffects::None
        } else {
            EditEffects::Applied
        },
        if batch.verify.is_some() {
            VerifyStatus::Skipped
        } else {
            VerifyStatus::NotRun
        },
    );
    tx.finish_read_tracking(output).await
}
