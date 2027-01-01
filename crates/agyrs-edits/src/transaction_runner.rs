//! Apply-edits transaction planning, commit, and result flow.

use crate::commit::MutationNotice;
use crate::commit::cas::{
    CasVerificationResult, LockBoundaryPolicy, verify_plans_boundaries_under_lock,
    verify_plans_unchanged_on_disk_cancellable,
};
use crate::commit::file_lock::{
    LockAcquireError, acquire_commit, acquire_for_plans_cancellable, dispatch_commit,
};
use crate::commit::transaction::{CommitReceipt, commit_planned_writes_checked};
use crate::parse::validation::prepare_request_batch;
use crate::plan::planner::plan_batch_entries_indexed;
use crate::plan::sig_impact::{collect_exported_sig_deltas, prefetch_cached_old_symbols};
use crate::plan::syntax_check::{retain_warnings_for_plans, run_syntax_preflight};
use crate::render::diff::build_plans_diff_section;
use crate::render::format::{
    EDIT_ABORTED, PartialResultParams, format_abort_result, format_best_effort_abort_result,
    format_best_effort_partial_result, format_error_bullets_within_bytes,
    format_plan_summary_lines, format_write_failure_text,
};
use crate::render::inline_verify::{InlineVerifyContext, run_inline_verify};
use crate::render::{
    SuccessFormatParams, format_success_without_verify, render_cleanup_warnings_budgeted,
    render_syntax_warnings_budgeted,
};
use crate::types::{
    EditEffects, EditFailure, MutationSet, RollbackState, VerifyStatus, with_edit_state,
};
use crate::{ApplyEditsRequest, EditServices, SyntaxCheckMode, TransactionProgress};
use crate::{journal, lock_diagnostics, plan, preview_cache, render, services};
use agyrs_core::budget::clamp_output_to_bytes;
use agyrs_core::{AstAnalyzer, ToolOutput, ToolRuntimeConfig};
use parking_lot::Mutex;
use std::path::Path;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

