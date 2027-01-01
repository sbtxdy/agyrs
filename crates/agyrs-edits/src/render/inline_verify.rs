//! Post-commit inline `verify` execution, rollback-on-failure glue, and budget-aware rendering.

use crate::commit::RollbackFailure;
use crate::commit::file_lock::{
    DEFAULT_LOCK_TIMEOUT, acquire_for_paths_with_timeout, collect_plan_lock_paths, exclusive_commit,
};
use crate::commit::fs_ops::resolve_and_validate_verify_cwd;
use crate::commit::transaction::{CommitReceipt, rollback_committed_receipt};
use crate::lock_diagnostics::LockConflicts;
use crate::plan::sig_impact::{ExportedSigDelta, format_sig_impact_hint};
use crate::plan::syntax_check::SyntaxWarningEntry;
use crate::render::diff::build_plans_diff_section;
use crate::render::format::{
    SummaryOmitReason, compact_summary_lines_to_bytes, format_applied_summary_compact,
};
use crate::render::{render_cleanup_warnings_budgeted, render_syntax_warnings_budgeted};
use crate::types::{
    EditEffects, PlannedWrite, RollbackState, VerifySpec, VerifyStatus, with_edit_state,
};
use crate::{VerifyRequest, VerifyResult, VerifyRunner};
use agyrs_core::ToolOutput;
use agyrs_core::budget::{
    MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES, clamp_output_to_bytes,
    clamp_tool_output_to_wire_bytes, json_string_encoded_len, truncate_with_byte_notice,
};
use agyrs_core::process::ExecOutput;
use agyrs_core::workspace::WorkspaceEngine;
use agyrs_verify::{ExecutedVerify, prepare_executed_verify, render_prepared_to_bytes};
use std::path::{Path, PathBuf};
use std::time::Instant;

pub(crate) struct InlineVerifyContext<'a> {
    pub(crate) spec: &'a VerifySpec,
    pub(crate) session_id: Option<&'a str>,
    pub(crate) norm_base: &'a Path,
    pub(crate) checkpoint_root: &'a Path,
    pub(crate) writable_roots: Option<&'a [(PathBuf, PathBuf)]>,
    pub(crate) read_only_dirs: &'a [(PathBuf, PathBuf)],
    pub(crate) deadline: Instant,
    pub(crate) runner: &'a dyn VerifyRunner,
    pub(crate) log_read_enabled: bool,
    pub(crate) verify_log: &'a mut Option<(VerifyResult, bool)>,
    pub(crate) max_verify_chars: usize,
    pub(crate) show_diff: bool,
    pub(crate) mcp_response: bool,
    pub(crate) rollback_on_verify_fail: bool,
    pub(crate) commit_receipt: Option<CommitReceipt>,
    pub(crate) tx_id: Option<u64>,
    pub(crate) tx_scope: Option<crate::journal::CheckpointScope>,
    pub(crate) plans: &'a [PlannedWrite],
    pub(crate) header: &'a str,
    pub(crate) applied_full: &'a str,
    pub(crate) summary_lines: &'a [String],
    pub(crate) no_op_count: usize,
    pub(crate) syntax_warnings: &'a [SyntaxWarningEntry],
    pub(crate) sig_deltas: &'a [ExportedSigDelta],
    pub(crate) conflicts: &'a LockConflicts,
    pub(crate) max_bytes: usize,
    pub(crate) workspace_engine: Option<&'static WorkspaceEngine>,
    pub(crate) mutated_paths: Vec<PathBuf>,
}

fn format_incomplete_verify_rollback_header(
    rollback_failures: &[RollbackFailure],
    max_bytes: usize,
) -> String {
    let prefix = format!(
        "Verify failed — incomplete rollback ({} rollback failure(s)) {}: ",
        rollback_failures.len(),
        EditEffects::Unknown.text_tag()
    );
    let details = rollback_failures
        .iter()
        .map(|r| format!("{}: {}", r.path, r.reason))
        .collect::<Vec<_>>()
        .join("; ");
    let full = format!("{prefix}{details}");
    if full.len() <= max_bytes {
        return full;
    }
    truncate_with_byte_notice(&full, max_bytes)
}

