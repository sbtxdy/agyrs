//! Result summary, error bullet packing, best-effort partial output, and write-failure formatting.

use crate::commit::{CommitWriteError, RollbackFailure};
use crate::plan::syntax_check::SyntaxWarningEntry;
use crate::types::{EditEffects, MergedEditEntry, PlanOp, PlannedWrite};
use agyrs_core::ToolOutput;
use agyrs_core::args::{CorruptedItem, format_corrupted_array_error};
use agyrs_core::budget::{
    MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES, clamp_output_to_bytes, fit_sections,
    json_string_encoded_len, truncate_with_byte_notice,
};

pub(crate) fn corrupted_edits_error(items: &[CorruptedItem], max_bytes: usize) -> ToolOutput {
    let heading = format!(
        "Validation failed (0 files modified) {}",
        EditEffects::None.text_tag()
    );
    let text = format_corrupted_array_error(
        &heading,
        "apply_edits",
        items,
        "fix the listed edits[] or hunks[] entries using the expected JSON types, then resubmit the complete batch in one apply_edits call.",
    );
    clamp_output_to_bytes(ToolOutput::err(text), max_bytes)
}

pub(crate) fn format_error_bullets_within_bytes(
    heading: &str,
    errors: &[String],
    max_bytes: usize,
) -> String {
    let full = format!("{heading}\n- {}", errors.join("\n- "));
    if full.len() <= max_bytes {
        return full;
    }
    let heading_prefix = format!("{heading}\n");
    let avail_bytes = max_bytes.saturating_sub(heading_prefix.len());
    if avail_bytes <= 64 || errors.len() <= 1 {
        return truncate_with_byte_notice(&full, max_bytes);
    }
    let bullets: Vec<String> = errors.iter().map(|e| format!("- {e}")).collect();
    let fitted = fit_sections(&bullets, avail_bytes, avail_bytes, "\n");
    let assembled = format!("{heading_prefix}{fitted}");
    if assembled.len() <= max_bytes {
        assembled
    } else {
        truncate_with_byte_notice(&assembled, max_bytes)
    }
}

fn format_applied_counts(
    total_count: usize,
    no_op_count: usize,
    dry_run: bool,
    with_unit: bool,
) -> String {
    let unit = if with_unit { " file(s)" } else { "" };
    if dry_run {
        if no_op_count > 0 {
            format!("{total_count}{unit} valid ({no_op_count} unchanged)")
        } else {
            format!("{total_count}{unit} valid")
        }
    } else {
        let written = total_count.saturating_sub(no_op_count);
        if no_op_count > 0 {
            format!("{written}{unit} written, {no_op_count} unchanged")
        } else {
            format!("{written}{unit} written")
        }
    }
}

pub(crate) fn format_applied_summary_compact(
    total_count: usize,
    no_op_count: usize,
    dry_run: bool,
) -> String {
    format_applied_counts(total_count, no_op_count, dry_run, true)
}

pub(crate) fn pack_lines_within_bytes(
    prefix: &str,
    lines: &[String],
    max_bytes: usize,
    make_omit_notice: impl Fn(usize) -> String,
) -> Option<String> {
    let mut kept: Vec<&str> = Vec::new();
    let mut used_bytes = prefix.len();
    for (i, line) in lines.iter().enumerate() {
        let remaining = lines.len() - (i + 1);
        let omit_len = if remaining > 0 {
            make_omit_notice(remaining).len()
        } else {
            0
        };
        let line_bytes = usize::from(!kept.is_empty()) + line.len();
        if used_bytes + line_bytes + omit_len > max_bytes {
            break;
        }
        kept.push(line.as_str());
        used_bytes += line_bytes;
    }
    if kept.is_empty() {
        return None;
    }
    let omitted = lines.len() - kept.len();
    let suffix = if omitted > 0 {
        make_omit_notice(omitted)
    } else {
        String::new()
    };
    Some(format!("{prefix}{}{suffix}", kept.join("\n")))
}

