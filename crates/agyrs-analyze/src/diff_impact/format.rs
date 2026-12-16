//! Budget-aware report rendering for `diff_impact`.

use super::callers::{CallerReport, MAX_CALLER_SCAN_SYMBOLS};
use super::diff_parse::FileDiffStatus;
use super::symbols::{FileImpactSummary, SymbolChange, SymbolChangeKind};
use crate::identity::SiteKind;
use crate::workspace_io::{
    DualBudget, append_omitted_footer, compact_display, format_preview_list, pack_lines_with_footer,
};
use agyrs_core::paths::extract_common_base_dir;
use std::fmt::Write as _;

const COMPACT_CALLERS_PER_SYMBOL: usize = 3;

pub(crate) fn format_no_diff_output(
    untracked_files: &[String],
    untracked_incomplete_reason: Option<&str>,
) -> String {
    let mut msg = "No git diff changes detected.".to_string();
    if let Some(reason) = untracked_incomplete_reason {
        let _ = write!(msg, "\n[warning: {reason}]");
    }
    if !untracked_files.is_empty() {
        let _ = write!(
            msg,
            "\nUntracked files ({}): {} (non-AST, oversized, or over-cap; not eligible for AST symbol diff)",
            untracked_files.len(),
            format_preview_list(untracked_files, 5)
        );
    }
    msg
}

fn format_file_tags(s: &FileImpactSummary) -> String {
    let mut tags = vec![s.status.label().to_string()];
    if s.is_untracked {
        tags.push("untracked".to_string());
    }
    tags.push(format!("+{}/-{}", s.added_lines, s.removed_lines));
    if s.is_binary {
        tags.push("binary".to_string());
    } else if let Some(ref reason) = s.skipped_reason {
        tags.push(format!("skipped: {reason}"));
    } else if !s.ast_supported {
        tags.push("non-AST".to_string());
    }
    tags.join(", ")
}

fn format_symbol_change_line(c: &SymbolChange, include_sig_diff: bool) -> String {
    let line_span = if c.start_line == c.end_line {
        format!("L{}", c.start_line)
    } else {
        format!("L{}-L{}", c.start_line, c.end_line)
    };
    match &c.change {
        SymbolChangeKind::Added => format!("- + {} {} ({line_span})\n", c.kind, c.qualified_name),
        SymbolChangeKind::Removed => {
            format!("- - {} {} (was {line_span})\n", c.kind, c.qualified_name)
        }
        SymbolChangeKind::SignatureChanged { before, after } if include_sig_diff => format!(
            "- ~ {} {} [SIG CHANGED] ({line_span})\n    before: {before}\n    after:  {after}\n",
            c.kind, c.qualified_name
        ),
        SymbolChangeKind::SignatureChanged { .. } => {
            format!(
                "- ~ {} {} [SIG CHANGED] ({line_span})\n",
                c.kind, c.qualified_name
            )
        }
        SymbolChangeKind::BodyChanged => {
            format!("- ~ {} {} [body] ({line_span})\n", c.kind, c.qualified_name)
        }
    }
}

fn format_file_summary_full(s: &FileImpactSummary, header_path: &str) -> String {
    let mut out = format!("### {header_path} ({})\n", format_file_tags(s));
    if s.changes.is_empty() {
        if s.ast_supported && !s.is_binary && s.skipped_reason.is_none() {
            if s.status == FileDiffStatus::Renamed && s.added_lines == 0 && s.removed_lines == 0 {
                out.push_str("- (pure rename; no symbol body changes)\n");
            } else {
                out.push_str(
                    "- (changes outside tracked top-level symbols, e.g. imports/comments)\n",
                );
            }
        }
        return out;
    }
    for c in &s.changes {
        out.push_str(&format_symbol_change_line(c, true));
    }
    out
}

fn is_breaking_change(c: &SymbolChange) -> bool {
    matches!(
        c.change,
        SymbolChangeKind::SignatureChanged { .. } | SymbolChangeKind::Removed
    )
}

