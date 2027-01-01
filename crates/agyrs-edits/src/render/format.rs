//! Result summary, error bullet packing, best-effort partial output, and write-failure formatting.

use crate::commit::{CommitWriteError, RollbackFailure};
use crate::plan::syntax_check::SyntaxWarningEntry;
use crate::types::{EditEffects, EditFailure, PlanOp, PlannedWrite};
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

fn format_request_indices_label(indices: &[usize]) -> Option<String> {
    match indices {
        [] => None,
        [idx] => Some(format!("edits[{idx}]")),
        many => Some(format!(
            "edits[{}]",
            many.iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(",")
        )),
    }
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

fn common_failure_prefix(failures: &[&EditFailure]) -> Option<String> {
    let paths: Vec<Vec<&str>> = failures
        .iter()
        .filter_map(|f| f.rel_path.as_deref())
        .map(|path| path.split('/').collect())
        .collect();
    if paths.len() < 2 {
        return None;
    }
    let first = paths.first()?;
    let common_count = (0..first.len().saturating_sub(1))
        .take_while(|&index| paths.iter().all(|path| path.get(index) == first.get(index)))
        .count();
    if common_count == 0 {
        return None;
    }
    let prefix = format!("{}/", first[..common_count].join("/"));
    let prefix_cost = "\nDirectory prefix: ".len() + prefix.len();
    (prefix.len() * paths.len() > prefix_cost).then_some(prefix)
}

fn build_compact_rows(
    failures: &[&EditFailure],
    strip_prefix: Option<&str>,
) -> Vec<(String, String)> {
    failures
        .iter()
        .map(|failure| {
            let rel = failure.rel_path.as_deref();
            let reason = short_failure_reason(&failure.message, rel.unwrap_or_default());
            let Some(label) = format_request_indices_label(&failure.request_indices) else {
                return (String::new(), reason);
            };
            // Strip only the shared directory prefix so distinct subdirectories
            // remain unambiguous and join cleanly with `Directory prefix:`.
            let display_path = rel.map(|path| {
                strip_prefix
                    .and_then(|prefix| path.strip_prefix(prefix))
                    .unwrap_or(path)
            });
            let prefix = match display_path {
                Some(path) if reason.chars().next().is_some_and(|ch| ch.is_ascii_digit()) => {
                    format!("{label} {path}:")
                }
                Some(path) => format!("{label} {path}: "),
                None => format!("{label}: "),
            };
            (prefix, reason)
        })
        .collect()
}

fn render_compact_rows(
    heading: &str,
    compact_rows: &[(String, String)],
    max_bytes: usize,
) -> (String, usize, usize) {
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
    if fixed_bytes > max_bytes || kept == 0 {
        return (truncate_with_byte_notice(heading, max_bytes), 0, 0);
    }

    let reason_budget = max_bytes.saturating_sub(fixed_bytes) / kept;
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
    let out = format!("{heading}\n{}{omitted_note}", rows.join("\n"));
    (out, kept, reason_budget)
}

fn compact_failed_edit_lines(
    heading: &str,
    failures: &[&EditFailure],
    common_prefix: Option<&str>,
    max_bytes: usize,
) -> String {
    if failures.is_empty() {
        return heading.to_owned();
    }

    let full_rows = build_compact_rows(failures, None);
    let (full_out, full_kept, full_budget) = render_compact_rows(heading, &full_rows, max_bytes);
    let Some(prefix) = common_prefix else {
        return full_out;
    };

    let stripped_rows = build_compact_rows(failures, Some(prefix));
    // The wire budget may trim the last rows. Keep the directory before any abbreviated path.
    let prefixed_heading = format!("{heading}\nDirectory prefix: {prefix}");
    let (with_prefix_out, with_prefix_kept, with_prefix_budget) =
        render_compact_rows(&prefixed_heading, &stripped_rows, max_bytes);

    let all_same_parent = failures
        .iter()
        .filter_map(|f| f.rel_path.as_deref())
        .all(|path| {
            path.strip_prefix(prefix)
                .is_some_and(|rest| !rest.contains('/'))
        });

    if all_same_parent {
        let min_short_reason = stripped_rows
            .iter()
            .map(|(_, reason)| reason.len())
            .max()
            .unwrap_or(0)
            .min(21);
        if with_prefix_kept == failures.len() && with_prefix_budget >= min_short_reason {
            return with_prefix_out;
        }
        if full_kept == failures.len() && full_budget >= min_short_reason {
            return full_out;
        }
        // Under an extreme same-directory wire cap (e.g. 1 KiB with a deep shared
        // directory), omit the directory label only when doing so keeps every
        // file name and short failure reason intact.
        let (no_prefix_out, no_prefix_kept, no_prefix_budget) =
            render_compact_rows(heading, &stripped_rows, max_bytes);
        if no_prefix_kept > with_prefix_kept
            || (no_prefix_kept == failures.len()
                && no_prefix_budget >= min_short_reason
                && with_prefix_budget < min_short_reason)
        {
            return no_prefix_out;
        }
    }

    // For distinct subdirectories never strip the shared prefix unless the
    // `Directory prefix:` label is emitted first.
    if with_prefix_kept > 0 && (with_prefix_kept, with_prefix_budget) >= (full_kept, full_budget) {
        with_prefix_out
    } else {
        full_out
    }
}

fn ordered_failures(errors: &[EditFailure]) -> Vec<&EditFailure> {
    let mut ordered: Vec<&EditFailure> = errors.iter().collect();
    ordered.sort_by_key(|failure| {
        failure
            .request_indices
            .first()
            .copied()
            .unwrap_or(usize::MAX)
    });
    ordered
}

fn format_best_effort_failure_list(
    heading: &str,
    errors: &[EditFailure],
    max_bytes: usize,
) -> String {
    let ordered = ordered_failures(errors);

    let mut full = heading.to_owned();
    for failure in &ordered {
        full.push('\n');
        if let Some(label) = format_request_indices_label(&failure.request_indices) {
            full.push_str(&label);
            full.push(' ');
        }
        full.push_str(&failure.message);
        if full.len() > max_bytes {
            break;
        }
    }
    if full.len() <= max_bytes {
        return full;
    }
    let common_prefix = common_failure_prefix(&ordered);
    compact_failed_edit_lines(heading, &ordered, common_prefix.as_deref(), max_bytes)
}

pub(crate) const EDIT_ABORTED: &str = "Edit aborted (0 files modified)";

pub(crate) fn format_best_effort_abort_result(
    heading: &str,
    errors: &[EditFailure],
    max_bytes: usize,
) -> ToolOutput {
    let heading = format!("{heading} {}:", EditEffects::None.text_tag());
    let text = format_best_effort_failure_list(&heading, errors, max_bytes);
    let mut out = clamp_output_to_bytes(ToolOutput::err(text), max_bytes);
    add_partial_paths(&mut out, errors, &[], false, max_bytes);
    out
}

pub(crate) struct PartialResultParams<'a> {
    pub(crate) partial_header: &'a str,
    pub(crate) errors: &'a [EditFailure],
    pub(crate) summary_lines: &'a [String],
    pub(crate) no_op_count: usize,
    pub(crate) dry_run: bool,
    pub(crate) verify_skipped: bool,
    pub(crate) max_bytes: usize,
}