pub(crate) struct InlineVerifyOutcome {
    pub(crate) output: ToolOutput,
    pub(crate) effects: EditEffects,
    pub(crate) rollback: RollbackState,
}

pub(crate) async fn run_inline_verify(mut ctx: InlineVerifyContext<'_>) -> InlineVerifyOutcome {
    let verify_cwd_result = match ctx.spec.cwd.as_deref() {
        Some(raw_cwd) => resolve_and_validate_verify_cwd(
            raw_cwd,
            ctx.norm_base,
            ctx.writable_roots,
            ctx.read_only_dirs,
        ),
        None => Ok(ctx.norm_base.to_path_buf()),
    };
    let recording = if ctx.spec.record
        && let Ok(dir) = &verify_cwd_result
    {
        let shell = match ctx.spec.shell.unwrap_or(crate::VerifyShell::Bash) {
            crate::VerifyShell::Bash => "bash",
            crate::VerifyShell::Pwsh => "pwsh",
            crate::VerifyShell::Python => "python",
        };
        Some(
            crate::verify_delta::Recording::begin(
                ctx.checkpoint_root,
                ctx.session_id,
                &ctx.spec.command,
                shell,
                dir,
            )
            .await,
        )
    } else {
        None
    };
    let mut result = match verify_cwd_result {
        Ok(verify_cwd) => {
            ctx.runner
                .run(VerifyRequest {
                    shell: ctx.spec.shell,
                    foreground_wait_ms: ctx
                        .spec
                        .foreground_wait_ms
                        .filter(|_| !ctx.rollback_on_verify_fail),
                    command: &ctx.spec.command,
                    cwd: &verify_cwd,
                    deadline: ctx.deadline,
                    max_bytes: ctx.max_bytes,
                    retain_log: ctx.log_read_enabled,
                })
                .await
        }
        Err(boundary_err) => VerifyResult {
            executed: prepare_executed_verify(
                &ctx.spec.command,
                ExecOutput {
                    stdout: String::new(),
                    stderr: String::new(),
                    exit_code: None,
                    error: Some(format!("{boundary_err} (TOCTOU boundary guard)")),
                    timed_out: false,
                },
                0,
                ctx.max_bytes,
            ),
            job_id: None,
            log_id: None,
            pending_log: None,
            capture_truncated: false,
        },
    };
    if let Some(job_id) = result.job_id.take() {
        let effects = if ctx.no_op_count == ctx.plans.len() {
            EditEffects::None
        } else {
            EditEffects::Applied
        };
        // Text-only hosts must keep the handoff handle even if the wire budget clips the receipt.
        let notice = format!(
            "Verify running; job_id {job_id}; use job_wait [effects: {}].\n",
            effects.as_str()
        );
        let remaining_budget = ctx.max_bytes.saturating_sub(notice.len());
        let cleanup_warnings: &[String] = ctx
            .commit_receipt
            .as_ref()
            .map(|r| r.cleanup_warnings.as_slice())
            .unwrap_or(&[]);
        let cleanup_section = render_cleanup_warnings_budgeted(cleanup_warnings, remaining_budget);
        let warnings_section = render_syntax_warnings_budgeted(
            ctx.syntax_warnings,
            remaining_budget,
            25,
            160,
            remaining_budget / 3,
        );
        let budget_after_warnings =
            remaining_budget.saturating_sub(warnings_section.len() + cleanup_section.len());
        let header_floor = ctx.header.len().min(budget_after_warnings / 2);
        let sig_reserve = if ctx.sig_deltas.is_empty() {
            0
        } else {
            let max_sig_cap = (budget_after_warnings / 4)
                .max(160)
                .min(budget_after_warnings.saturating_sub(header_floor));
            format_sig_impact_hint(ctx.sig_deltas, false, max_sig_cap).len()
        };
        let content_budget = budget_after_warnings.saturating_sub(sig_reserve);
        let applied_budget =
            if ctx.show_diff && ctx.applied_full.len() > content_budget.saturating_sub(256) {
                ((content_budget * 4) / 10)
                    .max(128.min(content_budget))
                    .min(content_budget)
            } else {
                content_budget
            };
        let omit_reason = if ctx.show_diff {
            SummaryOmitReason::Diff
        } else {
            SummaryOmitReason::Verify
        };
        let applied_section = compact_summary_lines_to_bytes(
            ctx.header,
            ctx.summary_lines,
            ctx.no_op_count,
            applied_budget,
            false,
            omit_reason,
        );
        let rem_for_diff = content_budget.saturating_sub(applied_section.len());
        let fitted_diff = if ctx.show_diff && rem_for_diff >= 120 {
            let base_text = format!("{notice}{applied_section}");
            build_plans_diff_section(ctx.plans, rem_for_diff, ctx.mcp_response, &base_text)
        } else {
            String::new()
        };
        let mut text =
            format!("{notice}{applied_section}{fitted_diff}{warnings_section}{cleanup_section}");
        let sig_hint = format_sig_impact_hint(
            ctx.sig_deltas,
            false,
            ctx.max_bytes.saturating_sub(text.len()),
        );
        text.push_str(&sig_hint);

        let mut output = with_edit_state(
            clamp_output_to_bytes(ToolOutput::ok(text), ctx.max_bytes),
            effects,
            VerifyStatus::Running,
        );
        if let Some(obj) = output.structured_content.as_mut() {
            obj["job_id"] = serde_json::json!(job_id);
        }
        return InlineVerifyOutcome {
            output,
            effects,
            rollback: RollbackState::NotRun,
        };
    }
    let passed = result.executed.passed;
    let failed = !passed;
    let verify_status = result.executed.verify_status();
    let tests = result.executed.tests_status(result.capture_truncated);
    let changed_files = ctx.plans.len().saturating_sub(ctx.no_op_count);
    let verify_prefix = if failed && !ctx.rollback_on_verify_fail && changed_files == 0 {
        format!(
            "\n\nVerify [{} in {}ms] `{}` {}:\n",
            result.executed.status,
            result.executed.duration_ms,
            result.executed.display_cmd,
            EditEffects::None.text_tag()
        )
    } else if failed && !ctx.rollback_on_verify_fail {
        format!(
            "\n\nVerify [{} in {}ms] `{}` {}:\n",
            result.executed.status,
            result.executed.duration_ms,
            result.executed.display_cmd,
            EditEffects::Applied.text_tag()
        )
    } else {
        format!(
            "\n\nVerify [{} in {}ms] `{}`:\n",
            result.executed.status, result.executed.duration_ms, result.executed.display_cmd
        )
    };

    if failed
        && ctx.rollback_on_verify_fail
        && let Some(receipt) = ctx.commit_receipt.take()
    {
        let rollback_failures = {
            let tx_id = ctx.tx_id;
            let tx_scope = ctx.tx_scope.clone();
            let lock_paths = collect_plan_lock_paths(ctx.plans);
            let plans_bg = ctx.plans.to_vec();
            let conflicts_bg = ctx.conflicts.clone();
            let workspace_engine_bg = ctx.workspace_engine;
            let mutated_paths_bg = std::mem::take(&mut ctx.mutated_paths);
            tokio::task::spawn_blocking(move || {
                let _guard = exclusive_commit();
                let refs: Vec<&Path> = lock_paths.iter().map(PathBuf::as_path).collect();
                match acquire_for_paths_with_timeout(&refs, DEFAULT_LOCK_TIMEOUT) {
                    Ok(_file_locks) => {
                        if let Err(e) = crate::journal::verify_inline_rollback(
                            &plans_bg,
                            &receipt.created_dirs(),
                        ) {
                            return vec![RollbackFailure {
                                path: "checkpoint".into(),
                                reason: e,
                            }];
                        }
                        let failures =
                            rollback_committed_receipt(&receipt, &plans_bg, &conflicts_bg);
                        if failures.is_empty() {
                            crate::journal::Recorded::discard_for(tx_scope.as_ref(), tx_id);
                        }
                        if let Some(engine) = workspace_engine_bg
                            && !mutated_paths_bg.is_empty()
                        {
                            engine.notify_paths_mutated(&mutated_paths_bg);
                        }
                        failures
                    }
                    Err(lock_err) => vec![RollbackFailure {
                        path: "edit-lock".to_string(),
                        reason: lock_err,
                    }],
                }
            })
            .await
            .unwrap_or_else(|join_err| {
                vec![RollbackFailure {
                    path: "edit-lock".to_string(),
                    reason: format!("Failed to join edit lock task: {join_err}"),
                }]
            })
        };
        let written_count = ctx.plans.len().saturating_sub(ctx.no_op_count);
        let rollback_header = if rollback_failures.is_empty() {
            format!(
                "Verify failed — rolled back {written_count} file(s) to pre-edit state. {}",
                EditEffects::None.text_tag()
            )
        } else {
            format_incomplete_verify_rollback_header(
                &rollback_failures,
                (ctx.max_bytes / 2).max(128),
            )
        };
        let body_budget = ctx
            .max_bytes
            .saturating_sub(rollback_header.len() + verify_prefix.len())
            .max(128);
        let body =
            render_prepared_to_bytes(&result.executed.prepared, ctx.max_verify_chars, body_budget);
        let combined = format!("{rollback_header}{verify_prefix}{body}");
        if let Some(Ok(recording)) = recording {
            let mut observation =
                agyrs_verify::delta::observe(&result.executed, result.capture_truncated);
            if observation.status == "failed" {
                observation.status = "stale";
            }
            let _ = recording.finish(observation).await;
        }
        if ctx.log_read_enabled {
            let clipped = !result.executed.prepared.is_unclipped_render(&body)
                || combined.len() > ctx.max_bytes;
            *ctx.verify_log = Some((result, clipped));
        }
        let (effects, rollback, rollback_label) = if rollback_failures.is_empty() {
            (EditEffects::None, RollbackState::Completed, "completed")
        } else {
            (
                EditEffects::Unknown,
                RollbackState::Incomplete,
                "incomplete",
            )
        };
        let mut output = with_edit_state(
            clamp_output_to_bytes(ToolOutput::err(combined), ctx.max_bytes),
            effects,
            verify_status,
        );
        let data = output.structured_content.get_or_insert_default();
        data["tests"] = tests.into();
        data["rollback"] = rollback_label.into();
        return InlineVerifyOutcome {
            output,
            effects,
            rollback,
        };
    }

    let recording = match recording {
        Some(Ok(recording)) => Some(
            recording
                .finish(agyrs_verify::delta::observe(
                    &result.executed,
                    result.capture_truncated,
                ))
                .await,
        ),
        other => other.map(|_| Err("Recording unavailable".into())),
    };
    let verify_prefix = match recording {
        Some(Ok(receipt)) => format!("{verify_prefix}verify_delta: {receipt}\n"),
        Some(Err(_)) => format!("{verify_prefix}verify_delta: unavailable\n"),
        None => verify_prefix,
    };
    let (output, clipped) =
        render_forward_result(&ctx, &result.executed, &verify_prefix, ctx.max_bytes);
    if ctx.log_read_enabled {
        *ctx.verify_log = Some((result, clipped));
    }
    let effects = if changed_files == 0 {
        EditEffects::None
    } else {
        EditEffects::Applied
    };
    let mut output = with_edit_state(output, effects, verify_status);
    output.structured_content.get_or_insert_default()["tests"] = tests.into();
    InlineVerifyOutcome {
        output,
        effects,
        rollback: RollbackState::NotRun,
    }
}

