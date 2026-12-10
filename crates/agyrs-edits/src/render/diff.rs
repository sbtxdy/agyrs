//! Compact unified diff generation powered by `similar::TextDiff`.

use crate::types::{PlanKind, PlannedWrite};
use agyrs_core::budget::{TruncateMode, fit_sections_to_byte_budget};
use agyrs_core::encoding::normalize_crlf_cow;
use rayon::prelude::*;
use similar::TextDiff;

const LARGE_WHOLE_FILE_DIFF_LINES: usize = 60;
const LARGE_WHOLE_FILE_DIFF_BYTES: usize = 2_400;
const LARGE_WHOLE_FILE_PREVIEW_LINES: usize = 16;

fn build_compact_unified_diff(
    old_text: &str,
    new_text: &str,
    old_label: &str,
    new_label: &str,
) -> String {
    let old_norm = normalize_crlf_cow(old_text);
    let new_norm = normalize_crlf_cow(new_text);
    if old_norm == new_norm {
        return String::new();
    }
    let diff = TextDiff::from_lines(old_norm.as_ref(), new_norm.as_ref());
    let mut rendered = diff
        .unified_diff()
        .context_radius(2)
        .missing_newline_hint(false)
        .header(old_label, new_label)
        .to_string();
    while rendered.ends_with('\n') {
        rendered.pop();
    }
    rendered
}

fn format_compact_whole_file_diff(
    text: &str,
    old_label: &str,
    new_label: &str,
    is_created: bool,
) -> String {
    let norm = normalize_crlf_cow(text);
    let trimmed = norm.strip_suffix('\n').unwrap_or(norm.as_ref());
    let lines: Vec<&str> = if trimmed.is_empty() {
        Vec::new()
    } else {
        trimmed.split('\n').collect()
    };

    if lines.len() <= LARGE_WHOLE_FILE_DIFF_LINES && text.len() <= LARGE_WHOLE_FILE_DIFF_BYTES {
        return if is_created {
            build_compact_unified_diff("", norm.as_ref(), old_label, new_label)
        } else {
            build_compact_unified_diff(norm.as_ref(), "", old_label, new_label)
        };
    }

    let sigil = if is_created { '+' } else { '-' };
    let kind = if is_created { "created" } else { "deleted" };
    let range_hdr = if is_created {
        format!("@@ -0,0 +1,{} @@", lines.len())
    } else {
        format!("@@ -1,{} +0,0 @@", lines.len())
    };
    let mut out = vec![
        format!("--- {old_label}"),
        format!("+++ {new_label}"),
        range_hdr,
    ];
    for &line in lines.iter().take(LARGE_WHOLE_FILE_PREVIEW_LINES) {
        out.push(format!("{sigil}{line}"));
    }
    let omitted = lines.len().saturating_sub(LARGE_WHOLE_FILE_PREVIEW_LINES);
    if omitted > 0 {
        out.push(format!(
            "... (+{omitted} more {kind} lines omitted; total {} lines)",
            lines.len()
        ));
    }
    out.join("\n")
}

fn build_plan_diff_block(p: &PlannedWrite) -> Option<String> {
    if p.is_no_op {
        return None;
    }
    match p.kind {
        PlanKind::Delete => {
            if let Some(old_text) = p.diff_old_text.as_deref() {
                let d = format_compact_whole_file_diff(
                    old_text,
                    &format!("a/{}", p.rel_path),
                    "/dev/null",
                    false,
                );
                (!d.is_empty()).then_some(d)
            } else {
                Some(format!(
                    "--- a/{}\n+++ /dev/null\n(binary or symlink deleted)",
                    p.rel_path
                ))
            }
        }
        PlanKind::Rename => {
            let rename_rel = p.rename_rel_path.as_deref().unwrap_or(&p.rel_path);
            let header = format!("rename from {}\nrename to {rename_rel}", p.rel_path);
            if let (Some(old_text), Some(new_text)) =
                (p.diff_old_text.as_deref(), p.diff_new_text.as_deref())
                && old_text != new_text
            {
                let d = build_compact_unified_diff(
                    old_text,
                    new_text,
                    &format!("a/{}", p.rel_path),
                    &format!("b/{rename_rel}"),
                );
                if !d.is_empty() {
                    Some(format!("{header}\n{d}"))
                } else {
                    Some(header)
                }
            } else {
                Some(header)
            }
        }
        PlanKind::Write => {
            if p.created {
                let text = p.diff_new_text.as_deref().unwrap_or("");
                let d = format_compact_whole_file_diff(
                    text,
                    "/dev/null",
                    &format!("b/{}", p.rel_path),
                    true,
                );
                (!d.is_empty()).then_some(d)
            } else if let (Some(old_text), Some(new_text)) =
                (p.diff_old_text.as_deref(), p.diff_new_text.as_deref())
            {
                let d = build_compact_unified_diff(
                    old_text,
                    new_text,
                    &format!("a/{}", p.rel_path),
                    &format!("b/{}", p.rel_path),
                );
                (!d.is_empty()).then_some(d)
            } else {
                None
            }
        }
    }
}

