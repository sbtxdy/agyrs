//! Anchored range replacement (`end_target`) and line insertion (`insert: before | after`).

use crate::plan::closest_region::{TargetMissHintContext, build_target_miss_hint};
use crate::plan::diagnostics::{
    clip_chars_with_ellipsis, format_hunk_ambiguity, get_content_line_count,
    get_line_window_offsets, offset_to_line,
};
use crate::plan::matcher::{
    HunkMatchContext, SingleHunkOutcome, disambiguate_by_start_line_only, get_line_info,
    is_ident_char,
};
use crate::plan::reindent::{get_leading_whitespace, measure_indent_cols, reindent_replacement};
use crate::types::{InsertMode, MatchSpan};
use std::collections::HashSet;

struct AnchoredDoc<'a> {
    content: &'a str,
    line_starts: &'a [usize],
    line_count: usize,
    ignore_indentation: bool,
    has_symbol: bool,
}

pub(super) fn split_anchor_lines(norm_anchor: &str) -> Vec<&str> {
    norm_anchor
        .strip_suffix('\n')
        .unwrap_or(norm_anchor)
        .split('\n')
        .collect()
}

pub(crate) fn is_anchor_prefix_match(file_body: &str, anchor_body: &str) -> bool {
    if file_body == anchor_body {
        return true;
    }
    if !anchor_body.chars().any(char::is_alphanumeric) {
        return false;
    }
    let Some(rest) = file_body.strip_prefix(anchor_body) else {
        return false;
    };
    !matches!(
        (anchor_body.chars().next_back(), rest.chars().next()),
        (Some(last), Some(next)) if is_ident_char(last) && is_ident_char(next)
    )
}

fn matches_single_anchor_line(file_line: &str, anchor_line: &str, ignore_indent: bool) -> bool {
    let trimmed_anchor = anchor_line.trim();
    if trimmed_anchor.is_empty() {
        return file_line.trim().is_empty();
    }
    if file_line == anchor_line {
        return true;
    }
    let stripped_file = file_line.trim_end_matches([' ', '\t']);
    let stripped_anchor = anchor_line.trim_end_matches([' ', '\t']);
    if stripped_file == stripped_anchor {
        return true;
    }
    if ignore_indent {
        return is_anchor_prefix_match(file_line.trim(), trimmed_anchor);
    }
    let file_lead = get_leading_whitespace(stripped_file);
    let anchor_lead = get_leading_whitespace(stripped_anchor);
    file_lead == anchor_lead
        && is_anchor_prefix_match(
            &stripped_file[file_lead.len()..],
            &stripped_anchor[anchor_lead.len()..],
        )
}

fn matches_anchor_at_row(doc: &AnchoredDoc<'_>, start_row: usize, anchor_lines: &[&str]) -> bool {
    if start_row < 1 || start_row + anchor_lines.len() - 1 > doc.line_count {
        return false;
    }
    if anchor_lines.len() == 1 {
        let file_text = get_line_info(doc.content, doc.line_starts, start_row).text;
        return matches_single_anchor_line(file_text, anchor_lines[0], doc.ignore_indentation);
    }
    anchor_lines.iter().enumerate().all(|(k, &anchor_text)| {
        let file_text = get_line_info(doc.content, doc.line_starts, start_row + k).text;
        file_text == anchor_text
            || file_text.trim_end_matches([' ', '\t']) == anchor_text.trim_end_matches([' ', '\t'])
            || (doc.ignore_indentation && file_text.trim() == anchor_text.trim())
    })
}

fn find_anchor_start_rows(
    doc: &AnchoredDoc<'_>,
    from_start_row: usize,
    to_end_row: usize,
    anchor_lines: &[&str],
) -> Vec<usize> {
    let min_row = from_start_row.max(1);
    let limit = to_end_row.min(doc.line_count);
    if limit < anchor_lines.len() {
        return Vec::new();
    }
    let max_start_row = limit + 1 - anchor_lines.len();
    (min_row..=max_start_row)
        .filter(|&row| matches_anchor_at_row(doc, row, anchor_lines))
        .collect()
}

