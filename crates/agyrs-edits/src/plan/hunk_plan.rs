//! Multi-hunk planning, overlap guard, and prior-hunk diagnostics.

use crate::plan::anchored::{convert_spans_to_line_insertions, match_anchored_range_hunk};
use crate::plan::closest_region::{
    MAX_NEARBY_LINES, find_closest_region_inline_diff, find_closest_region_snippet,
    format_nearby_lines,
};
use crate::plan::diagnostics::{
    compute_line_starts, detect_eof_trailing_newline_mismatch_hint, detect_whitespace_mismatch,
    detect_whitespace_mismatch_exact, format_ambiguous_match_snippets, format_match_line_range,
    get_content_line_count, get_line_window_offsets, offset_to_line,
};
use crate::plan::matcher::{
    HunkMatchContext, IgnoreIndentOutcome, SingleHunkOutcome, disambiguate_by_start_line_only,
    match_ignore_indent_fallback, match_trailing_ws_fallback,
};
use crate::plan::regex_match::{build_regex, match_regex_hunk, parse_regex_flags};
use crate::types::{EditHunk, MatchSpan};
use agyrs_core::encoding::normalize_crlf_cow;

const PRIOR_HUNK_MATCH_NOTE: &str = "Note: all hunks match against the original file content (not sequentially); merge dependent edits into a single hunk.";
const OVERLAP_HUNK_NOTE: &str = "Note: all hunks match against the original file content; merge overlapping edits into a single hunk.";

pub(crate) struct HunkPlanResult {
    pub(crate) new_normalized: String,
    pub(crate) applied_matches: usize,
    pub(crate) spans: Vec<MatchSpan>,
    pub(crate) errors: Vec<String>,
    pub(crate) match_notes: Vec<String>,
}

impl HunkPlanResult {
    fn failed(normalized_content: &str, errors: Vec<String>) -> Self {
        Self {
            new_normalized: normalized_content.to_string(),
            applied_matches: 0,
            spans: Vec::new(),
            errors,
            match_notes: Vec::new(),
        }
    }
}

fn next_char_step(s: &str, offset: usize) -> usize {
    s[offset..].chars().next().map_or(1, char::len_utf8)
}

pub(crate) fn count_lines(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let trimmed = text.strip_suffix('\n').unwrap_or(text);
    if trimmed.is_empty() {
        1
    } else {
        trimmed.bytes().filter(|&b| b == b'\n').count() + 1
    }
}

// Include overlapping occurrences ("aaa" in "aaaa") when proving uniqueness.
fn global_literal_hits(ctx: &HunkMatchContext<'_>) -> Vec<usize> {
    let mut offsets = Vec::new();
    if ctx.has_range {
        let mut pos = 0;
        while let Some(rel) = ctx.normalized_content[pos..].find(ctx.norm_target) {
            let start = pos + rel;
            offsets.push(start);
            if offsets.len() == 5 {
                break;
            }
            pos = start + next_char_step(ctx.normalized_content, start);
        }
    }
    offsets
}

fn shifted_literal(ctx: &HunkMatchContext<'_>, hits: &[usize]) -> Option<SingleHunkOutcome> {
    const MAX_SHIFT_LINES: usize = 50;
    let [start] = *hits else { return None };
    let hunk = ctx.hunk;
    if hunk.symbol.is_some() || hunk.replace_all || hunk.ignore_indentation || hunk.insert.is_some()
    {
        return None;
    }
    let end = start + ctx.norm_target.len();
    let first = offset_to_line(ctx.line_starts, start);
    let last = offset_to_line(ctx.line_starts, end - 1);
    // The translated window must contain the entire match, even for multiline targets.
    if let (Some(lo), Some(hi)) = (hunk.start_line, hunk.end_line)
        && last - first > hi - lo
    {
        return None;
    }
    let (old, new) = if let Some(lo) = hunk.start_line.filter(|&lo| first < lo) {
        (lo, first)
    } else {
        (hunk.end_line.filter(|&hi| last > hi)?, last)
    };
    (old.abs_diff(new) <= MAX_SHIFT_LINES).then(|| SingleHunkOutcome::Matched {
        spans: vec![MatchSpan {
            start,
            end,
            replacement: ctx.norm_replacement.to_string(),
            hunk_index: ctx.idx,
        }],
        notes: vec![format!("auto-shifted L{old}->L{new}")],
    })
}

