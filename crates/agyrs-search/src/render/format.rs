//! Snippet windowing, annotated match lines, and section rendering for `batch_search`.

use super::summary::{
    SCAN_BUDGET_REACHED_CLAUSE, format_base_header, format_incomplete_scan_banner,
    format_per_file_cap_note, format_skip_notes, format_summary_mode, resolve_base_display,
    summarize_omitted_dirs_for_base,
};
use crate::parse::types::{
    ContentSectionData, DefinitionPreview, EnclosingRole, EnclosingTag, ExecutedQuerySection,
    OutputMode, SearchLine, SearchQuery, SearchQueryType, TextSearchResult,
};
use agyrs_core::budget::{slice_safe_chars, slice_safe_chars_tail, slice_utf8_bytes};
use std::collections::HashMap;

const MAX_COUNT_ENCLOSING_SYMBOLS: usize = 6;
const MAX_COUNT_SYMBOL_LABEL_CHARS: usize = 60;

/// Shorten only display labels, leaving enough of the suffix to distinguish
/// identifiers with a shared prefix. Limits and slices count Unicode scalars.
pub(crate) fn symbol_label(name: &str, limit: usize) -> String {
    let prefix = slice_safe_chars(name, limit);
    if prefix.len() == name.len() || limit <= 3 {
        return prefix.to_owned();
    }
    let suffix_len = (limit / 3).min(24);
    let head = slice_safe_chars(prefix, limit - suffix_len - 3);
    let tail = slice_safe_chars_tail(name, suffix_len);
    format!("{head}...{tail}")
}

fn format_count_enclosing_summary(lines: &[SearchLine]) -> Option<String> {
    let mut by_symbol: HashMap<String, (usize, bool)> = HashMap::new();
    for line in lines.iter().filter(|l| l.is_match) {
        let Some(tag) = &line.annotation else {
            continue;
        };
        let (sym, is_def) = tag.summary_key();
        let entry = by_symbol.entry(sym).or_insert((0, false));
        entry.0 += 1;
        entry.1 |= is_def;
    }
    if by_symbol.is_empty() {
        return None;
    }
    let mut entries: Vec<(String, usize, bool)> = by_symbol
        .into_iter()
        .map(|(sym, (cnt, has_def))| (sym, cnt, has_def))
        .collect();
    entries.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| a.0.cmp(&b.0))
    });
    let mut parts: Vec<String> = entries
        .iter()
        .take(MAX_COUNT_ENCLOSING_SYMBOLS)
        .map(|(sym, cnt, has_def)| {
            let display_sym = symbol_label(sym, MAX_COUNT_SYMBOL_LABEL_CHARS);
            if *has_def {
                format!("{display_sym} ({cnt}, def)")
            } else {
                format!("{display_sym} ({cnt})")
            }
        })
        .collect();
    if entries.len() > MAX_COUNT_ENCLOSING_SYMBOLS {
        parts.push(format!(
            "+{} more",
            entries.len() - MAX_COUNT_ENCLOSING_SYMBOLS
        ));
    }
    Some(format!(" [{}]", parts.join(", ")))
}

fn byte_offset_to_char_idx(text: &str, byte_offset: usize) -> usize {
    let mut clamped = byte_offset.min(text.len());
    while clamped > 0 && !text.is_char_boundary(clamped) {
        clamped -= 1;
    }
    text[..clamped].chars().count()
}

fn slice_char_range(text: &str, start_char: usize, end_char: usize) -> &str {
    if start_char >= end_char || text.is_empty() {
        return "";
    }
    let mut start_byte = text.len();
    let mut end_byte = text.len();
    for (ci, (bi, _)) in text.char_indices().enumerate() {
        if ci == start_char {
            start_byte = bi;
        }
        if ci == end_char {
            end_byte = bi;
            break;
        }
    }
    if start_byte >= end_byte {
        ""
    } else {
        &text[start_byte..end_byte]
    }
}