pub(crate) fn with_log_reference(
    mut output: ToolOutput,
    mut result: VerifyResult,
    clipped: bool,
    max_bytes: usize,
) -> ToolOutput {
    let timed_out = result.executed.output.timed_out;
    let data = output.structured_content.get_or_insert_default();
    if !clipped
        && !result.capture_truncated
        && !timed_out
        && json_string_encoded_len(&output.text)
            + data.to_string().len()
            + MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES
            + 24
            <= max_bytes
    {
        return output;
    }
    let Some(log_id) = result.take_log_id() else {
        if timed_out {
            data["timed_out"] = true.into();
            data["exit_code"] = result.executed.output.exit_code.into();
        }
        return output;
    };
    let notice = format!("\nlog_id: {log_id}");
    data["log_id"] = log_id.into();
    data["timed_out"] = timed_out.into();
    data["exit_code"] = result.executed.output.exit_code.into();
    let remaining = max_bytes.saturating_sub(json_string_encoded_len(&notice) - 2);
    output = crate::render::format::fit_edit_receipt(output, remaining);
    output = clamp_tool_output_to_wire_bytes(output, remaining);
    if output.text.len() + notice.len() <= max_bytes {
        output.text.push_str(&notice);
    }
    output
}

fn render_forward_result(
    ctx: &InlineVerifyContext<'_>,
    executed: &ExecutedVerify,
    verify_prefix: &str,
    max_bytes: usize,
) -> (ToolOutput, bool) {
    let passed = executed.passed;
    let failed = !passed;
    let prepared = &executed.prepared;
    let cleanup_warnings: &[String] = ctx
        .commit_receipt
        .as_ref()
        .map(|r| r.cleanup_warnings.as_slice())
        .unwrap_or(&[]);
    let cleanup_section = render_cleanup_warnings_budgeted(cleanup_warnings, max_bytes);
    let warnings_section =
        render_syntax_warnings_budgeted(ctx.syntax_warnings, max_bytes, 25, 160, max_bytes / 3);
    let budget_after_warnings =
        max_bytes.saturating_sub(warnings_section.len() + cleanup_section.len());

    let effective_header = if failed {
        format!(
            "{} [VERIFY {} — fix before proceeding]",
            ctx.header, executed.status
        )
    } else {
        ctx.header.to_string()
    };
    let effective_applied_full = if failed {
        format!("{effective_header}\n{}", ctx.summary_lines.join("\n"))
    } else {
        ctx.applied_full.to_string()
    };

    let min_applied = format!(
        "{effective_header} ({}; list omitted to preserve verify diagnostics)",
        format_applied_summary_compact(ctx.summary_lines.len(), ctx.no_op_count, false)
    );
    let reserved_for_applied = if passed {
        effective_applied_full
            .len()
            .min(budget_after_warnings.saturating_sub(512))
    } else {
        let min_badge_floor = effective_header
            .len()
            .min(budget_after_warnings.saturating_sub(128));
        effective_applied_full
            .len()
            .min(min_applied.len())
            .max(min_badge_floor)
    };
    let raw_avail_verify_bytes =
        budget_after_warnings.saturating_sub(reserved_for_applied + verify_prefix.len());
    let max_verify_body_bytes = if warnings_section.is_empty() {
        raw_avail_verify_bytes.max(256)
    } else {
        raw_avail_verify_bytes.max(128)
    };

    let formatted = render_prepared_to_bytes(prepared, ctx.max_verify_chars, max_verify_body_bytes);
    let verify_section = format!("{verify_prefix}{formatted}");
    let header_floor = effective_header
        .len()
        .min(budget_after_warnings / 2)
        .max(64);
    let applied_section = compact_summary_lines_to_bytes(
        &effective_header,
        ctx.summary_lines,
        ctx.no_op_count,
        budget_after_warnings
            .saturating_sub(verify_section.len())
            .max(header_floor),
        false,
        SummaryOmitReason::Verify,
    );

    let mut combined =
        format!("{applied_section}{verify_section}{warnings_section}{cleanup_section}");
    if ctx.show_diff {
        let rem_for_diff = max_bytes.saturating_sub(combined.len());
        if rem_for_diff >= 120 {
            let fitted_diff =
                build_plans_diff_section(ctx.plans, rem_for_diff, ctx.mcp_response, &combined);
            if !fitted_diff.is_empty() {
                combined = format!(
                    "{applied_section}{fitted_diff}{verify_section}{warnings_section}{cleanup_section}"
                );
            }
        }
    }

    let sig_hint = format_sig_impact_hint(
        ctx.sig_deltas,
        false,
        max_bytes.saturating_sub(combined.len()),
    );
    combined.push_str(&sig_hint);

    let clipped = !prepared.is_unclipped_render(&formatted) || combined.len() > max_bytes;

    // Edits have already committed atomically; report verify status inline with is_error = false
    // so callers never misinterpret a failed check as an aborted edit and retry blindly.
    (
        clamp_output_to_bytes(ToolOutput::ok(combined), max_bytes),
        clipped,
    )
}