fn count_non_breaking_parts(changes: &[SymbolChange]) -> Vec<String> {
    let mut added = 0usize;
    let mut body = 0usize;
    for c in changes {
        match c.change {
            SymbolChangeKind::Added => added += 1,
            SymbolChangeKind::BodyChanged => body += 1,
            _ => {}
        }
    }
    let mut parts = Vec::new();
    if added > 0 {
        parts.push(format!("+{added} added"));
    }
    if body > 0 {
        parts.push(format!("~{body} body"));
    }
    parts
}

fn format_file_summary_compact_breaking(
    s: &FileImpactSummary,
    header_path: &str,
    include_sig_diff: bool,
) -> String {
    let mut out = format!("### {header_path} ({})\n", format_file_tags(s));
    for c in s.changes.iter().filter(|c| is_breaking_change(c)) {
        out.push_str(&format_symbol_change_line(c, include_sig_diff));
    }
    let extras = count_non_breaking_parts(&s.changes);
    if !extras.is_empty() {
        let _ = writeln!(out, "- (also: {})", extras.join(", "));
    }
    out
}

fn format_file_summary_oneline(s: &FileImpactSummary, header_path: &str) -> String {
    let parts = count_non_breaking_parts(&s.changes);
    if parts.is_empty() {
        format!("- {header_path} ({})", format_file_tags(s))
    } else {
        format!(
            "- {header_path} ({}): {}",
            format_file_tags(s),
            parts.join(", ")
        )
    }
}

fn append_callers_warnings(
    out: &mut String,
    caller_scan_truncated: bool,
    skipped_caller_symbols: &[String],
) {
    if caller_scan_truncated {
        out.push_str("\n(note: caller scan incomplete (input unavailable or scan limit reached); results may be partial)");
    }
    if !skipped_caller_symbols.is_empty() {
        let _ = write!(
            out,
            "\n[warning: caller scan capped at first {MAX_CALLER_SCAN_SYMBOLS} breaking symbols; skipped {}: {}]",
            skipped_caller_symbols.len(),
            format_preview_list(skipped_caller_symbols, 5)
        );
    }
}

fn format_caller_report_block(rep: &CallerReport, max_hits: usize) -> String {
    if rep.hits.is_empty() {
        return format!("\n### {} (0 callers found)", rep.display_name);
    }
    let take_n = rep.hits.len().min(max_hits);
    let mut out = format!(
        "\n### {} ({} caller{})",
        rep.display_name,
        rep.total_hits,
        if rep.total_hits == 1 { "" } else { "s" }
    );
    // The per-symbol limit applies across all categories. Keep importer ranking
    // within each group and count each matching source line only once.
    let mut groups = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
    for hit in &rep.hits[..take_n] {
        let group = match hit.kind {
            SiteKind::Direct => 0,
            SiteKind::Registration => 1,
            SiteKind::FunctionValue => 2,
            SiteKind::Reference | SiteKind::Unconfirmed => 3,
        };
        groups[group].push(hit);
    }
    let headings = [
        "Direct calls",
        "Registrations",
        "Function values",
        "Unresolved refs",
    ];
    for (heading, hits) in headings.into_iter().zip(groups) {
        if hits.is_empty() {
            continue;
        }
        let _ = write!(out, "\n#### {heading}");
        for hit in hits {
            let _ = write!(out, "\n- {}:{}: {}", hit.rel_path, hit.line, hit.snippet);
        }
    }
    if rep.total_hits > take_n {
        let _ = write!(out, "\n- ... (+{} more callers)", rep.total_hits - take_n);
    }
    out
}

fn format_callers_section_full(
    caller_reports: &[CallerReport],
    caller_scan_truncated: bool,
    skipped_caller_symbols: &[String],
    noise_skipped_symbols: &[String],
) -> String {
    let mut out = String::from("## Impacted Callers");
    append_callers_warnings(&mut out, caller_scan_truncated, skipped_caller_symbols);
    for rep in caller_reports {
        out.push_str(&format_caller_report_block(rep, usize::MAX));
    }
    for sym in noise_skipped_symbols {
        let _ = write!(out, "\n- {sym} [skipped: noise name]");
    }
    out
}