fn build_not_found_diagnostic_hint(ctx: &HunkMatchContext<'_>, global_offsets: &[usize]) -> String {
    let ws_match = if !ctx.hunk.ignore_indentation {
        detect_whitespace_mismatch(
            ctx.normalized_content,
            ctx.norm_target,
            ctx.window_start,
            ctx.window_end,
            ctx.has_range,
            ctx.line_starts,
        )
    } else {
        None
    };
    let ws_hint = ws_match
        .as_ref()
        .map(|h| format!("\n  {}", h.message))
        .unwrap_or_default();
    let eof_nl_hint = detect_eof_trailing_newline_mismatch_hint(
        ctx.normalized_content,
        ctx.norm_target,
        ctx.window_start,
        ctx.window_end,
        ctx.hunk.symbol.is_some(),
    )
    .map(|h| format!("\n  Hint: {h}"))
    .unwrap_or_default();

    if !ctx.has_range {
        let snippet =
            find_closest_region_snippet(ctx.normalized_content, ctx.norm_target, None, None);
        return format!("{ws_hint}{snippet}{eof_nl_hint}");
    }

    if !global_offsets.is_empty() {
        let hit_lines = global_offsets
            .iter()
            .map(|&o| format_match_line_range(ctx.line_starts, o, ctx.norm_target.len(), "L"))
            .collect::<Vec<_>>()
            .join(", ");
        return match ctx.hunk.symbol.as_deref() {
            Some(sym) => format!(
                " Exact match found outside symbol '{sym}' at {hit_lines} — adjust or omit 'symbol'."
            ),
            None => format!(
                " Exact match found outside range at {hit_lines} — adjust start_line/end_line or omit them."
            ),
        };
    }

    if let Some(ws) = ws_match.as_ref().filter(|m| m.outside_range) {
        let inline_diff = find_closest_region_inline_diff(
            ctx.normalized_content,
            ctx.norm_target,
            Some(ws.start_line),
            Some(ws.end_line),
        );
        let nearby = format_nearby_lines(
            ctx.normalized_content,
            Some(ws.start_line),
            Some(ws.end_line),
            &inline_diff,
        );
        return format!("{ws_hint}{nearby}{eof_nl_hint}");
    }

    let actual_line_count = get_content_line_count(ctx.normalized_content, ctx.line_starts);
    let eff_start = ctx.hunk.start_line.unwrap_or(1);
    let clamped_end = ctx
        .hunk
        .end_line
        .map_or(actual_line_count, |e| e.min(actual_line_count));

    if eff_start > actual_line_count {
        let mut snippet =
            find_closest_region_snippet(ctx.normalized_content, ctx.norm_target, None, None);
        if snippet.is_empty() && actual_line_count > 0 {
            snippet = format_nearby_lines(
                ctx.normalized_content,
                Some(actual_line_count.saturating_sub(5).max(1)),
                Some(actual_line_count),
                "",
            );
        }
        return format!("{ws_hint}{snippet}{eof_nl_hint}");
    }

    if clamped_end.saturating_sub(eff_start) + 1 > MAX_NEARBY_LINES - 4 {
        let mut snippet = find_closest_region_snippet(
            ctx.normalized_content,
            ctx.norm_target,
            Some(eff_start),
            Some(clamped_end),
        );
        if snippet.is_empty() {
            snippet =
                find_closest_region_snippet(ctx.normalized_content, ctx.norm_target, None, None);
        }
        if snippet.is_empty() {
            snippet = format_nearby_lines(
                ctx.normalized_content,
                Some(eff_start),
                Some(clamped_end),
                "",
            );
        }
        return format!("{ws_hint}{snippet}{eof_nl_hint}");
    }

    let inline_diff = find_closest_region_inline_diff(
        ctx.normalized_content,
        ctx.norm_target,
        Some(eff_start),
        Some(clamped_end),
    );
    let nearby = format_nearby_lines(
        ctx.normalized_content,
        Some(eff_start),
        Some(clamped_end),
        &inline_diff,
    );
    format!("{ws_hint}{nearby}{eof_nl_hint}")
}