pub(crate) fn format_best_effort_partial_result(params: &PartialResultParams<'_>) -> String {
    let (failed_heading, success_heading) = if params.dry_run {
        ("Failed:", "Validated:")
    } else if params.no_op_count == params.summary_lines.len() {
        ("Failed:", "Unchanged:")
    } else {
        ("Failed:", "Applied:")
    };
    let failed_full =
        format_best_effort_failure_list(failed_heading, params.errors, params.max_bytes);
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
    let failed_section =
        format_best_effort_failure_list(failed_heading, params.errors, max_failed_bytes);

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
    errors: &[EditFailure],
    plans: &[PlannedWrite],
    dry_run: bool,
    max_bytes: usize,
) {
    let data = out.structured_content.get_or_insert_default();
    if dry_run && !plans.is_empty() {
        data["write"] = "preview".into();
    }
    let mut applied: Vec<&PlannedWrite> = plans
        .iter()
        .filter(|plan| !dry_run && !plan.is_no_op)
        .collect();
    applied.sort_by_key(|plan| plan.request_indices.first().copied().unwrap_or(usize::MAX));
    let mut applied_paths = Vec::new();
    let mut applied_indices = Vec::new();
    for plan in applied {
        applied_paths.push(&plan.rel_path);
        applied_indices.extend_from_slice(&plan.request_indices);
    }
    applied_indices.sort_unstable();

    // Multiple diagnostics can describe one merged edit. A delete and a create
    // on the same path still have separate request indices.
    let mut failed = ordered_failures(errors);
    failed.dedup_by(|a, b| a.request_indices == b.request_indices);
    let mut failed_paths = Vec::new();
    let mut failed_indices = Vec::new();
    for failure in failed {
        if let Some(path) = &failure.rel_path {
            failed_paths.push(path);
        }
        failed_indices.extend_from_slice(&failure.request_indices);
    }
    // Merged edits can straddle other failed requests in the original array.
    failed_indices.sort_unstable();
    data["failed_edit_indices"] = serde_json::json!(failed_indices);
    data["applied_edit_indices"] = serde_json::json!(applied_indices);

    // Bound names independently so every failed request can still be retried by index.
    let mut path_budget = max_bytes / 3;
    for (key, paths) in [
        ("failed_paths", failed_paths),
        ("applied_paths", applied_paths),
    ] {
        let mut kept = Vec::new();
        for path in &paths {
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
    if data.get("applied_edit_indices").is_none()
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
        format!("{EDIT_ABORTED} {}:", EditEffects::None.text_tag())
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