fn format_callers_section_budgeted(
    caller_reports: &[CallerReport],
    caller_scan_truncated: bool,
    skipped_caller_symbols: &[String],
    noise_skipped_symbols: &[String],
    budget: DualBudget,
) -> String {
    let full = format_callers_section_full(
        caller_reports,
        caller_scan_truncated,
        skipped_caller_symbols,
        noise_skipped_symbols,
    );
    if budget.fits(&full) {
        return full;
    }

    let mut out = String::from("## Impacted Callers");
    append_callers_warnings(&mut out, caller_scan_truncated, skipped_caller_symbols);

    let with_hits: Vec<&CallerReport> = caller_reports
        .iter()
        .filter(|r| !r.hits.is_empty())
        .collect();
    let zero_hits: Vec<&str> = caller_reports
        .iter()
        .filter(|r| r.hits.is_empty())
        .map(|r| r.display_name.as_str())
        .collect();

    // A grouped block with three long snippets may exceed the entire section.
    // Fit fewer sites before dropping the symbol, including its omission count.
    let symbol_footer = |count| format!("\n... (+{count} more impacted symbols omitted)");
    let mut shown_with_hits = 0;
    for (index, rep) in with_hits.iter().enumerate() {
        let remaining = with_hits.len() - index - 1;
        let reserve = if remaining == 0 {
            String::new()
        } else {
            symbol_footer(remaining)
        };
        let block = (1..=rep.hits.len().min(COMPACT_CALLERS_PER_SYMBOL))
            .rev()
            .map(|limit| format_caller_report_block(rep, limit))
            .find(|block| budget.fits_joined(&out, block, &reserve));
        let Some(block) = block else {
            let footer = symbol_footer(remaining + 1);
            if budget.sub(&out).fits(&footer) {
                out.push_str(&footer);
            }
            break;
        };
        out.push_str(&block);
        shown_with_hits += 1;
    }

    if shown_with_hits == with_hits.len() && !zero_hits.is_empty() {
        let zero_line = format!(
            "\n- (0 callers found: {})",
            format_preview_list(&zero_hits, 8)
        );
        if budget.sub(&out).fits(&zero_line) {
            out.push_str(&zero_line);
        }
    }

    if !noise_skipped_symbols.is_empty() {
        pack_lines_with_footer(
            &mut out,
            noise_skipped_symbols,
            noise_skipped_symbols.len(),
            budget,
            |sym| format!("\n- {sym} [skipped: noise name]"),
            |rem| format!("\n- ... (+{rem} more [skipped: noise name])"),
        );
    }

    out
}

fn format_changed_symbols_full(
    summaries: &[FileImpactSummary],
    base_compact: Option<&(String, Vec<&str>)>,
) -> String {
    let mut out = String::from("## Changed Symbols");
    if let Some((base_prefix, _)) = base_compact {
        let _ = write!(out, "\n[Base: \"{base_prefix}\"]");
    }
    out.push('\n');
    for (idx, s) in summaries.iter().enumerate() {
        out.push_str(&format_file_summary_full(
            s,
            compact_display(&s.display_path, base_compact, idx),
        ));
    }
    out.trim_end().to_string()
}

fn pack_partial_breaking_file(
    s: &FileImpactSummary,
    header_path: &str,
    avail: DualBudget,
) -> Option<String> {
    let breaking: Vec<&SymbolChange> = s.changes.iter().filter(|c| is_breaking_change(c)).collect();
    if breaking.is_empty() {
        return None;
    }

    let mut file_buf = format!("\n### {header_path} ({})", format_file_tags(s));
    let sym_footer = |rem: usize| {
        if rem > 0 {
            format!("\n- ... (+{rem} more symbols omitted)")
        } else {
            String::new()
        }
    };

    let mut shown_syms = 0usize;
    for (i, c) in breaking.iter().enumerate() {
        let entry = format!("\n{}", format_symbol_change_line(c, false).trim_end());
        let reserve = sym_footer(breaking.len().saturating_sub(i + 1));
        if avail.fits_joined(&file_buf, &entry, &reserve) {
            file_buf.push_str(&entry);
            shown_syms += 1;
        } else {
            break;
        }
    }

    if shown_syms == 0 {
        return None;
    }
    let omitted_syms = breaking.len().saturating_sub(shown_syms);
    if omitted_syms > 0 {
        file_buf.push_str(&sym_footer(omitted_syms));
    }
    let extras = count_non_breaking_parts(&s.changes);
    if !extras.is_empty() {
        let extras_line = format!("\n- (also: {})", extras.join(", "));
        if avail.sub(&file_buf).fits(&extras_line) {
            file_buf.push_str(&extras_line);
        }
    }
    Some(file_buf)
}