fn build_exact_not_found_hints(ctx: &HunkMatchContext<'_>) -> String {
    let ws_hint = if !ctx.hunk.ignore_indentation {
        detect_whitespace_mismatch_exact(
            ctx.normalized_content,
            ctx.norm_target,
            0,
            ctx.normalized_content.len(),
            false,
            ctx.line_starts,
        )
    } else {
        None
    }
    .map(|h| format!("\n  {}", h.message))
    .unwrap_or_default();
    let inline_diff =
        find_closest_region_inline_diff(ctx.normalized_content, ctx.norm_target, None, None);
    let diff_hint = if inline_diff.is_empty() {
        String::new()
    } else {
        format!("\n  {inline_diff}")
    };
    let eof_nl_hint = detect_eof_trailing_newline_mismatch_hint(
        ctx.normalized_content,
        ctx.norm_target,
        0,
        ctx.normalized_content.len(),
        ctx.hunk.symbol.is_some(),
    )
    .map(|h| format!("\n  Hint: {h}"))
    .unwrap_or_default();
    format!("{ws_hint}{diff_hint}{eof_nl_hint}")
}

fn match_literal_hunk(ctx: &HunkMatchContext<'_>, strict_rev: bool) -> SingleHunkOutcome {
    if ctx.hunk.ignore_indentation {
        match match_ignore_indent_fallback(ctx) {
            IgnoreIndentOutcome::Matched {
                spans,
                adjusted,
                extra_note,
            } => {
                let mut notes = Vec::new();
                if adjusted {
                    notes.push("indent-adjusted".to_string());
                }
                if let Some(note) = extra_note {
                    notes.push(note);
                }
                return SingleHunkOutcome::Matched { spans, notes };
            }
            IgnoreIndentOutcome::Error(err) => return SingleHunkOutcome::Error(err),
            IgnoreIndentOutcome::None => {}
        }
    }

    let mut found_offsets = Vec::new();
    let mut pos = ctx.window_start;
    while pos + ctx.norm_target.len() <= ctx.window_end {
        let Some(rel) = ctx.normalized_content[pos..ctx.window_end].find(ctx.norm_target) else {
            break;
        };
        let found = pos + rel;
        found_offsets.push(found);
        pos = found + ctx.norm_target.len().max(1);
    }

    if !ctx.hunk.replace_all && found_offsets.len() == 1 {
        let first = found_offsets[0];
        let overlap_start = first + next_char_step(ctx.normalized_content, first);
        if overlap_start + ctx.norm_target.len() <= ctx.window_end
            && let Some(rel) =
                ctx.normalized_content[overlap_start..ctx.window_end].find(ctx.norm_target)
        {
            found_offsets.push(overlap_start + rel);
        }
    }

    if found_offsets.is_empty() {
        if let Some((tw_spans, extra_note)) = match_trailing_ws_fallback(ctx) {
            let mut notes = vec!["trailing-ws normalized".to_string()];
            if let Some(note) = extra_note {
                notes.push(note);
            }
            return SingleHunkOutcome::Matched {
                spans: tw_spans,
                notes,
            };
        }
        let hits = global_literal_hits(ctx);
        if !strict_rev && let Some(shifted) = shifted_literal(ctx, &hits) {
            return shifted;
        }
        let hint = build_not_found_diagnostic_hint(ctx, &hits);
        return SingleHunkOutcome::Error(format!(
            "{} hunk #{}: target text not found{}.{hint}",
            ctx.display_path,
            ctx.idx + 1,
            ctx.range_note
        ));
    }

    if found_offsets.len() > 1 && !ctx.hunk.replace_all {
        let match_lines: Vec<usize> = found_offsets
            .iter()
            .map(|&o| offset_to_line(ctx.line_starts, o))
            .collect();
        if let Some((chosen_idx, note)) = disambiguate_by_start_line_only(ctx.hunk, &match_lines) {
            let start = found_offsets[chosen_idx];
            let chosen_line = match_lines[chosen_idx];
            let overlap_start = start + next_char_step(ctx.normalized_content, start);
            let has_same_line_overlap = overlap_start + ctx.norm_target.len() <= ctx.window_end
                && ctx.normalized_content[overlap_start..ctx.window_end]
                    .find(ctx.norm_target)
                    .is_some_and(|rel| {
                        offset_to_line(ctx.line_starts, overlap_start + rel) == chosen_line
                    });
            if !has_same_line_overlap {
                return SingleHunkOutcome::Matched {
                    spans: vec![MatchSpan {
                        start,
                        end: start + ctx.norm_target.len(),
                        replacement: ctx.norm_replacement.to_string(),
                        hunk_index: ctx.idx,
                    }],
                    notes: vec![note],
                };
            }
        }
        let lines = found_offsets
            .iter()
            .take(10)
            .map(|&o| format_match_line_range(ctx.line_starts, o, ctx.norm_target.len(), ""))
            .collect::<Vec<_>>()
            .join(", ");
        let snippets = format_ambiguous_match_snippets(
            ctx.display_path,
            ctx.normalized_content,
            ctx.line_starts,
            &match_lines,
        );
        let disambig_advice = if ctx.hunk.symbol.is_some() {
            "Provide more surrounding context, omit 'symbol', or set replace_all: true."
        } else {
            "Provide start_line/end_line, more surrounding context, or set replace_all: true."
        };
        return SingleHunkOutcome::Error(format!(
            "{} hunk #{}: target matched {} times (lines: {lines}). {disambig_advice}{snippets}",
            ctx.display_path,
            ctx.idx + 1,
            found_offsets.len()
        ));
    }

    let spans = found_offsets
        .into_iter()
        .map(|start| MatchSpan {
            start,
            end: start + ctx.norm_target.len(),
            replacement: ctx.norm_replacement.to_string(),
            hunk_index: ctx.idx,
        })
        .collect();
    SingleHunkOutcome::Matched {
        spans,
        notes: Vec::new(),
    }
}