pub fn format_line_snippet(line: &SearchLine, max_chars: usize) -> String {
    let text = line.text.as_ref();
    let char_len = text.chars().count();
    if char_len <= max_chars {
        return text.to_string();
    }
    if !line.is_match {
        return format!("{}...", slice_safe_chars(text, max_chars));
    }
    let Some(m_start_byte) = line.match_start else {
        return format!("{}...", slice_safe_chars(text, max_chars));
    };
    let m_end_byte = line.match_end.unwrap_or(m_start_byte).max(m_start_byte);
    let m_start = byte_offset_to_char_idx(text, m_start_byte).min(char_len);
    let m_end = byte_offset_to_char_idx(text, m_end_byte).clamp(m_start, char_len);

    // Keep prefix truncation whenever the matched span already fits inside [0, max_chars].
    if m_start < max_chars && m_end <= max_chars {
        return format!("{}...", slice_safe_chars(text, max_chars));
    }

    let match_len = m_end - m_start;
    let lead = if match_len >= max_chars {
        (max_chars / 10).min(m_start)
    } else {
        ((max_chars * 35) / 100)
            .min(80)
            .min((max_chars - match_len) / 2)
    };

    let mut win_start = m_start.saturating_sub(lead);
    let win_end = (win_start + max_chars).min(char_len);
    if win_end == char_len {
        win_start = win_end.saturating_sub(max_chars);
    }

    let lead_ellipsis = if win_start > 0 { "..." } else { "" };
    let trail_ellipsis = if win_end < char_len { "..." } else { "" };
    format!(
        "{lead_ellipsis}{}{trail_ellipsis}",
        slice_char_range(text, win_start, win_end)
    )
}

pub(crate) fn line_prefix(line: &SearchLine) -> String {
    let sep = if line.is_match { ':' } else { '-' };
    if line.is_match
        && let Some(tag) = &line.annotation
    {
        format!("  {}{sep} {} ", line.line_number, tag.format_bracket())
    } else {
        format!("  {}{sep} ", line.line_number)
    }
}

pub fn format_annotated_line(line: &SearchLine, max_line_chars: usize) -> String {
    let prefix = line_prefix(line);
    match line.definition.as_deref() {
        Some(
            DefinitionPreview::Short(body)
            | DefinitionPreview::Requested {
                body: Some(body), ..
            },
        ) => {
            if let Some(EnclosingTag::Def {
                signature: Some(sig),
                ..
            }) = &line.annotation
            {
                format!("{prefix}{body}\n  [same impl L{}] {}", sig.line, sig.text)
            } else {
                format!("{prefix}{body}")
            }
        }
        Some(DefinitionPreview::Requested { body: None, read }) => {
            let snippet = format_line_snippet(line, max_line_chars);
            if snippet.trim().is_empty() {
                format!("{prefix}{read}")
            } else {
                format!("{prefix}{snippet} — {read}")
            }
        }
        Some(DefinitionPreview::Scope { line: number, text }) => {
            let snippet = format_line_snippet(line, max_line_chars);
            format!("{prefix}{snippet}\n  [scope L{number}] {text}")
        }
        None => format!("{prefix}{}", format_line_snippet(line, max_line_chars)),
    }
}

pub fn file_omission_marker(omitted: usize) -> String {
    if omitted == 0 {
        return String::new();
    }
    let noun = if omitted == 1 { "match" } else { "matches" };
    format!("\n  ... (+{omitted} more {noun})")
}

pub struct TruncatedNoticeParams<'a> {
    pub shown_matches: usize,
    pub total_matches: usize,
    pub shown_files: usize,
    pub total_files: usize,
    pub total_files_lower_bound: bool,
    pub max_results_truncated: bool,
    pub omitted_context_only: bool,
    pub budget_exceeded: bool,
    pub omitted_dirs_clause: &'a str,
    pub per_file_cap_files: &'a [String],
}

pub fn build_truncated_notice(p: &TruncatedNoticeParams<'_>) -> String {
    let total_label = if p.max_results_truncated {
        format!("{}+", p.total_matches)
    } else {
        p.total_matches.to_string()
    };
    let files_plus = if p.total_files_lower_bound { "+" } else { "" };
    let files_label = if p.shown_files < p.total_files || p.total_files_lower_bound {
        format!(
            "across {} of {}{files_plus} files",
            p.shown_files, p.total_files
        )
    } else if p.total_files == 1 {
        "in 1 file".to_string()
    } else {
        format!("across {} files", p.total_files)
    };
    let per_file_cap_suffix = format_per_file_cap_note(p.per_file_cap_files);
    let budget_suffix = if p.budget_exceeded {
        SCAN_BUDGET_REACHED_CLAUSE
    } else {
        ""
    };
    if p.omitted_context_only {
        let noun = if p.shown_matches == 1 {
            "match"
        } else {
            "matches"
        };
        let cap_part = if p.max_results_truncated {
            format!("; capped at {} matches", p.total_matches)
        } else {
            String::new()
        };
        format!(
            "\n... [truncated: showed all {} {noun} {files_label}; omitted context lines{cap_part}{}{per_file_cap_suffix}{budget_suffix}]",
            p.shown_matches, p.omitted_dirs_clause
        )
    } else {
        format!(
            "\n... [truncated: showed {} of {total_label} matches {files_label}{}{per_file_cap_suffix}{budget_suffix}]",
            p.shown_matches, p.omitted_dirs_clause
        )
    }
}