fn format_anchor_hit_lines(
    start_rows: &[usize],
    anchor_len: usize,
    prefix: &str,
    max_count: usize,
) -> String {
    start_rows
        .iter()
        .take(max_count)
        .map(|&row| {
            if anchor_len == 1 {
                format!("{prefix}{row}")
            } else {
                format!("{prefix}{row}-{prefix}{}", row + anchor_len - 1)
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn format_outside_anchor_hint(target_label: &str, symbol: Option<&str>, hit_lines: &str) -> String {
    match symbol {
        Some(sym) => format!(
            " {target_label} found outside symbol '{sym}' at {hit_lines} — adjust or omit 'symbol'."
        ),
        None => format!(
            " {target_label} found at {hit_lines} — adjust start_line/end_line or omit them."
        ),
    }
}

fn build_anchored_miss_hint(
    doc: &AnchoredDoc<'_>,
    norm_target: &str,
    search_start: usize,
    search_end: usize,
) -> String {
    let has_range = search_start > 1 || search_end < doc.line_count;
    let (window_start, window_end) = if search_start <= search_end && search_start <= doc.line_count
    {
        get_line_window_offsets(
            doc.content,
            doc.line_starts,
            Some(search_start),
            Some(search_end),
        )
        .unwrap_or((doc.content.len(), doc.content.len()))
    } else {
        (doc.content.len(), doc.content.len())
    };
    build_target_miss_hint(TargetMissHintContext {
        content: doc.content,
        line_starts: doc.line_starts,
        line_count: doc.line_count,
        norm_target,
        window_start,
        window_end,
        search_start,
        search_end,
        has_range,
        ignore_indentation: doc.ignore_indentation,
        has_symbol: doc.has_symbol,
    })
}

fn build_anchored_range_span(
    content: &str,
    line_starts: &[usize],
    s_line: usize,
    e_line: usize,
    norm_replacement: &str,
    hunk_index: usize,
) -> MatchSpan {
    let start_info = get_line_info(content, line_starts, s_line);
    let end_info = get_line_info(content, line_starts, e_line);

    if norm_replacement.is_empty() {
        let (start, end) = if end_info.full_end > end_info.text_end {
            (start_info.start, end_info.full_end)
        } else if s_line > 1 {
            (start_info.start - 1, end_info.text_end)
        } else {
            (0, content.len())
        };
        return MatchSpan {
            start,
            end,
            replacement: String::new(),
            hunk_index,
        };
    }

    let end = if norm_replacement.ends_with('\n') && end_info.full_end > end_info.text_end {
        end_info.full_end
    } else {
        end_info.text_end
    };
    MatchSpan {
        start: start_info.start,
        end,
        replacement: norm_replacement.to_string(),
        hunk_index,
    }
}

pub(super) fn reindent_anchored_replacement(
    ctx: &HunkMatchContext<'_>,
    s_line: usize,
    start_anchor_lines: &[&str],
    starts_inline: bool,
) -> Result<(String, bool), String> {
    if !ctx.hunk.ignore_indentation || ctx.norm_replacement.is_empty() {
        return Ok((ctx.norm_replacement.to_string(), false));
    }
    let Some(base_line_idx) = start_anchor_lines
        .iter()
        .copied()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .min_by_key(|(idx, line)| (measure_indent_cols(get_leading_whitespace(line), 4), *idx))
        .map(|(idx, _)| idx)
    else {
        return Ok((ctx.norm_replacement.to_string(), false));
    };
    // Inline targets supply no relative indentation. Insert before the
    // opening line at its own depth, even if the anchor later dedents.
    let (base_line_idx, target_base_indent) = if starts_inline {
        match ctx.hunk.insert {
            Some(InsertMode::Before) => (0, ""),
            _ => (base_line_idx, ""),
        }
    } else {
        (
            base_line_idx,
            get_leading_whitespace(start_anchor_lines[base_line_idx]),
        )
    };
    let file_base_line = get_line_info(
        ctx.normalized_content,
        ctx.line_starts,
        s_line + base_line_idx,
    );
    let file_base_indent = get_leading_whitespace(file_base_line.text);
    let replacement = reindent_replacement(
        ctx,
        ctx.norm_replacement,
        target_base_indent,
        file_base_indent,
        ctx.hunk.insert.is_some(),
        s_line,
        start_anchor_lines,
    )?;
    let adjusted = replacement != ctx.norm_replacement || target_base_indent != file_base_indent;
    Ok((replacement.into_owned(), adjusted))
}

fn finish_anchored_range_match(
    ctx: &HunkMatchContext<'_>,
    s_line: usize,
    e_line: usize,
    start_anchor_lines: &[&str],
    extra_note: Option<String>,
) -> SingleHunkOutcome {
    let (replacement, indent_adjusted) =
        match reindent_anchored_replacement(ctx, s_line, start_anchor_lines, false) {
            Ok(value) => value,
            Err(error) => return SingleHunkOutcome::Error(error),
        };
    let mut notes = vec!["anchored-range".to_string()];
    if indent_adjusted {
        notes.push("indent-adjusted".to_string());
    }
    if let Some(note) = extra_note {
        notes.push(note);
    }
    SingleHunkOutcome::Matched {
        spans: vec![build_anchored_range_span(
            ctx.normalized_content,
            ctx.line_starts,
            s_line,
            e_line,
            &replacement,
            ctx.idx,
        )],
        notes,
    }
}

pub(crate) fn match_anchored_range_hunk(
    ctx: &HunkMatchContext<'_>,
    raw_end_target: &str,
) -> SingleHunkOutcome {
    let label = format!("{} hunk #{}", ctx.display_path, ctx.idx + 1);
    if raw_end_target.is_empty() {
        return SingleHunkOutcome::Error(format!(
            "{label}: 'end_target' must be a non-empty string"
        ));
    }

    let doc = AnchoredDoc {
        content: ctx.normalized_content,
        line_starts: ctx.line_starts,
        line_count: get_content_line_count(ctx.normalized_content, ctx.line_starts),
        ignore_indentation: ctx.hunk.ignore_indentation,
        has_symbol: ctx.hunk.symbol.is_some(),
    };
    let win_start = ctx.hunk.start_line.unwrap_or(1);
    if ctx.hunk.start_line.is_some() && win_start > doc.line_count {
        let line_word = if doc.line_count == 1 { "line" } else { "lines" };
        return SingleHunkOutcome::Error(format!(
            "{label}: start_line ({win_start}) out of bounds (file has {} {line_word}).",
            doc.line_count
        ));
    }

    let norm_end_target = raw_end_target.replace("\r\n", "\n");
    let start_anchor_lines = split_anchor_lines(ctx.norm_target);
    let end_anchor_lines = split_anchor_lines(&norm_end_target);
    let (s_len, e_len) = (start_anchor_lines.len(), end_anchor_lines.len());

    // Locked mode when both start_line & end_line match both anchors directly without overlap.
    if let (Some(req_start), Some(req_end)) = (ctx.hunk.start_line, ctx.hunk.end_line)
        && req_end <= doc.line_count
        && req_end.saturating_add(1) >= req_start.saturating_add(s_len).saturating_add(e_len)
        && matches_anchor_at_row(&doc, req_start, &start_anchor_lines)
        && matches_anchor_at_row(&doc, req_end + 1 - e_len, &end_anchor_lines)
    {
        return finish_anchored_range_match(ctx, req_start, req_end, &start_anchor_lines, None);
    }

    let win_end = ctx
        .hunk
        .end_line
        .map_or(doc.line_count, |e| e.min(doc.line_count));
    let start_matches = if doc.line_count > 0 && win_start <= win_end {
        find_anchor_start_rows(&doc, win_start, win_end, &start_anchor_lines)
    } else {
        Vec::new()
    };

    if start_matches.is_empty() {
        let global_hits = if win_start > 1 || win_end < doc.line_count {
            find_anchor_start_rows(&doc, 1, doc.line_count, &start_anchor_lines)
        } else {
            Vec::new()
        };
        let hint = if !global_hits.is_empty() {
            let hit_lines = format_anchor_hit_lines(&global_hits, s_len, "L", 5);
            format_outside_anchor_hint("start target", ctx.hunk.symbol.as_deref(), &hit_lines)
        } else {
            build_anchored_miss_hint(&doc, ctx.norm_target, win_start, win_end)
        };
        let extra = if let Some(req_start) = ctx.hunk.start_line
            && req_start <= doc.line_count
            && ctx.hunk.end_line.is_some()
        {
            let actual = clip_chars_with_ellipsis(
                get_line_info(doc.content, doc.line_starts, req_start).text,
                160,
            );
            format!(" (actual L{req_start}: {actual:?})")
        } else {
            String::new()
        };
        return SingleHunkOutcome::Error(format!(
            "{label}: start target not found{}{extra}.{hint}",
            ctx.range_note
        ));
    }

    let mut start_disambig_note = None;
    let s_line = if start_matches.len() > 1 {
        if let Some((chosen_idx, note)) = disambiguate_by_start_line_only(ctx.hunk, &start_matches)
        {
            start_disambig_note = Some(note);
            start_matches[chosen_idx]
        } else {
            let lines = format_anchor_hit_lines(&start_matches, s_len, "", 10);
            let disambig_advice = if ctx.hunk.symbol.is_some() {
                "Omit 'symbol' or provide a more specific target."
            } else {
                "Provide start_line/end_line or a more specific target."
            };
            let details = format_hunk_ambiguity(ctx, &start_matches, disambig_advice);
            return SingleHunkOutcome::Error(format!(
                "{label}: start target matched {} times (lines: {lines}).{details}",
                start_matches.len()
            ));
        }
    } else {
        start_matches[0]
    };
    let start_end_line = s_line + s_len - 1;
    let min_end_block_start = start_end_line + 1;
    if ctx.hunk.symbol.is_none()
        && let Some(end) = ctx.hunk.end_line
        && end <= doc.line_count
        && end >= start_end_line + e_len
        && matches_anchor_at_row(&doc, end + 1 - e_len, &end_anchor_lines)
    {
        return finish_anchored_range_match(
            ctx,
            s_line,
            end,
            &start_anchor_lines,
            start_disambig_note,
        );
    }
    let end_matches = find_anchor_start_rows(&doc, min_end_block_start, win_end, &end_anchor_lines);

    if end_matches.is_empty() {
        let forward_hits = if win_end < doc.line_count {
            find_anchor_start_rows(&doc, min_end_block_start, doc.line_count, &end_anchor_lines)
        } else {
            Vec::new()
        };
        let hint = if !forward_hits.is_empty() {
            let hit_lines = format_anchor_hit_lines(&forward_hits, e_len, "L", 5);
            format_outside_anchor_hint("end_target", ctx.hunk.symbol.as_deref(), &hit_lines)
        } else {
            build_anchored_miss_hint(&doc, &norm_end_target, min_end_block_start, win_end)
        };
        return SingleHunkOutcome::Error(format!(
            "{label}: end_target not found after line {start_end_line}{}.{hint}",
            ctx.range_note
        ));
    }

    if end_matches.len() > 1 {
        let lines = format_anchor_hit_lines(&end_matches, e_len, "", 10);
        let advice = if ctx.hunk.symbol.is_some() {
            "Provide a more specific end_target or omit 'symbol'."
        } else if ctx.hunk.end_line.is_some() {
            "Set end_line to the last line of the intended match or provide a more specific end_target."
        } else {
            "Provide end_line or a more specific end_target to disambiguate."
        };
        let details = format_hunk_ambiguity(ctx, &end_matches, advice);
        return SingleHunkOutcome::Error(format!(
            "{label}: end_target matched {} times after line {start_end_line} (lines: {lines}).{details}",
            end_matches.len()
        ));
    }

    let e_line = end_matches[0] + e_len - 1;
    finish_anchored_range_match(
        ctx,
        s_line,
        e_line,
        &start_anchor_lines,
        start_disambig_note,
    )
}

pub(super) fn frame_insertion(mut text: String, after_unterminated: bool) -> String {
    if after_unterminated {
        let body = text.strip_suffix('\n').unwrap_or(&text);
        return format!("\n{body}");
    }
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text
}

pub(crate) fn convert_spans_to_line_insertions(
    spans: Vec<MatchSpan>,
    normalized_content: &str,
    line_starts: &[usize],
    mode: InsertMode,
) -> Vec<MatchSpan> {
    let mut deduped = Vec::new();
    let mut seen: HashSet<(usize, String)> = HashSet::new();
    let mut push_unique = |pos: usize, replacement: String, hunk_index: usize| {
        if seen.insert((pos, replacement.clone())) {
            deduped.push(MatchSpan {
                start: pos,
                end: pos,
                replacement,
                hunk_index,
            });
        }
    };

    for span in spans {
        let anchor_start_line = offset_to_line(line_starts, span.start);
        if span.replacement.is_empty() {
            push_unique(
                line_starts[anchor_start_line - 1],
                String::new(),
                span.hunk_index,
            );
            continue;
        }
        if mode == InsertMode::Before {
            push_unique(
                line_starts[anchor_start_line - 1],
                frame_insertion(span.replacement, false),
                span.hunk_index,
            );
            continue;
        }

        let end_probe = span.end.saturating_sub(1).max(span.start);
        let anchor_end_line = offset_to_line(line_starts, end_probe);
        let end_info = get_line_info(normalized_content, line_starts, anchor_end_line);
        push_unique(
            end_info.full_end,
            frame_insertion(span.replacement, end_info.full_end == end_info.text_end),
            span.hunk_index,
        );
    }
    deduped
}