fn resolve_single_hunk(
    ctx: &HunkMatchContext<'_>,
    stale: bool,
    strict_rev: bool,
) -> SingleHunkOutcome {
    if !stale && let Some(raw_end_target) = ctx.hunk.end_target.as_deref() {
        return match_anchored_range_hunk(ctx, raw_end_target);
    }
    let outcome = if stale || ctx.hunk.patch_anchor.is_some() {
        crate::plan::strict_match::match_exact(ctx, stale)
    } else if ctx.hunk.regex {
        match_regex_hunk(ctx)
    } else {
        match_literal_hunk(ctx, strict_rev)
    };
    let SingleHunkOutcome::Matched { spans, mut notes } = outcome else {
        return outcome;
    };
    if let Some(insert_mode) = ctx.hunk.insert {
        notes.push(format!("insert-{}", insert_mode.as_str()));
        let converted = convert_spans_to_line_insertions(
            spans,
            ctx.normalized_content,
            ctx.line_starts,
            insert_mode,
        );
        SingleHunkOutcome::Matched {
            spans: converted,
            notes,
        }
    } else {
        SingleHunkOutcome::Matched { spans, notes }
    }
}

fn span_intersects_replaced_ranges(
    m_start: usize,
    m_end: usize,
    replaced_ranges: &[(usize, usize)],
) -> bool {
    replaced_ranges.iter().any(|&(rep_start, rep_end)| {
        if rep_start < rep_end {
            m_start < rep_end && rep_start < m_end
        } else {
            m_start < rep_start && rep_start < m_end
        }
    })
}

fn build_prior_hunks_preview(
    normalized_content: &str,
    prior_spans: &[MatchSpan],
) -> Option<(String, Vec<(usize, usize)>)> {
    if prior_spans.is_empty() {
        return None;
    }
    let mut ordered: Vec<&MatchSpan> = prior_spans.iter().collect();
    ordered.sort_by_key(|s| (s.start, s.end, s.hunk_index));
    if ordered.windows(2).any(|pair| pair[1].start < pair[0].end) {
        return None;
    }
    let mut preview = String::with_capacity(normalized_content.len());
    let mut replaced_ranges = Vec::with_capacity(ordered.len());
    let mut cursor = 0usize;
    for sp in ordered {
        preview.push_str(&normalized_content[cursor..sp.start]);
        let rep_start = preview.len();
        preview.push_str(&sp.replacement);
        replaced_ranges.push((rep_start, preview.len()));
        cursor = sp.end;
    }
    preview.push_str(&normalized_content[cursor..]);
    Some((preview, replaced_ranges))
}

fn needle_hits_prior_replacement(
    normalized_content: &str,
    prior_spans: &[MatchSpan],
    needle: &str,
) -> bool {
    if needle.is_empty() {
        return false;
    }
    if let Some((preview, replaced_ranges)) =
        build_prior_hunks_preview(normalized_content, prior_spans)
    {
        let mut pos = 0usize;
        while pos + needle.len() <= preview.len() {
            let Some(rel) = preview[pos..].find(needle) else {
                break;
            };
            let found = pos + rel;
            if span_intersects_replaced_ranges(found, found + needle.len(), &replaced_ranges) {
                return true;
            }
            pos = found + preview[found..].chars().next().map_or(1, char::len_utf8);
        }
        return false;
    }
    prior_spans.iter().any(|sp| sp.replacement.contains(needle))
}

fn hunk_error_is_not_found(err: &str) -> bool {
    err.contains("target text not found")
        || err.contains("regex pattern not found")
        || err.contains("start target not found")
        || err.contains("end_target not found")
}