pub struct ContentCapFooterParams<'a> {
    pub total_matches: usize,
    pub shown_files: usize,
    pub total_matched_files: Option<usize>,
    pub total_matched_files_lower_bound: bool,
    pub omitted_count: usize,
    pub omitted_dirs_clause: &'a str,
    pub per_file_cap_files: &'a [String],
    pub budget_suffix: &'a str,
}

pub fn build_content_cap_footer(p: &ContentCapFooterParams<'_>) -> String {
    let total_files = p
        .total_matched_files
        .unwrap_or(p.shown_files + p.omitted_count)
        .max(p.shown_files + p.omitted_count);
    let plus = if p.total_matched_files_lower_bound {
        "+"
    } else {
        ""
    };
    let files_part = if p.omitted_count > 0 {
        format!(
            "; {total_files}{plus} files total ({}{plus} omitted)",
            p.omitted_count
        )
    } else if p.total_matched_files_lower_bound {
        format!("; {total_files}+ files total")
    } else {
        String::new()
    };
    let cap_note = format_per_file_cap_note(p.per_file_cap_files);
    format!(
        "\n... [truncated at {} matches{files_part}{}{cap_note}{}]",
        p.total_matches, p.omitted_dirs_clause, p.budget_suffix
    )
}

pub fn fit_shrunk_match_line(
    line: &SearchLine,
    max_chars: usize,
    max_bytes: usize,
    max_line_chars: usize,
) -> Option<String> {
    let prefix = line_prefix(line);
    if let Some(DefinitionPreview::Requested { read, .. }) = line.definition.as_deref() {
        let compact = format!("{prefix}{read}");
        if compact.len() <= max_bytes && compact.chars().count() <= max_chars {
            return Some(compact);
        }
    }
    let avail_chars = max_chars.saturating_sub(prefix.chars().count());
    let avail_bytes = max_bytes.saturating_sub(prefix.len());
    if avail_chars < 24 || avail_bytes < 24 {
        return None;
    }
    let win_chars = max_line_chars.min(avail_chars.saturating_sub(6)).max(16);
    let mut snippet = format_line_snippet(line, win_chars);
    if snippet.len() > avail_bytes {
        snippet = format!(
            "{}...",
            slice_utf8_bytes(&snippet, avail_bytes.saturating_sub(3))
        );
    }
    if snippet.chars().count() > avail_chars {
        snippet = format!(
            "{}...",
            slice_safe_chars(&snippet, avail_chars.saturating_sub(3))
        );
    }
    let full = format!("{prefix}{snippet}");
    (full.chars().count() <= max_chars && full.len() <= max_bytes).then_some(full)
}

fn format_file_matches(res: &TextSearchResult, max_line_chars: usize, show_revs: bool) -> String {
    if res.files.is_empty() {
        return "(no matches)".to_string();
    }
    let raw_paths: Vec<&str> = res.files.iter().map(|fm| fm.file.as_str()).collect();
    let resolved = resolve_base_display(&raw_paths, res.external_base.as_deref());
    let base_header = format_base_header(resolved.base_label.as_deref());
    let blocks: Vec<String> = res
        .files
        .iter()
        .zip(resolved.display_paths)
        .map(|(fm, display_file)| {
            let lines: Vec<String> = fm
                .lines
                .iter()
                .map(|l| format_annotated_line(l, max_line_chars))
                .collect();
            // Contextual hits can serve as edit anchors. Reuse the same snapshot
            // as paging without reading or hashing files on the rendering path.
            let scoped = !show_revs
                && fm.lines.iter().any(|line| {
                    matches!(
                        line.definition.as_deref(),
                        Some(DefinitionPreview::Scope { .. })
                    )
                });
            if (show_revs || scoped)
                && !res.truncated
                && !res.budget_exceeded
                && !fm.source_rev.is_empty()
            {
                format!(
                    "{display_file} [rev:{}]\n{}",
                    fm.source_rev,
                    lines.join("\n")
                )
            } else {
                format!("{display_file}\n{}", lines.join("\n"))
            }
        })
        .collect();
    let footer = if res.truncated {
        let omitted_refs: Vec<&str> = res.omitted_files.iter().map(String::as_str).collect();
        let omitted_dirs_clause = summarize_omitted_dirs_for_base(
            &omitted_refs,
            res.external_base.as_deref(),
            resolved.stripped_sub.as_deref(),
            6,
        )
        .format_clause();
        build_content_cap_footer(&ContentCapFooterParams {
            total_matches: res.total_matches,
            shown_files: res.files.len(),
            total_matched_files: res.total_matched_files,
            total_matched_files_lower_bound: res.total_matched_files_lower_bound,
            omitted_count: res.omitted_files.len(),
            omitted_dirs_clause: &omitted_dirs_clause,
            per_file_cap_files: &res.per_file_cap_files,
            budget_suffix: "",
        })
    } else {
        String::new()
    };
    format!("{base_header}{}{footer}", blocks.join("\n"))
}