fn format_changed_symbols_budgeted(
    summaries: &[FileImpactSummary],
    base_compact: Option<&(String, Vec<&str>)>,
    budget: DualBudget,
) -> String {
    let full = format_changed_symbols_full(summaries, base_compact);
    if budget.fits(&full) {
        return full;
    }

    let (breaking_indices, other_indices): (Vec<usize>, Vec<usize>) =
        (0..summaries.len()).partition(|&i| summaries[i].changes.iter().any(is_breaking_change));

    let mut out = String::from("## Changed Symbols");
    if let Some((base_prefix, _)) = base_compact {
        let _ = write!(out, "\n[Base: \"{base_prefix}\"]");
    }
    if !breaking_indices.is_empty() && !other_indices.is_empty() {
        out.push_str("\n[prioritized: signature/removed changes first to fit budget]");
    }

    let breaking_with_diff_chars: usize = breaking_indices
        .iter()
        .map(|&idx| {
            format_file_summary_compact_breaking(
                &summaries[idx],
                compact_display(&summaries[idx].display_path, base_compact, idx),
                true,
            )
            .chars()
            .count()
        })
        .sum();
    let include_sig_diff = out.chars().count() + breaking_with_diff_chars + 120 <= budget.chars;

    let mut shown_files = 0usize;
    let total_files = summaries.len();
    let omitted_footer = |rem: usize| {
        if rem > 0 {
            format!("\n... (+{rem} more changed files omitted; narrow with 'paths')")
        } else {
            String::new()
        }
    };

    let try_push = |out: &mut String, shown_files: &mut usize, entry: &str| -> bool {
        let reserve = omitted_footer(total_files.saturating_sub(*shown_files + 1));
        if budget.fits_joined(out, entry, &reserve) {
            out.push_str(entry);
            *shown_files += 1;
            true
        } else {
            false
        }
    };

    let mut packed_partial = false;
    for &idx in &breaking_indices {
        let header_path = compact_display(&summaries[idx].display_path, base_compact, idx);
        let block =
            format_file_summary_compact_breaking(&summaries[idx], header_path, include_sig_diff);
        if try_push(
            &mut out,
            &mut shown_files,
            &format!("\n{}", block.trim_end()),
        ) {
            continue;
        }
        if include_sig_diff {
            let compact_block =
                format_file_summary_compact_breaking(&summaries[idx], header_path, false);
            if try_push(
                &mut out,
                &mut shown_files,
                &format!("\n{}", compact_block.trim_end()),
            ) {
                continue;
            }
        }
        let reserve = omitted_footer(total_files.saturating_sub(shown_files + 1));
        if let Some(partial) =
            pack_partial_breaking_file(&summaries[idx], header_path, budget.sub(&out).sub(&reserve))
        {
            out.push_str(&partial);
            shown_files += 1;
            packed_partial = true;
        }
        break;
    }

    if !packed_partial && shown_files == breaking_indices.len() && !other_indices.is_empty() {
        let subheader = "\n### Other Changed Files (compact)";
        let rem_budget = budget.sub(&out);
        if rem_budget.chars >= subheader.chars().count() + 64
            && rem_budget.bytes >= subheader.len() + 64
        {
            out.push_str(subheader);
            for &idx in &other_indices {
                let line = format!(
                    "\n{}",
                    format_file_summary_oneline(
                        &summaries[idx],
                        compact_display(&summaries[idx].display_path, base_compact, idx)
                    )
                );
                if !try_push(&mut out, &mut shown_files, &line) {
                    break;
                }
            }
        }
    }

    let omitted = total_files.saturating_sub(shown_files);
    if omitted > 0 {
        append_omitted_footer(
            &mut out,
            budget,
            &omitted_footer(omitted),
            &format!("\n... (+{omitted} more changed files omitted)"),
        );
    }
    out
}