fn apply_lock_check(
    check: CasVerificationResult,
    best_effort: bool,
    max_bytes: usize,
    errors: &mut Vec<EditFailure>,
    syntax_warnings: &mut Vec<crate::plan::syntax_check::SyntaxWarningEntry>,
) -> Result<Vec<crate::types::PlannedWrite>, ToolOutput> {
    if check.failures.is_empty() {
        return Ok(check.fresh_plans);
    }
    if !best_effort {
        return Err(format_abort_result(
            &check.distinct_messages(),
            false,
            max_bytes,
        ));
    }
    errors.extend(check.failures);
    if check.fresh_plans.is_empty() {
        return Err(format_best_effort_abort_result(
            EDIT_ABORTED,
            errors,
            max_bytes,
        ));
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

#[cfg(test)]
pub(crate) fn handle_commit_write_error(
    commit_err: crate::commit::CommitWriteError,
    active_plans: &[crate::types::PlannedWrite],
    workspace_engine: Option<&'static agyrs_core::workspace::WorkspaceEngine>,
    conflicts: &lock_diagnostics::LockConflicts,
    verify_status: VerifyStatus,
    max_bytes: usize,
) -> ToolOutput {
    handle_commit_write_error_with_state(
        commit_err,
        active_plans,
        workspace_engine,
        conflicts,
        verify_status,
        max_bytes,
    )
    .0
}

fn handle_commit_write_error_with_state(
    commit_err: crate::commit::CommitWriteError,
    active_plans: &[crate::types::PlannedWrite],
    workspace_engine: Option<&'static agyrs_core::workspace::WorkspaceEngine>,
    conflicts: &lock_diagnostics::LockConflicts,
    verify_status: VerifyStatus,
    max_bytes: usize,
) -> (ToolOutput, EditEffects, RollbackState) {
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
    let effects = if commit_err.rollback_failures.is_empty() {
        EditEffects::None
    } else {
        EditEffects::Unknown
    };
    let rollback = if commit_err.rollback_failures.is_empty() {
        RollbackState::Completed
    } else {
        RollbackState::Incomplete
    };
    let mut output = with_edit_state(output, effects, verify_status);
    output.structured_content.get_or_insert_default()["rollback"] =
        if matches!(rollback, RollbackState::Completed) {
            "completed"
        } else {
            "incomplete"
        }
        .into();
    (output, effects, rollback)
}

pub(super) async fn run_transaction(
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
    // Candidate commits only re-authorize the saved plan. No second edit
    // search, formatter invocation, or test run is allowed on this path.
    let bound = match &mut progress.preverify {
        Some(state) => match state.begin(&batch, auto_mark, services, max_bytes) {
            Ok(bound) => bound,
            Err(err) => return format_abort_result(&[err], false, max_bytes),
        },
        None => None,
    };
    let (plans, mut errors, guard) = if let Some((plans, guard)) = bound {
        (plans, Vec::new(), Some(guard))
    } else {
        let (plans, errors) = plan_batch_entries_indexed(
            &batch.all_entries,
            plan::planner::HunkOptions {
                strict_rev: batch.strict_rev,
                analyzer: ast_analyzer.as_deref(),
                cancel: services.cancel,
            },
            conflicts,
        );
        (plans, errors, None)
    };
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
        return if batch.best_effort {
            format_best_effort_abort_result(EDIT_ABORTED, &errors, max_bytes)
        } else {
            let messages: Vec<String> = errors.iter().map(|e| e.message.clone()).collect();
            format_abort_result(&messages, false, max_bytes)
        };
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
                let heading = if had_errors {
                    EDIT_ABORTED
                } else {
                    "Syntax check failed (strict)"
                };
                if batch.best_effort {
                    return Err(format_best_effort_abort_result(heading, &errors, max_bytes));
                }
                let messages: Vec<String> = errors.iter().map(|e| e.message.clone()).collect();
                let text = format_error_bullets_within_bytes(
                    &format!("{heading} {}:", EditEffects::None.text_tag()),
                    &messages,
                    max_bytes,
                );
                return Err(clamp_output_to_bytes(ToolOutput::err(text), max_bytes));
            }
        }
        Ok((res.valid_plans, res.warnings))
    };
    let (mut active_plans, mut syntax_warnings) = match check_syntax(plans) {
        Ok(checked) => checked,
        Err(output) => return output,
    };

    let skipped_format = batch.format && batch.dry_run && !preview_format;
    if let Some(state) = &mut progress.preverify {
        if batch.dry_run {
            let (baseline, formatted) = match state
                .prepare(&batch, &mut active_plans, services.cancel)
                .await
            {
                Ok(prepared) => prepared,
                Err(err) => return format_abort_result(&[err], false, max_bytes),
            };
            if formatted {
                (active_plans, syntax_warnings) = match check_syntax(active_plans) {
                    Ok(checked) => checked,
                    Err(output) => return output,
                };
            }
            if let Err(err) = state
                .verify(&batch, &active_plans, baseline, services.cancel)
                .await
            {
                return format_abort_result(&[err], false, max_bytes);
            }
            if let Err(err) = state.remember(&batch, &active_plans, auto_mark, max_bytes) {
                return format_abort_result(&[err], false, max_bytes);
            }
        }
    } else if batch.format && !skipped_format {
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

    if progress.preverify.is_none()
        && ((batch.dry_run && !batch.best_effort && !skipped_format) || expected_plan.is_some())
    {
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
        let phase2_state = Arc::new(Mutex::new(None));
        let phase2_state_bg = Arc::clone(&phase2_state);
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
        let dependencies = guard
            .as_ref()
            .map_or(&[][..], |g| g.dependencies.as_slice());
        let acquire = acquire_commit(&active_plans, dependencies, auto_mark);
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
        let mutation_candidates = active_plans.clone();
        let Some(phase2_outcome) = dispatch_commit(services.cancel, move |cancel_bg| {
            // Declare before the locks so even an early abort invalidates only after unlock.
            let mut stale = workspace_engine.map(|engine| MutationNotice {
                engine,
                paths: Vec::new(),
            });
            let Some(_guard) = reservation.enter(&cancel_bg) else {
                return Err(cancelled_before_commit_output(verify_status, max_bytes));
            };
            if let Some(guard) = &guard {
                guard
                    .require_fresh()
                    .map_err(|err| format_abort_result(&[err], false, max_bytes))?;
            }
            let dependencies = guard
                .as_ref()
                .map_or(&[][..], |g| g.dependencies.as_slice());
            let _file_locks = match acquire_for_plans_cancellable(
                &active_plans,
                dependencies,
                Some(&cancel_bg),
            ) {
                Ok(locks) => locks,
                Err(LockAcquireError::Cancelled) => {
                    return Err(cancelled_before_commit_output(verify_status, max_bytes));
                }
                Err(LockAcquireError::Failed(lock_err)) => {
                    let reason = guard
                        .as_ref()
                        .and_then(|g| g.require_fresh().err())
                        .unwrap_or(lock_err);
                    return Err(format_abort_result(&[reason], best_effort, max_bytes));
                }
            };

            let _pins = guard
                .as_ref()
                .map(|g| g.pin(&cancel_bg))
                .transpose()
                .map_err(|err| format_abort_result(&[err], false, max_bytes))?;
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
            let record_drift = |_: &ToolOutput| {
                if let Some(guard) = &guard {
                    guard.record_drift(&cancel_bg, false);
                }
            };
            let active_plans = apply_lock_check(
                check,
                best_effort,
                max_bytes,
                &mut errors,
                &mut syntax_warnings,
            )
            .inspect_err(record_drift)?;

            let boundary_policy = LockBoundaryPolicy {
                writable_roots: (!allow_outside_cwd).then_some(&writable_roots),
                read_only_dirs: &read_only_dirs,
            };
            let mut active_plans = apply_lock_check(
                verify_plans_boundaries_under_lock(active_plans, &boundary_policy),
                best_effort,
                max_bytes,
                &mut errors,
                &mut syntax_warnings,
            )
            .inspect_err(record_drift)?;

            if cancel_bg.is_cancelled() {
                return Err(cancelled_before_commit_output(verify_status, max_bytes));
            }

            let committed = commit_planned_writes_checked(
                &active_plans,
                &conflicts_bg,
                Some(&cancel_bg),
                || {
                    if let Some(guard) = &guard {
                        guard
                            .check(true, &cancel_bg)
                            .map_err(std::io::Error::other)?;
                    }
                    Ok(())
                },
            );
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
            let mut receipt = committed.map_err(|commit_err| {
                // A clean rollback can still follow an external CAS change or a
                // parallel swap. Invalidate both sides after releasing the locks.
                if let Some(guard) = &guard {
                    guard.record_drift(&cancel_bg, !commit_err.rollback_failures.is_empty());
                }
                if commit_err.rollback_failures.is_empty()
                    && let Some(notice) = &mut stale
                {
                    notice
                        .paths
                        .extend(crate::commit::file_lock::collect_plan_lock_paths(
                            &active_plans,
                        ));
                }
                let (mut output, effects, rollback) = handle_commit_write_error_with_state(
                    commit_err,
                    &active_plans,
                    workspace_engine,
                    &conflicts_bg,
                    verify_status,
                    max_bytes,
                );
                *phase2_state_bg.lock() = Some((effects, rollback));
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

            receipt.align_created_parents(&mut active_plans);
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
            Ok(Err(abort_or_err)) => {
                let (effects, rollback) = phase2_state
                    .lock()
                    .take()
                    .unwrap_or((EditEffects::None, RollbackState::NotRun));
                if !matches!(rollback, RollbackState::NotRun) || effects != EditEffects::None {
                    progress.mutation_set = if matches!(effects, EditEffects::None)
                        && matches!(rollback, RollbackState::Completed)
                    {
                        MutationSet {
                            effects,
                            rollback,
                            ..MutationSet::default()
                        }
                    } else {
                        MutationSet::from_plans(
                            &mutation_candidates,
                            &batch.writable_roots,
                            &batch.canon_base,
                            effects,
                            rollback,
                        )
                    };
                }
                return abort_or_err;
            }
            Err(join_err) => {
                let msg = format!("Failed to join edit commit task: {join_err}");
                let out = clamp_output_to_bytes(
                    ToolOutput::err(format!("{msg} {}", EditEffects::Unknown.text_tag())),
                    max_bytes,
                );
                progress.mutation_set = MutationSet::from_plans(
                    &mutation_candidates,
                    &batch.writable_roots,
                    &batch.canon_base,
                    EditEffects::Unknown,
                    RollbackState::Unknown,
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
        let effects = if batch.dry_run || written_count == 0 {
            EditEffects::None
        } else {
            EditEffects::Partial
        };
        let partial_header = if batch.dry_run {
            format!(
                "Partial dry-run ({}/{total_files} file(s) valid; {failed_file_count} file(s) failed):",
                active_plans.len()
            )
        } else if written_count == 0 {
            format!("No edits applied ({no_op_count} unchanged, {failed_file_count} failed):")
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
        let partial_header = format!(
            "{} {partial_header}{}{dry_format_note}",
            effects.text_tag(),
            tx.suffix
        );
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
                let fitted_diff = build_plans_diff_section(
                    &active_plans,
                    rem_for_diff,
                    services.mcp_response,
                    &partial_text,
                );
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
            &errors,
            &active_plans,
            batch.dry_run,
            max_bytes,
        );
        progress.mutation_set = if batch.dry_run || written_count == 0 {
            MutationSet::default()
        } else {
            MutationSet::from_plans(
                &active_plans,
                &batch.writable_roots,
                &batch.canon_base,
                EditEffects::Partial,
                RollbackState::NotRun,
            )
        };
        return out;
    }

    // A successful batch can still contain unchanged files. As with partial
    // writes, consumers need the original indices to invalidate only committed paths.
    if !batch.dry_run && no_op_count > 0 {
        for plan in active_plans.iter().filter(|plan| !plan.is_no_op) {
            progress
                .applied_indices
                .extend_from_slice(&plan.request_indices);
        }
        progress.applied_indices.sort_unstable();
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
        header.push_str(
            " Replay: keep session_id as sent (leave absent if unset). [session] is a hash.",
        );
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

    if !batch.dry_run && written_count > 0 {
        progress.mutation_set = MutationSet::from_plans(
            &active_plans,
            &batch.writable_roots,
            &batch.canon_base,
            if errors.is_empty() {
                EditEffects::Applied
            } else {
                EditEffects::Partial
            },
            RollbackState::NotRun,
        );
    }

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
        let verified = run_inline_verify(InlineVerifyContext {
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
            mcp_response: services.mcp_response,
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
        if let Some(set) =
            (!progress.mutation_set.changed_paths.is_empty()).then_some(&mut progress.mutation_set)
        {
            set.effects = verified.effects;
            set.rollback = verified.rollback;
            if matches!(set.effects, EditEffects::Unknown)
                || matches!(
                    set.rollback,
                    RollbackState::Incomplete | RollbackState::Unknown
                )
            {
                set.possible_dirty_paths = set.changed_paths.clone();
                for (from, to) in &set.renamed_paths {
                    set.possible_dirty_paths.push(from.clone());
                    set.possible_dirty_paths.push(to.clone());
                }
                set.possible_dirty_paths.sort();
                set.possible_dirty_paths.dedup();
            }
            // A successful verify rollback restores every edited path to its
            // pre-transaction state. Keep the outcome tags for the protocol
            // receipt, but do not publish the attempted writes as if they were
            // still present on disk. In particular, created_paths is consumed
            // by LSP and broker invalidation as a creation signal.
            if matches!(set.effects, EditEffects::None)
                && matches!(set.rollback, RollbackState::Completed)
            {
                let rollback = set.rollback;
                *set = MutationSet {
                    effects: EditEffects::None,
                    rollback,
                    ..MutationSet::default()
                };
            }
        }
        return tx.finish_read_tracking(verified.output).await;
    }

    let cleanup_warnings: &[String] = commit_receipt
        .as_ref()
        .map(|r| r.cleanup_warnings.as_slice())
        .unwrap_or(&[]);
    let out = format_success_without_verify(&SuccessFormatParams {
        dry_run: batch.dry_run,
        show_diff: batch.show_diff,
        mcp_response: services.mcp_response,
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
    progress.mutation_set = if batch.dry_run || written_count == 0 {
        MutationSet::default()
    } else {
        MutationSet::from_plans(
            &active_plans,
            &batch.writable_roots,
            &batch.canon_base,
            EditEffects::Applied,
            RollbackState::NotRun,
        )
    };
    tx.finish_read_tracking(output).await
}