fn build_actionable_empty_hint(query: &SearchQuery, res: &TextSearchResult) -> Option<String> {
    let mut tips: Vec<&'static str> = Vec::with_capacity(3);
    let push_tip = |tips: &mut Vec<&'static str>, tip: &'static str| {
        if tips.len() < 3 {
            tips.push(tip);
        }
    };
    let has_ascii_alpha = query.pattern.bytes().any(|b| b.is_ascii_alphabetic());

    // Tier 1: filters explicitly narrowed by the caller.
    if query.word_boundary {
        push_tip(&mut tips, "disable word_boundary");
    }
    match (query.exclude_comments, query.exclude_strings) {
        (true, true) => push_tip(&mut tips, "disable exclude_comments/exclude_strings"),
        (true, false) => push_tip(&mut tips, "disable exclude_comments"),
        (false, true) => push_tip(&mut tips, "disable exclude_strings"),
        (false, false) => {}
    }
    if query.exclude_tests {
        push_tip(&mut tips, "disable exclude_tests");
    }
    if query.enclosing_role != EnclosingRole::All {
        let tip = if query.output_mode == OutputMode::Totals {
            "omit enclosing and enclosing_role"
        } else {
            "set enclosing_role: \"all\""
        };
        push_tip(&mut tips, tip);
    }
    if query.glob.is_some() || query.file_type.is_some() {
        push_tip(&mut tips, "widen 'glob'/'file_type'");
    }
    if query.path.is_some() {
        push_tip(&mut tips, "broaden 'path'");
    }
    if query.max_depth.is_some() {
        push_tip(&mut tips, "increase or remove 'max_depth'");
    }
    if query.case_sensitive && query.case_sensitive_explicit && has_ascii_alpha {
        push_tip(&mut tips, "try case_sensitive: false");
    }

    // Tier 2: use remaining slots to suggest a different search.
    if query.query_type == SearchQueryType::Regex {
        push_tip(&mut tips, "batch simpler text patterns");
    }
    if query.case_sensitive && !query.case_sensitive_explicit && has_ascii_alpha {
        push_tip(&mut tips, "try case_sensitive: false");
    }
    if res.skipped_default_noise > 0
        && query.glob.is_none()
        && query.file_type.is_none()
        && !query.include_ignored
    {
        push_tip(
            &mut tips,
            "pass glob (e.g. \"*.lock\", \"*.min.*\", \"*.map\") to search default-skipped artifacts",
        );
    }
    if !query.include_ignored {
        push_tip(
            &mut tips,
            "set include_ignored: true to search gitignored/build dirs",
        );
    }

    if tips.is_empty() {
        None
    } else {
        Some(format!("Hint: {}.", tips.join("; ")))
    }
}

pub(crate) fn format_empty_body(query: &SearchQuery, res: &TextSearchResult) -> String {
    if let Some(note) = res.single_file_skip_note.as_deref() {
        return note.to_string();
    }
    let base = if res.budget_exceeded {
        "(no matches before scan budget reached — narrow 'path' or 'glob')"
    } else if res.truncated && query.output_mode.is_aggregate() {
        "(no matches among scanned candidates before scan cap reached — narrow 'path' or 'glob')"
    } else if res.truncated {
        "(no matches among scanned candidates before scan cap reached — narrow 'path'/'glob' or increase 'max_results')"
    } else {
        "(no matches)"
    };
    if !res.budget_exceeded && !res.truncated {
        if let Some(hint) = res.empty_hint.as_deref() {
            return format!("{base}\n{hint}");
        }
        if let Some(hint) = build_actionable_empty_hint(query, res) {
            return format!("{base}\n{hint}");
        }
    }
    base.to_string()
}