pub(crate) struct DiffImpactRenderInput<'a> {
    pub scope_label: &'a str,
    pub summaries: &'a [FileImpactSummary],
    pub caller_reports: &'a [CallerReport],
    pub with_callers: bool,
    pub caller_scan_truncated: bool,
    pub skipped_caller_symbols: &'a [String],
    pub noise_skipped_symbols: &'a [String],
    pub diff_truncated: bool,
    pub untracked_files: &'a [String],
    pub untracked_incomplete_reason: Option<&'a str>,
    pub max_chars: usize,
    pub max_bytes: usize,
}

pub(crate) fn format_diff_impact_output(
    input: &DiffImpactRenderInput<'_>,
) -> crate::workspace_io::Report {
    let summaries = input.summaries;
    let total_budget = DualBudget::new(input.max_chars, input.max_bytes);
    let total_added: usize = summaries.iter().map(|s| s.added_lines).sum();
    let total_removed: usize = summaries.iter().map(|s| s.removed_lines).sum();

    let (mut sym_added, mut sym_removed, mut sym_sig, mut sym_body) = (0, 0, 0, 0);
    for c in summaries.iter().flat_map(|s| &s.changes) {
        match c.change {
            SymbolChangeKind::Added => sym_added += 1,
            SymbolChangeKind::Removed => sym_removed += 1,
            SymbolChangeKind::SignatureChanged { .. } => sym_sig += 1,
            SymbolChangeKind::BodyChanged => sym_body += 1,
        }
    }

    let mut header = format!(
        "Diff Impact (scope: {})\nFiles: {} changed (+{total_added}/-{total_removed}) | Symbols: +{sym_added} added, -{sym_removed} removed, ~{sym_sig} sig changed, ~{sym_body} body changed",
        input.scope_label,
        summaries.len()
    );
    if input.diff_truncated {
        header.push_str(
            "\n[warning: git diff output truncated at 4 MiB; some changed files may be omitted]",
        );
    }
    if let Some(reason) = input.untracked_incomplete_reason {
        let _ = write!(header, "\n[warning: {reason}]");
    }
    if !input.untracked_files.is_empty() {
        let _ = write!(
            header,
            "\nUntracked files ({}): {}",
            input.untracked_files.len(),
            format_preview_list(input.untracked_files, 5)
        );
    }

    let has_rename_display = summaries
        .iter()
        .any(|s| s.status == FileDiffStatus::Renamed && s.display_path.contains(" -> "));
    let base_compact = (!has_rename_display)
        .then(|| {
            let display_paths: Vec<&str> =
                summaries.iter().map(|s| s.display_path.as_str()).collect();
            extract_common_base_dir(&display_paths)
        })
        .flatten();

    let full_changed = format_changed_symbols_full(summaries, base_compact.as_ref());
    let has_callers_content = input.caller_scan_truncated
        || !input.skipped_caller_symbols.is_empty()
        || !input.caller_reports.is_empty()
        || !input.noise_skipped_symbols.is_empty();
    let full_callers = (input.with_callers && has_callers_content).then(|| {
        format_callers_section_full(
            input.caller_reports,
            input.caller_scan_truncated,
            input.skipped_caller_symbols,
            input.noise_skipped_symbols,
        )
    });

    let mut report = total_budget.render_two_section(
        &header,
        &full_changed,
        full_callers.as_deref().map(|s| (s, 40, 240)),
        |budget| {
            format_callers_section_budgeted(
                input.caller_reports,
                input.caller_scan_truncated,
                input.skipped_caller_symbols,
                input.noise_skipped_symbols,
                budget,
            )
        },
        |budget| format_changed_symbols_budgeted(summaries, base_compact.as_ref(), budget),
    );
    if input.caller_scan_truncated || !input.skipped_caller_symbols.is_empty() {
        report.coverage.scan_gap("caller_scan_limit");
    }
    if summaries
        .iter()
        .any(|summary| summary.skipped_reason.is_some())
    {
        report.coverage.scan_gap("skipped_files");
    }
    if input
        .caller_reports
        .iter()
        .any(|caller| caller.hits.len() < caller.total_hits)
    {
        report.coverage.omit("max_callers_per_symbol");
    }
    report
}