fn hunk_matches_prior_replacement(
    normalized_content: &str,
    prior_spans: &[MatchSpan],
    hunk: &EditHunk,
    norm_target: &str,
    err: &str,
) -> bool {
    if prior_spans.is_empty() || !hunk_error_is_not_found(err) {
        return false;
    }
    if hunk.regex {
        let Ok(flags) = parse_regex_flags(hunk.regex_flags.as_deref()) else {
            return false;
        };
        let Ok(re) = build_regex(norm_target, flags) else {
            return false;
        };
        if let Some((preview, replaced_ranges)) =
            build_prior_hunks_preview(normalized_content, prior_spans)
        {
            return re.find_iter(&preview).any(|m| {
                !m.is_empty()
                    && span_intersects_replaced_ranges(m.start(), m.end(), &replaced_ranges)
            });
        }
        return prior_spans
            .iter()
            .any(|sp| re.find(&sp.replacement).is_some_and(|m| !m.is_empty()));
    }
    if let Some(raw_end) = hunk.end_target.as_deref()
        && err.contains("end_target not found")
    {
        let norm_end = raw_end.replace("\r\n", "\n");
        let needle = norm_end.strip_suffix('\n').unwrap_or(&norm_end);
        return needle_hits_prior_replacement(normalized_content, prior_spans, needle);
    }
    let needle = if hunk.end_target.is_some() {
        norm_target.strip_suffix('\n').unwrap_or(norm_target)
    } else {
        norm_target
    };
    if needle_hits_prior_replacement(normalized_content, prior_spans, needle) {
        return true;
    }
    if hunk.ignore_indentation && !needle.contains('\n') {
        let trimmed = needle.trim();
        if !trimmed.is_empty() && trimmed != needle {
            return needle_hits_prior_replacement(normalized_content, prior_spans, trimmed);
        }
    }
    false
}