fn pack_summary_lines_to_bytes(
    prefix: &str,
    summary_lines: &[String],
    total_phrase: &str,
    max_bytes: usize,
    dry_run: bool,
) -> Option<String> {
    let verb = if dry_run { "validated" } else { "applied" };
    pack_lines_within_bytes(prefix, summary_lines, max_bytes, |rem| {
        format!("\n... (+{rem} more {verb} file(s) omitted; total {total_phrase})")
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SummaryOmitReason {
    Diff,
    Verify,
    SyntaxWarnings,
}

pub(crate) fn compact_summary_lines_to_bytes(
    header: &str,
    summary_lines: &[String],
    no_op_count: usize,
    max_bytes: usize,
    dry_run: bool,
    omit_reason: SummaryOmitReason,
) -> String {
    let full = format!("{header}\n{}", summary_lines.join("\n"));
    if full.len() <= max_bytes {
        return full;
    }
    let count_summary = format_applied_summary_compact(summary_lines.len(), no_op_count, dry_run);
    let total_phrase = format_applied_counts(summary_lines.len(), no_op_count, dry_run, false);
    if let Some(packed) = pack_summary_lines_to_bytes(
        &format!("{header}\n"),
        summary_lines,
        &total_phrase,
        max_bytes,
        dry_run,
    ) {
        return packed;
    }
    let omit_reason_str = match omit_reason {
        SummaryOmitReason::Verify => "list omitted to preserve verify diagnostics",
        SummaryOmitReason::Diff => "list omitted to preserve diff output",
        SummaryOmitReason::SyntaxWarnings => "list omitted to preserve syntax warnings",
    };
    let minimal = format!("{header} ({count_summary}; {omit_reason_str})");
    if minimal.len() <= max_bytes {
        minimal
    } else {
        truncate_with_byte_notice(&minimal, max_bytes)
    }
}

fn failed_entries<'a>(
    entries: &'a [MergedEditEntry],
    plans: &[PlannedWrite],
) -> Vec<&'a MergedEditEntry> {
    // A delete and a create can share a path but have different outcomes.
    entries
        .iter()
        .filter(|entry| {
            !plans
                .iter()
                .any(|plan| plan.request_indices == entry.request_indices)
        })
        .collect()
}

struct FailedEditLine<'a> {
    index: Option<usize>,
    path: Option<&'a str>,
    error: &'a str,
}

fn failed_edit_lines<'a>(
    errors: &'a [String],
    entries: &[&'a MergedEditEntry],
) -> Vec<FailedEditLine<'a>> {
    let mut lines = Vec::new();
    for error in errors {
        let matched = entries
            .iter()
            .flat_map(|entry| {
                std::iter::once(entry.rel_path.as_str())
                    .chain(entry.rename_rel_path.as_deref())
                    .map(move |path| (entry, path))
            })
            .filter(|(_, path)| {
                error
                    .strip_prefix(*path)
                    .is_some_and(|rest| rest.starts_with([':', ' ']))
            })
            .max_by_key(|(_, path)| path.len());
        if let Some((entry, path)) = matched {
            for &index in &entry.request_indices {
                lines.push(FailedEditLine {
                    index: Some(index),
                    path: Some(path),
                    error,
                });
            }
        } else {
            lines.push(FailedEditLine {
                index: None,
                path: None,
                error,
            });
        }
    }
    lines.sort_by_key(|line| line.index.unwrap_or(usize::MAX));
    lines
}

fn short_failure_reason(error: &str, rel_path: &str) -> String {
    let remainder = error.strip_prefix(rel_path).unwrap_or(error);
    let first_line = remainder
        .trim_start_matches([':', ' '])
        .split('\n')
        .next()
        .unwrap_or(remainder)
        .trim();
    let detail = if let Some((_, rest)) = first_line.split_once(": ")
        && rest.starts_with("target ")
    {
        rest
    } else {
        first_line
    };
    let short = detail.split_once(". ").map_or(detail, |(first, _)| first);
    short.trim().to_owned()
}