fn section_text(header: &str, res: &TextSearchResult, body: String) -> String {
    let mut text = header.to_owned();
    if let Some(banner) = format_incomplete_scan_banner(
        res.budget_exceeded,
        res.discovery_truncated,
        &res.skip_notes,
    ) {
        text.push('\n');
        text.push_str(&banner);
    }
    text.push('\n');
    text.push_str(&body);
    let notes = format_skip_notes(&res.skip_notes, true);
    if !notes.is_empty() {
        text.push('\n');
        text.push_str(&notes);
    }
    text
}

fn content_body(res: &TextSearchResult, max_line_chars: usize, show_revs: bool) -> String {
    let mut body = format_file_matches(res, max_line_chars, show_revs);
    if res.budget_exceeded {
        body.push_str("\n... [scan budget reached — narrow 'path' or 'glob']");
    }
    body
}

pub(super) fn refresh_definition_text(section: &mut ExecutedQuerySection) {
    if let Some(data) = &section.content_result {
        // Short bodies already contain a rev. Recompute scoped file headers
        // so dropping a declaration also drops its optional edit anchor.
        let body = content_body(&data.result, data.max_line_chars, false);
        section.text = section_text(&section.header, &data.result, body);
    }
}

pub fn format_text_or_regex_section(
    query: &SearchQuery,
    header: String,
    res: TextSearchResult,
) -> ExecutedQuerySection {
    if query.output_mode.is_aggregate() {
        let body = format_summary_mode(query, &res);
        return ExecutedQuerySection::ok(header, &body);
    }

    let budget_note = if res.budget_exceeded {
        SCAN_BUDGET_REACHED_CLAUSE
    } else {
        ""
    };

    if matches!(
        query.output_mode,
        OutputMode::Count | OutputMode::FilesWithMatches
    ) {
        let (body, stripped_sub) = if res.files.is_empty() {
            (format_empty_body(query, &res), None)
        } else {
            let raw_paths: Vec<&str> = res.files.iter().map(|fm| fm.file.as_str()).collect();
            let resolved = resolve_base_display(&raw_paths, res.external_base.as_deref());
            let base_header = format_base_header(resolved.base_label.as_deref());
            let lines = res
                .files
                .iter()
                .zip(resolved.display_paths)
                .map(|(fm, display_file)| {
                    if query.output_mode == OutputMode::Count {
                        let unit = if query.multiline {
                            "matches"
                        } else {
                            "matching lines"
                        };
                        let sym_suffix = if query.enclosing {
                            format_count_enclosing_summary(&fm.lines).unwrap_or_default()
                        } else {
                            String::new()
                        };
                        format!("{display_file}: {} {unit}{sym_suffix}", fm.count)
                    } else {
                        display_file.to_string()
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            (format!("{base_header}{lines}"), resolved.stripped_sub)
        };

        let footer = if res.truncated && !res.files.is_empty() {
            let total_files_count = res.total_matched_files.map(|t| t.max(res.files.len()));
            let showing_part = match total_files_count {
                Some(total) if total > res.files.len() || res.total_matched_files_lower_bound => {
                    let plus = if res.total_matched_files_lower_bound {
                        "+"
                    } else {
                        ""
                    };
                    format!("showing {} of {total}{plus} files", res.files.len())
                }
                _ => format!("showing {} files", res.files.len()),
            };
            let omitted_refs: Vec<&str> = res.omitted_files.iter().map(String::as_str).collect();
            let omitted_part = summarize_omitted_dirs_for_base(
                &omitted_refs,
                res.external_base.as_deref(),
                stripped_sub.as_deref(),
                6,
            )
            .format_clause();
            format!("\n... [truncated; {showing_part}{omitted_part}{budget_note}]")
        } else {
            String::new()
        };

        return ExecutedQuerySection {
            text: section_text(&header, &res, body + &footer),
            header,
            is_error: false,
            content_result: None,
            result_page: None,
            coverage: Default::default(),
        };
    }

    let formatted_body = if res.files.is_empty() {
        format_empty_body(query, &res)
    } else {
        let show_revs = query.enclosing && query.context_lines > 0 && !query.definition_body;
        content_body(&res, query.max_line_chars, show_revs)
    };

    let text = section_text(&header, &res, formatted_body);
    let content_result = (!res.files.is_empty()).then_some(ContentSectionData {
        result: res,
        max_line_chars: query.max_line_chars,
        sort_by: query.sort_by,
    });

    ExecutedQuerySection {
        header,
        text,
        is_error: false,
        content_result,
        result_page: None,
        coverage: Default::default(),
    }
}