pub(crate) fn plan_hunks_for_content(
    normalized_content: &str,
    hunks: &[EditHunk],
    display_path: &str,
    stale_rev: Option<&str>,
    strict_rev: bool,
) -> HunkPlanResult {
    let line_starts = compute_line_starts(normalized_content);
    let mut spans = Vec::new();
    let mut errors = Vec::new();
    let mut match_notes = Vec::new();

    for (idx, hunk) in hunks.iter().enumerate() {
        if hunk.target.is_empty() {
            errors.push(format!(
                "{display_path} hunk #{}: 'target' must be a non-empty string",
                idx + 1
            ));
            continue;
        }
        if !hunk.regex && hunk.regex_flags.is_some() {
            errors.push(format!(
                "{display_path} hunk #{}: 'regex_flags' requires 'regex: true'",
                idx + 1
            ));
            continue;
        }
        if hunk.regex && hunk.ignore_indentation {
            errors.push(format!(
                "{display_path} hunk #{}: 'regex: true' cannot be combined with 'ignore_indentation: true'",
                idx + 1
            ));
            continue;
        }
        let (window_start, window_end) = match get_line_window_offsets(
            normalized_content,
            &line_starts,
            hunk.start_line.filter(|_| stale_rev.is_none()),
            hunk.end_line.filter(|_| stale_rev.is_none()),
        ) {
            Ok(win) => win,
            Err(err) => {
                errors.push(format!("{display_path} hunk #{}: {err}", idx + 1));
                continue;
            }
        };

        let has_range = hunk.start_line.is_some() || hunk.end_line.is_some();
        let actual_line_count = get_content_line_count(normalized_content, &line_starts);
        let eff_start = hunk.start_line.unwrap_or(1);
        let eff_end = hunk.end_line.unwrap_or_else(|| actual_line_count.max(1));
        let beyond_eof = hunk.start_line.is_some_and(|s| s > actual_line_count)
            || hunk.end_line.is_some_and(|e| e > actual_line_count);
        let eof_note = if beyond_eof {
            let line_word = if actual_line_count == 1 {
                "line"
            } else {
                "lines"
            };
            format!(" (file has {actual_line_count} {line_word})")
        } else {
            String::new()
        };
        let range_note = if !has_range {
            String::new()
        } else if hunk.end_line.is_none() && eff_start > actual_line_count.max(1) {
            format!(" from line {eff_start}{eof_note}")
        } else {
            format!(" within lines {eff_start}-{eff_end}{eof_note}")
        };

        let (norm_target, norm_replacement) = if hunk.patch_anchor.is_some() {
            (
                std::borrow::Cow::Borrowed(hunk.target.as_str()),
                std::borrow::Cow::Borrowed(hunk.replacement.as_str()),
            )
        } else {
            (
                normalize_crlf_cow(&hunk.target),
                normalize_crlf_cow(&hunk.replacement),
            )
        };
        let ctx = HunkMatchContext {
            normalized_content,
            line_starts: &line_starts,
            window_start,
            window_end,
            norm_target: &norm_target,
            norm_replacement: &norm_replacement,
            hunk,
            idx,
            display_path,
            has_range,
            range_note: &range_note,
        };
        match resolve_single_hunk(&ctx, stale_rev.is_some(), strict_rev) {
            SingleHunkOutcome::Matched {
                spans: matched,
                notes,
            } => {
                spans.extend(matched);
                for note in notes {
                    if !match_notes.contains(&note) {
                        match_notes.push(note);
                    }
                }
            }
            SingleHunkOutcome::Error(mut err) => {
                if let Some(rev) = stale_rev {
                    let near = hunk
                        .patch_anchor
                        .as_ref()
                        .and_then(|anchor| anchor.old_start)
                        .or(hunk.start_line);
                    let snippet = crate::plan::closest_region::revision_context(
                        normalized_content,
                        &norm_target,
                        near,
                    );
                    let mismatch_hints = if err.contains("exact target text not found") {
                        build_exact_not_found_hints(&ctx)
                    } else {
                        String::new()
                    };
                    err = format!("{err} [rev:{rev}]{mismatch_hints}\n{snippet}");
                } else {
                    if hunk.patch_anchor.is_some() && err.contains("exact target text not found") {
                        let near = hunk
                            .patch_anchor
                            .as_ref()
                            .and_then(|anchor| anchor.old_start);
                        let mismatch_hints = build_exact_not_found_hints(&ctx);
                        let snippet = crate::plan::closest_region::revision_context(
                            normalized_content,
                            &norm_target,
                            near,
                        );
                        err = format!("{err}{mismatch_hints}\n{snippet}");
                    }
                    if idx > 0
                        && hunk_matches_prior_replacement(
                            normalized_content,
                            &spans,
                            hunk,
                            &norm_target,
                            &err,
                        )
                    {
                        err.push_str("\n  ");
                        err.push_str(PRIOR_HUNK_MATCH_NOTE);
                    }
                }
                errors.push(err);
            }
        }
    }

    if !errors.is_empty() {
        return HunkPlanResult::failed(normalized_content, errors);
    }

    spans.sort_by_key(|s| (s.start, s.end, s.hunk_index));

    let (mut prev_max_end, mut prev_max_hunk) = (0usize, 0usize);
    for (i, curr) in spans.iter().enumerate() {
        if i > 0 && curr.start < prev_max_end {
            let line = offset_to_line(&line_starts, curr.start);
            errors.push(format!(
                "{display_path}: hunk #{} and hunk #{} overlap near line {line}. {OVERLAP_HUNK_NOTE}",
                prev_max_hunk + 1,
                curr.hunk_index + 1
            ));
        }
        if i == 0 || curr.end > prev_max_end {
            prev_max_end = curr.end;
            prev_max_hunk = curr.hunk_index;
        }
    }

    if !errors.is_empty() {
        return HunkPlanResult::failed(normalized_content, errors);
    }

    // Keep whole-context spans for ambiguity and overlap checks. Only changed
    // line runs need encoding, so adjacent mixed CRLF/LF context stays byte-identical.
    let applied_matches = spans.len();
    if hunks.iter().any(|h| h.patch_anchor.is_some()) {
        let mut changes = Vec::new();
        for span in spans {
            if let Some(anchor) = &hunks[span.hunk_index].patch_anchor {
                for (old, new) in &anchor.changes {
                    changes.push(MatchSpan {
                        start: span.start + old.start,
                        end: span.start + old.end,
                        replacement: span.replacement[new.clone()].to_string(),
                        hunk_index: span.hunk_index,
                    });
                }
            } else {
                changes.push(span);
            }
        }
        spans = changes;
    }
    let mut out = String::with_capacity(normalized_content.len());
    let mut cursor = 0usize;
    for span in &spans {
        out.push_str(&normalized_content[cursor..span.start]);
        out.push_str(&span.replacement);
        cursor = span.end;
    }
    out.push_str(&normalized_content[cursor..]);

    HunkPlanResult {
        new_normalized: out,
        applied_matches,
        spans,
        errors: Vec::new(),
        match_notes,
    }
}