fn compact_failed_edit_lines(
    heading: &str,
    lines: &[FailedEditLine<'_>],
    max_bytes: usize,
) -> String {
    if lines.is_empty() {
        return heading.to_owned();
    }

    let compact_rows: Vec<(String, String)> = lines
        .iter()
        .map(|line| {
            let reason = short_failure_reason(line.error, line.path.unwrap_or_default());
            let Some(index) = line.index else {
                return (String::new(), reason);
            };
            let path = line.path.and_then(|path| path.rsplit('/').next());
            let prefix = match path {
                Some(path) if reason.chars().next().is_some_and(|ch| ch.is_ascii_digit()) => {
                    format!("edits[{index}] {path}:")
                }
                Some(path) => format!("edits[{index}] {path}: "),
                None => format!("edits[{index}]: "),
            };
            (prefix, reason)
        })
        .collect();

    let mut kept = compact_rows.len();
    let (fixed_bytes, omitted_note) = loop {
        let omitted = compact_rows.len() - kept;
        let omitted_note = if omitted == 0 {
            String::new()
        } else {
            format!("\n... (+{omitted} failed edit(s) omitted)")
        };
        let prefixes_bytes = compact_rows
            .iter()
            .take(kept)
            .map(|(prefix, _)| prefix.len())
            .sum::<usize>()
            + kept.saturating_sub(1);
        let fixed_bytes = heading.len() + 1 + prefixes_bytes + omitted_note.len();
        if fixed_bytes <= max_bytes || kept == 0 {
            break (fixed_bytes, omitted_note);
        }
        kept -= 1;
    };
    if fixed_bytes > max_bytes {
        return truncate_with_byte_notice(heading, max_bytes);
    }

    let reason_budget = max_bytes.saturating_sub(fixed_bytes) / kept.max(1);
    let rows: Vec<String> = compact_rows
        .iter()
        .take(kept)
        .map(|(prefix, reason)| {
            let reason = if reason.len() <= reason_budget {
                reason.clone()
            } else if reason_budget >= 3 {
                agyrs_core::budget::truncate_with_byte_marker(reason, reason_budget, "...")
            } else {
                String::new()
            };
            format!("{prefix}{reason}")
        })
        .collect();
    format!("{heading}\n{}{omitted_note}", rows.join("\n"))
}

fn common_failure_directory(lines: &[FailedEditLine<'_>]) -> Option<String> {
    let paths: Vec<Vec<&str>> = lines
        .iter()
        .filter_map(|line| line.path)
        .map(|path| path.split('/').collect())
        .collect();
    let first = paths.first()?;
    let common_count = (0..first.len().saturating_sub(1))
        .take_while(|&index| paths.iter().all(|path| path.get(index) == first.get(index)))
        .count();
    (common_count > 0).then(|| format!("Directory prefix: {}/", first[..common_count].join("/")))
}

pub(crate) fn format_best_effort_failure_list(
    heading: &str,
    errors: &[String],
    entries: &[MergedEditEntry],
    plans: &[PlannedWrite],
    max_bytes: usize,
) -> String {
    let lines = failed_edit_lines(errors, &failed_entries(entries, plans));
    let mut full = heading.to_owned();
    for line in &lines {
        full.push('\n');
        if let Some(index) = line.index {
            full.push_str(&format!("edits[{index}] "));
        }
        full.push_str(line.error);
        if full.len() > max_bytes {
            break;
        }
    }
    if full.len() <= max_bytes {
        return full;
    }
    let compact = compact_failed_edit_lines(heading, &lines, max_bytes);
    if let Some(directory) = common_failure_directory(&lines) {
        let with_directory = format!("{compact}\n{directory}");
        if with_directory.len() <= max_bytes {
            return with_directory;
        }
    }
    compact
}

pub(crate) fn format_best_effort_abort_result(
    errors: &[String],
    entries: &[crate::types::MergedEditEntry],
    max_bytes: usize,
) -> ToolOutput {
    let heading = format!(
        "Edit aborted (0 files modified) {}:",
        EditEffects::None.text_tag()
    );
    let text = format_best_effort_failure_list(&heading, errors, entries, &[], max_bytes);
    clamp_output_to_bytes(ToolOutput::err(text), max_bytes)
}

pub(crate) struct PartialResultParams<'a> {
    pub(crate) partial_header: &'a str,
    pub(crate) errors: &'a [String],
    pub(crate) entries: &'a [MergedEditEntry],
    pub(crate) plans: &'a [PlannedWrite],
    pub(crate) summary_lines: &'a [String],
    pub(crate) no_op_count: usize,
    pub(crate) dry_run: bool,
    pub(crate) verify_skipped: bool,
    pub(crate) max_bytes: usize,
}

pub(crate) fn format_best_effort_partial_result(params: &PartialResultParams<'_>) -> String {
    let (failed_heading, success_heading) = if params.dry_run {
        ("Failed:", "Validated:")
    } else {
        ("Failed:", "Applied:")
    };
    let failed_full = format_best_effort_failure_list(
        failed_heading,
        params.errors,
        params.entries,
        params.plans,
        params.max_bytes,
    );
    let applied_full = format!("{success_heading}\n{}", params.summary_lines.join("\n"));
    let verify_note = if params.verify_skipped {
        "Verify skipped because failed file(s) remain; fix only the failed file(s) and re-run verify."
    } else {
        ""
    };

    let join_sections = |failed_text: &str, applied_text: &str| -> String {
        let mut parts = vec![params.partial_header, failed_text, applied_text];
        if !verify_note.is_empty() {
            parts.push(verify_note);
        }
        parts.join("\n\n")
    };

    let full_text = join_sections(&failed_full, &applied_full);
    if full_text.len() <= params.max_bytes {
        return full_text;
    }

    let count_summary = format_applied_summary_compact(
        params.summary_lines.len(),
        params.no_op_count,
        params.dry_run,
    );
    let total_phrase = format_applied_counts(
        params.summary_lines.len(),
        params.no_op_count,
        params.dry_run,
        false,
    );
    let minimal_applied = format!(
        "{success_heading} {count_summary} (list omitted to preserve failure diagnostics)."
    );

    let fixed_bytes = params.partial_header.len()
        + 4
        + if verify_note.is_empty() {
            0
        } else {
            2 + verify_note.len()
        };
    let max_failed_bytes = params
        .max_bytes
        .saturating_sub(fixed_bytes + applied_full.len().min(minimal_applied.len()))
        .max(256);
    let failed_section = format_best_effort_failure_list(
        failed_heading,
        params.errors,
        params.entries,
        params.plans,
        max_failed_bytes,
    );

    let rem_applied = params
        .max_bytes
        .saturating_sub(fixed_bytes + failed_section.len());
    let applied_section = if rem_applied >= applied_full.len() {
        applied_full
    } else {
        pack_summary_lines_to_bytes(
            &format!("{success_heading}\n"),
            params.summary_lines,
            &total_phrase,
            rem_applied,
            params.dry_run,
        )
        .unwrap_or(minimal_applied)
    };

    let assembled = join_sections(&failed_section, &applied_section);
    if assembled.len() <= params.max_bytes {
        assembled
    } else {
        truncate_with_byte_notice(&assembled, params.max_bytes)
    }
}

pub(crate) fn add_partial_paths(
    out: &mut ToolOutput,
    entries: &[crate::types::MergedEditEntry],
    plans: &[PlannedWrite],
    dry_run: bool,
    max_bytes: usize,
) {
    let data = out.structured_content.as_mut().expect("edit state");
    let applied: Vec<_> = plans
        .iter()
        .filter(|p| !dry_run && !p.is_no_op)
        .map(|p| (&p.rel_path, &p.request_indices))
        .collect();
    let failed: Vec<_> = failed_entries(entries, plans)
        .into_iter()
        .map(|entry| (&entry.rel_path, &entry.request_indices))
        .collect();
    // Even if file names exceed the wire budget, every request can be
    // identified by its zero-based position in the original edits array.
    let mut path_budget = max_bytes / 3;
    for (key, index_key, paths) in [
        ("failed_paths", "failed_edit_indices", failed),
        ("applied_paths", "applied_edit_indices", applied),
    ] {
        let indices: Vec<_> = paths
            .iter()
            .flat_map(|(_, indices)| indices.iter())
            .copied()
            .collect();
        data[index_key] = serde_json::json!(indices);
        let mut kept = Vec::new();
        for (path, _) in &paths {
            let size =
                serde_json::to_string(path).map_or(usize::MAX, |s| s.len().saturating_add(1));
            if size > path_budget {
                break;
            }
            path_budget -= size;
            kept.push(path);
        }
        if kept.len() < paths.len() {
            data[format!("{key}_omitted")] = (paths.len() - kept.len()).into();
        }
        data[key] = serde_json::json!(kept);
    }
}

pub(crate) fn fit_edit_receipt(mut output: ToolOutput, max_bytes: usize) -> ToolOutput {
    let Some(data) = output.structured_content.as_mut() else {
        return output;
    };
    if data.get("failed_edit_indices").is_none()
        && data.get("file_locks").is_none()
        && data.get("log_id").is_none()
    {
        return output;
    }
    let budget = max_bytes.saturating_sub(MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES + 24 + 128);
    for key in [
        "file_locks",
        "applied_paths",
        "failed_paths",
        "revisions",
        "revisions_by_index",
    ] {
        if data.get(key).is_none() {
            continue;
        }
        if data.to_string().len() <= budget {
            break;
        }
        let Some(value) = data.as_object_mut().and_then(|obj| obj.remove(key)) else {
            continue;
        };
        let (omitted, count) = match value {
            serde_json::Value::Object(map) => ("revisions_omitted".to_owned(), map.len()),
            serde_json::Value::Array(items) => (format!("{key}_omitted"), items.len()),
            _ => continue,
        };
        data[&omitted] = (data[&omitted].as_u64().unwrap_or_default() + count as u64).into();
    }
    output
}

fn committed_revision(plan: &PlannedWrite) -> Option<String> {
    if plan.is_delete() || (plan.is_rename() && plan.source.bytes().is_none()) {
        return None;
    }
    revision_from_bytes(&plan.new_bytes, &plan.rel_path)
}

fn revision_from_bytes(bytes: &[u8], path: &str) -> Option<String> {
    // Hash the actual encoded result. For ordinary UTF-8 files this borrows
    // the output directly and allocates only when normalizing CRLF.
    if !bytes.contains(&0)
        && let Ok(text) = std::str::from_utf8(bytes)
    {
        let body = text.strip_prefix('\u{feff}').unwrap_or(text);
        return Some(agyrs_core::rev::content_rev(
            &agyrs_core::encoding::normalize_crlf_cow(body),
        ));
    }
    let decoded = agyrs_core::encoding::decode_text_buffer_with_gb_fallback(
        bytes,
        path,
        agyrs_core::encoding::RequestedEncoding::Auto,
        true,
    )
    .ok()?;
    Some(agyrs_core::rev::content_rev(
        &agyrs_core::encoding::normalize_crlf_cow(&decoded.raw_content),
    ))
}

fn format_plan_summary(p: &PlannedWrite, rev: Option<&str>) -> String {
    let revision_suffix = rev
        .map(|value| format!(" [rev:{value}]"))
        .unwrap_or_default();
    let notes_suffix: String = p
        .match_notes
        .iter()
        .map(|note| format!(" [{note}]"))
        .collect();
    if p.is_no_op {
        return format!(
            "- {}: unchanged (no-op: replacement identical to target){notes_suffix}{revision_suffix}",
            p.rel_path
        );
    }
    let delta = p.line_delta;
    let matches = p.hunk_count;
    let plural = if matches == 1 { "" } else { "es" };
    match &p.op {
        PlanOp::Delete => format!(
            "- {}: deleted, lines {delta:+}{revision_suffix}",
            p.rel_path
        ),
        PlanOp::CaseOnlyRename { .. } | PlanOp::MoveRename(_) => {
            let dest = p.effective_rel_path();
            let hunk_part = if matches > 0 {
                format!(" + updated ({matches} match{plural}{notes_suffix}), lines {delta:+}")
            } else {
                String::new()
            };
            format!(
                "- {} -> {dest}: renamed{hunk_part}{revision_suffix}",
                p.rel_path
            )
        }
        PlanOp::Write { created } => {
            let action = if *created {
                "created".to_string()
            } else {
                format!("updated ({matches} match{plural})")
            };
            format!(
                "- {}: {action}{notes_suffix}, lines {delta:+}{revision_suffix}",
                p.rel_path
            )
        }
    }
}

#[derive(Default)]
pub(crate) struct CommittedRevisions {
    paths: serde_json::Map<String, serde_json::Value>,
    indices: serde_json::Map<String, serde_json::Value>,
    omitted: usize,
}

impl CommittedRevisions {
    pub(crate) fn attach(self, data: &mut serde_json::Value) {
        if !self.paths.is_empty() {
            data["revisions"] = self.paths.into();
        }
        if !self.indices.is_empty() {
            data["revisions_by_index"] = self.indices.into();
        }
        if self.omitted > 0 {
            data["revisions_omitted"] = self.omitted.into();
        }
    }
}

pub(crate) fn format_plan_summary_lines(
    plans: &[PlannedWrite],
    dry_run: bool,
    max_bytes: usize,
    revisions: &mut CommittedRevisions,
) -> Vec<String> {
    let mut budget = max_bytes / 3;
    let mut pending = plans
        .iter()
        .filter(|plan| !plan.is_no_op && !plan.is_delete())
        .count();
    let mut lines = Vec::with_capacity(plans.len());
    for plan in plans {
        let rev = if dry_run {
            plan.source
                .bytes()
                .and_then(|bytes| revision_from_bytes(bytes, &plan.rel_path))
        } else {
            committed_revision(plan)
        };
        lines.push(format_plan_summary(plan, rev.as_deref()));
        if dry_run || plan.is_no_op || plan.is_delete() {
            continue;
        }
        pending -= 1;
        let Some(rev) = rev else { continue };
        let path = plan.effective_rel_path();
        let path_cost = json_string_encoded_len(path) + rev.len() + 4;
        let index_cost = rev.len() + 8;
        if path_cost + index_cost * pending <= budget {
            revisions.paths.insert(path.to_owned(), rev.into());
            budget -= path_cost;
        } else if let Some(index) = plan.request_indices.first()
            && index_cost <= budget
        {
            revisions.indices.insert(index.to_string(), rev.into());
            budget -= index_cost;
        } else {
            revisions.omitted += 1;
        }
    }
    lines
}

pub(crate) fn format_abort_result(
    errors: &[String],
    best_effort: bool,
    max_bytes: usize,
) -> ToolOutput {
    let prefix = if best_effort {
        format!(
            "Edit aborted (0 files modified) {}:",
            EditEffects::None.text_tag()
        )
    } else {
        format!(
            "Atomic edit aborted (0 files modified) {}:",
            EditEffects::None.text_tag()
        )
    };
    clamp_output_to_bytes(
        ToolOutput::err(format_error_bullets_within_bytes(
            &prefix, errors, max_bytes,
        )),
        max_bytes,
    )
}

pub(crate) fn format_write_failure_text(err: &CommitWriteError, max_bytes: usize) -> String {
    if err.rollback_failures.is_empty() {
        let cleanup_suffix = if err.cleanup_warnings.is_empty() {
            String::new()
        } else {
            format!(" | Cleanup warnings: {}", err.cleanup_warnings.join("; "))
        };
        return truncate_with_byte_notice(
            &format!(
                "Write failed (changes rolled back) {}: {}{cleanup_suffix}",
                EditEffects::None.text_tag(),
                err.primary_message
            ),
            max_bytes,
        );
    }
    let full = err.to_string();
    if full.len() <= max_bytes {
        return full;
    }

    let header = format!(
        "Write failed (incomplete rollback; {} rollback failure(s); workspace may be partially modified) {}: ",
        err.rollback_failures.len(),
        EditEffects::Unknown.text_tag()
    );
    let sep = " | Rollback failures: ";
    let primary_budget = ((max_bytes.saturating_sub(header.len() + sep.len()) * 4) / 10)
        .min(err.primary_message.len())
        .max(64);
    let fitted_primary = if err.primary_message.len() <= primary_budget {
        err.primary_message.clone()
    } else {
        truncate_with_byte_notice(&err.primary_message, primary_budget)
    };
    let prefix = format!("{header}{fitted_primary}{sep}");
    let rem_bytes = max_bytes.saturating_sub(prefix.len());
    if rem_bytes <= 48 {
        return truncate_with_byte_notice(&full, max_bytes);
    }

    let mut kept: Vec<String> = Vec::new();
    let mut used = 0usize;
    for (i, failure) in err.rollback_failures.iter().enumerate() {
        let item = format_rollback_failure_item(failure);
        let remaining = err.rollback_failures.len() - (i + 1);
        let more = if remaining > 0 {
            format!("; ... (+{remaining} more)")
        } else {
            String::new()
        };
        let joiner = if kept.is_empty() { "" } else { "; " };
        if used + joiner.len() + item.len() + more.len() > rem_bytes {
            if kept.is_empty() {
                kept.push(truncate_with_byte_notice(
                    &item,
                    rem_bytes.saturating_sub(more.len()).max(24),
                ));
            }
            break;
        }
        used += joiner.len() + item.len();
        kept.push(item);
    }

    let omitted = err.rollback_failures.len() - kept.len();
    let suffix = if omitted > 0 {
        format!("; ... (+{omitted} more)")
    } else {
        String::new()
    };
    let assembled = format!("{prefix}{}{suffix}", kept.join("; "));
    if assembled.len() <= max_bytes {
        assembled
    } else {
        truncate_with_byte_notice(&assembled, max_bytes)
    }
}

fn format_rollback_failure_item(failure: &RollbackFailure) -> String {
    format!("{}: {}", failure.path, failure.reason)
}

fn format_warning_bullets_section(
    heading: &str,
    bullets: &[String],
    omit_label: &str,
    max_bytes: usize,
) -> String {
    let full = format!("{heading}\n{}", bullets.join("\n"));
    if full.len() <= max_bytes {
        return full;
    }
    pack_lines_within_bytes(&format!("{heading}\n"), bullets, max_bytes, |rem| {
        format!("\n... (+{rem} more {omit_label} omitted)")
    })
    .unwrap_or_else(|| truncate_with_byte_notice(&full, max_bytes))
}

pub(crate) fn format_syntax_warnings_section(
    warnings: &[SyntaxWarningEntry],
    max_bytes: usize,
) -> String {
    if warnings.is_empty() || max_bytes == 0 {
        return String::new();
    }
    let heading = format!("\n\nSyntax warnings ({} issue(s)):", warnings.len());
    let bullets: Vec<String> = warnings
        .iter()
        .map(|w| format!("- {}", w.message))
        .collect();
    format_warning_bullets_section(&heading, &bullets, "syntax warning(s)", max_bytes)
}

pub(crate) fn format_cleanup_warnings_section(warnings: &[String], max_bytes: usize) -> String {
    if warnings.is_empty() || max_bytes == 0 {
        return String::new();
    }
    let heading = format!(
        "\n\nCleanup warnings ({} leftover backup file(s)):",
        warnings.len()
    );
    let bullets: Vec<String> = warnings.iter().map(|w| format!("- {w}")).collect();
    format_warning_bullets_section(&heading, &bullets, "cleanup warning(s)", max_bytes)
}
