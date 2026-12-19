//! Phase 3 output rendering, unified diff formatting, and post-commit inline verification.

pub(crate) mod diff;
pub(crate) mod format;
pub(crate) mod inline_verify;

use crate::plan::sig_impact::{ExportedSigDelta, format_sig_impact_hint};
use crate::plan::syntax_check::SyntaxWarningEntry;
use crate::render::diff::build_plans_diff_section;
use crate::render::format::{
    SummaryOmitReason, compact_summary_lines_to_bytes, format_cleanup_warnings_section,
    format_syntax_warnings_section,
};
use crate::types::PlannedWrite;
use agyrs_core::ToolOutput;
use agyrs_core::budget::{clamp_output_to_bytes, truncate_with_byte_notice};

pub(crate) struct SuccessFormatParams<'a> {
    pub(crate) dry_run: bool,
    pub(crate) show_diff: bool,
    pub(crate) mcp_response: bool,
    pub(crate) plans: &'a [PlannedWrite],
    pub(crate) header: &'a str,
    pub(crate) applied_full: &'a str,
    pub(crate) summary_lines: &'a [String],
    pub(crate) no_op_count: usize,
    pub(crate) syntax_warnings: &'a [SyntaxWarningEntry],
    pub(crate) sig_deltas: &'a [ExportedSigDelta],
    pub(crate) cleanup_warnings: &'a [String],
    pub(crate) max_bytes: usize,
}

pub(crate) fn render_cleanup_warnings_budgeted(warnings: &[String], max_bytes: usize) -> String {
    if warnings.is_empty() {
        return String::new();
    }
    let cap = (max_bytes / 4).max(160).min(max_bytes);
    format_cleanup_warnings_section(warnings, cap)
}

pub(crate) fn render_syntax_warnings_budgeted(
    warnings: &[SyntaxWarningEntry],
    max_bytes: usize,
    share_pct: usize,
    min_budget: usize,
    upper_cap: usize,
) -> String {
    if warnings.is_empty() {
        return String::new();
    }
    let warnings_budget =
        ((max_bytes * share_pct) / 100).clamp(min_budget.min(upper_cap), upper_cap);
    format_syntax_warnings_section(warnings, warnings_budget)
}

fn finish_ok_with_sig_hint(
    mut text: String,
    sig_deltas: &[ExportedSigDelta],
    max_bytes: usize,
) -> ToolOutput {
    let sig_hint = format_sig_impact_hint(sig_deltas, max_bytes.saturating_sub(text.len()));
    text.push_str(&sig_hint);
    clamp_output_to_bytes(ToolOutput::ok(text), max_bytes)
}

pub(crate) fn format_success_without_verify(params: &SuccessFormatParams<'_>) -> ToolOutput {
    let cleanup_section =
        render_cleanup_warnings_budgeted(params.cleanup_warnings, params.max_bytes);
    let body_budget = params
        .max_bytes
        .saturating_sub(cleanup_section.len())
        .max(64);
    if !params.show_diff {
        if params.syntax_warnings.is_empty() {
            let applied = truncate_with_byte_notice(params.applied_full, body_budget);
            return finish_ok_with_sig_hint(
                format!("{applied}{cleanup_section}"),
                params.sig_deltas,
                params.max_bytes,
            );
        }
        let header_floor = params.header.len().min(body_budget / 2) + 32;
        let warnings_upper = body_budget.saturating_sub(header_floor);
        let warnings_section = render_syntax_warnings_budgeted(
            params.syntax_warnings,
            body_budget,
            40,
            160,
            warnings_upper,
        );
        let applied_budget = body_budget.saturating_sub(warnings_section.len()).max(64);
        let applied_section = if params.applied_full.len() <= applied_budget {
            params.applied_full.to_string()
        } else {
            compact_summary_lines_to_bytes(
                params.header,
                params.summary_lines,
                params.no_op_count,
                applied_budget,
                params.dry_run,
                SummaryOmitReason::SyntaxWarnings,
            )
        };
        return finish_ok_with_sig_hint(
            format!("{applied_section}{warnings_section}{cleanup_section}"),
            params.sig_deltas,
            params.max_bytes,
        );
    }

    let header_floor = params.header.len().min(body_budget / 2) + 32;
    let warnings_upper = body_budget.saturating_sub(header_floor);
    let warnings_section = render_syntax_warnings_budgeted(
        params.syntax_warnings,
        body_budget,
        30,
        160,
        warnings_upper,
    );
    let budget_without_warnings = body_budget.saturating_sub(warnings_section.len());

    let applied_section = compact_summary_lines_to_bytes(
        params.header,
        params.summary_lines,
        params.no_op_count,
        ((budget_without_warnings * 4) / 10).max(128),
        params.dry_run,
        SummaryOmitReason::Diff,
    );
    let chosen_applied = if params.applied_full.len() <= budget_without_warnings.saturating_sub(256)
    {
        params.applied_full.to_string()
    } else {
        applied_section
    };
    let rem_for_diff = budget_without_warnings.saturating_sub(chosen_applied.len());
    let fitted_diff = if rem_for_diff >= 120 {
        build_plans_diff_section(
            params.plans,
            rem_for_diff,
            params.mcp_response,
            &chosen_applied,
        )
    } else {
        String::new()
    };
    finish_ok_with_sig_hint(
        format!("{chosen_applied}{fitted_diff}{warnings_section}{cleanup_section}"),
        params.sig_deltas,
        params.max_bytes,
    )
}