pub(crate) fn build_plans_diff_section(plans: &[PlannedWrite], max_diff_bytes: usize) -> String {
    let prefix = "\n\nDiff:\n";
    let body_budget = max_diff_bytes.saturating_sub(prefix.len());
    if body_budget < 64 {
        return String::new();
    }
    let active_count = plans.iter().filter(|p| !p.is_no_op).count();
    if active_count == 0 {
        return String::new();
    }

    let blocks: Vec<String> = if active_count >= 4 {
        plans.par_iter().filter_map(build_plan_diff_block).collect()
    } else {
        plans.iter().filter_map(build_plan_diff_block).collect()
    };

    if blocks.is_empty() {
        return String::new();
    }
    let fitted = fit_sections_to_byte_budget(
        &blocks,
        body_budget,
        body_budget,
        "\n\n",
        TruncateMode::Head,
    );
    if fitted.is_empty() {
        String::new()
    } else {
        format!("{prefix}{fitted}")
    }
}

/// Builds a bounded `ui_card` payload for `apply_edits` dry-run/preview cards (`<= 48 KiB`).
pub(crate) fn build_apply_edits_ui_card(
    plans: &[PlannedWrite],
    dry_run: bool,
    tx_id: Option<u64>,
) -> serde_json::Value {
    const MAX_CARD_FILES: usize = 40;
    const MAX_FILE_DIFF_BYTES: usize = 6 * 1024;
    const MAX_CARD_TOTAL_BYTES: usize = 44 * 1024;

    let total = plans.len();
    let unchanged = plans.iter().filter(|p| p.is_no_op).count();
    let changed = total.saturating_sub(unchanged);
    let mut files = Vec::new();
    let mut used_bytes = 0usize;
    let mut card_truncated = false;

    for plan in plans.iter().filter(|p| !p.is_no_op) {
        if files.len() >= MAX_CARD_FILES || used_bytes >= MAX_CARD_TOTAL_BYTES {
            card_truncated = true;
            break;
        }
        let status = match plan.kind {
            PlanKind::Delete => "deleted",
            PlanKind::Rename => "renamed",
            PlanKind::Write if plan.created => "created",
            PlanKind::Write => "modified",
        };
        let raw_diff = build_plan_diff_block(plan).unwrap_or_default();
        let rem = MAX_CARD_TOTAL_BYTES
            .saturating_sub(used_bytes)
            .min(MAX_FILE_DIFF_BYTES);
        let (diff, file_truncated) = if raw_diff.len() > rem {
            (
                agyrs_core::budget::truncate_with_byte_notice(&raw_diff, rem),
                true,
            )
        } else {
            (raw_diff, false)
        };
        used_bytes = used_bytes.saturating_add(diff.len());
        files.push(serde_json::json!({
            "path": plan.rel_path,
            "rename_to": plan.rename_rel_path,
            "status": status,
            "hunks": plan.hunk_count,
            "line_delta": plan.line_delta,
            "diff": diff,
            "truncated": file_truncated,
        }));
    }

    serde_json::json!({
        "kind": "apply_edits_preview",
        "dry_run": dry_run,
        "tx_id": tx_id.map(|id| format!("t{id:03}")),
        "summary": {
            "total": total,
            "changed": changed,
            "unchanged": unchanged,
        },
        "files": files,
        "truncated": card_truncated,
    })
}
