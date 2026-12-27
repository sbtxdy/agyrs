//! Closest-region scoring and nearby-line snippet rendering for failed hunks.

use crate::plan::diagnostics::{
    Mismatch, clip_chars_with_ellipsis, detect_eof_trailing_newline_mismatch_hint,
    detect_whitespace_mismatch, format_char_level_mismatch_diagnostic, split_content_lines,
};
use regex::Regex;
use std::collections::HashSet;
use std::sync::OnceLock;

pub(crate) const MAX_NEARBY_LINES: usize = 26;

fn visualize_leading_tabs(line_text: &str) -> (String, bool) {
    let idx = line_text
        .bytes()
        .take_while(|&b| b == b'\t' || b == b' ')
        .count();
    let leading = &line_text[..idx];
    if !leading.contains('\t') {
        (line_text.to_string(), false)
    } else {
        (
            format!("{}{}", leading.replace('\t', "→"), &line_text[idx..]),
            true,
        )
    }
}

// Keep familiar context when the first difference is already visible. Otherwise
// slide the same number of lines, including at EOF where a line may be missing.
fn focus_window(
    from: usize,
    to: usize,
    (lower, upper): (usize, usize),
    diff: Option<&Mismatch>,
) -> (usize, usize) {
    let Some(line) = diff.map(|d| d.line.clamp(lower, upper)) else {
        return (from, to);
    };
    if (from..=to).contains(&line) {
        return (from, to);
    }
    let span = (to - from).min(upper - lower);
    let first = line.saturating_sub(span / 2).clamp(lower, upper - span);
    (first, first + span)
}

fn clip_snippet(line: &str, number: usize, limit: usize, diff: Option<&Mismatch>) -> String {
    // The usual clip reserves three characters for the final ellipsis.
    if let Some(d) = diff.filter(|d| d.line == number && d.column >= limit - 3) {
        let len = line.chars().count();
        if len > limit {
            let start = d.column.saturating_sub(limit / 2).min(len - (limit - 3));
            let tail = agyrs_core::budget::slice_safe_chars_tail(line, len - start);
            return format!("...{}", clip_chars_with_ellipsis(tail, limit - 3));
        }
    }
    clip_chars_with_ellipsis(line, limit)
}

fn render_clipped_snippet_lines(
    lines: &[&str],
    from: usize,
    to: usize,
    diff: Option<&Mismatch>,
) -> (Vec<String>, bool) {
    let mut snippet = Vec::new();
    let mut has_leading_tab = false;
    for ln in from..=to {
        let raw = lines.get(ln - 1).copied().unwrap_or("");
        let (rendered, had_tab) = visualize_leading_tabs(raw);
        has_leading_tab |= had_tab;
        snippet.push(format!(
            "    {ln}: {}",
            clip_snippet(&rendered, ln, 160, diff)
        ));
    }
    (snippet, has_leading_tab)
}

pub(super) fn format_nearby_lines(
    text: &str,
    start_line: Option<usize>,
    end_line: Option<usize>,
    diff: Option<&Mismatch>,
) -> String {
    if text.is_empty() || (start_line.is_none() && end_line.is_none()) {
        return String::new();
    }
    let lines = split_content_lines(text);
    let raw_from = start_line
        .or(end_line)
        .unwrap_or(1)
        .saturating_sub(2)
        .max(1);
    let raw_to = end_line
        .or(start_line)
        .unwrap_or(1)
        .saturating_add(2)
        .min(lines.len());
    if raw_to < raw_from {
        return String::new();
    }
    let to = raw_to.min(raw_from + MAX_NEARBY_LINES - 1);
    let (from, to) = focus_window(raw_from, to, (raw_from, raw_to), diff);
    let (snippet, has_leading_tab) = render_clipped_snippet_lines(&lines, from, to, diff);
    let tab_legend = if has_leading_tab { " (→ = tab)" } else { "" };
    let before = if from > raw_from {
        format!(
            "\n    ... ({} earlier lines in range omitted)",
            from - raw_from
        )
    } else {
        String::new()
    };
    let after = if to < raw_to {
        format!("\n    ... ({} more lines in range omitted)", raw_to - to)
    } else {
        String::new()
    };
    let diff_section = diff.map_or_else(String::new, |d| format!("\n  {}", d.text));
    format!(
        "\n  Nearby lines ({from}-{to}){tab_legend}:{diff_section}{before}\n{}{after}",
        snippet.join("\n")
    )
}

fn extract_line_tokens(trimmed_line: &str) -> Vec<String> {
    static TOKEN_RE: OnceLock<Regex> = OnceLock::new();
    let re = TOKEN_RE.get_or_init(|| {
        Regex::new(r"[A-Za-z0-9_$]{3,}|[\u{4e00}-\u{9fff}]{2,}").expect("valid regex")
    });
    let tokens: Vec<String> = re
        .find_iter(trimmed_line)
        .map(|m| m.as_str().to_string())
        .collect();
    if !tokens.is_empty() {
        return tokens;
    }
    trimmed_line
        .split_whitespace()
        .filter(|s| s.chars().count() >= 2)
        .map(ToString::to_string)
        .collect()
}

fn is_substantive_substring_candidate(line: &str) -> bool {
    line.chars().count() >= 4
        && line
            .chars()
            .any(|c| c.is_alphanumeric() || c == '_' || c == '$')
}

fn has_sufficient_token_overlap(line: &str, target_tokens: &HashSet<String>) -> Option<usize> {
    if target_tokens.is_empty() {
        return None;
    }
    let hits = extract_line_tokens(line)
        .iter()
        .filter(|tok| target_tokens.contains(*tok))
        .count();
    (hits >= 2 || (hits >= 1 && target_tokens.len() <= 2 && hits == target_tokens.len()))
        .then_some(hits)
}

struct HunkAnchor<'a> {
    text: &'a str,
    idx: usize,
    tokens: HashSet<String>,
}

fn select_hunk_anchors<'a>(
    norm_target_lines: &[&'a str],
    non_empty_indices: &[usize],
) -> (Vec<HunkAnchor<'a>>, HashSet<usize>) {
    let first_idx = non_empty_indices
        .iter()
        .copied()
        .find(|&idx| norm_target_lines[idx].chars().count() >= 6)
        .unwrap_or(non_empty_indices[0]);
    let longest_idx = non_empty_indices
        .iter()
        .copied()
        .max_by_key(|&idx| norm_target_lines[idx].chars().count())
        .unwrap_or(non_empty_indices[0]);
    let last_idx = *non_empty_indices.last().unwrap_or(&non_empty_indices[0]);

    let mut anchor_indices = HashSet::from([first_idx, longest_idx]);
    if norm_target_lines[last_idx].chars().count() >= 8 {
        anchor_indices.insert(last_idx);
    }
    let mut ordered: Vec<usize> = anchor_indices.iter().copied().collect();
    ordered.sort_unstable();
    let anchors = ordered
        .into_iter()
        .map(|idx| HunkAnchor {
            text: norm_target_lines[idx],
            idx,
            tokens: extract_line_tokens(norm_target_lines[idx])
                .into_iter()
                .collect(),
        })
        .collect();
    (anchors, anchor_indices)
}

fn matches_anchor_line(line: &str, anchor: &HunkAnchor<'_>) -> bool {
    line == anchor.text
        || (anchor.text.chars().count() >= 8
            && ((is_substantive_substring_candidate(anchor.text) && line.contains(anchor.text))
                || (is_substantive_substring_candidate(line) && anchor.text.contains(line))))
        || has_sufficient_token_overlap(line, &anchor.tokens).is_some()
}

fn score_candidate_window(
    cand_start: isize,
    scan_start: usize,
    scan_end: usize,
    score_indices: &[usize],
    trimmed_file_lines: &[&str],
    target_lines: &[&str],
    target_token_sets: &[HashSet<String>],
) -> f64 {
    let mut total = 0.0f64;
    for &k in score_indices {
        let f_idx_signed = cand_start + k as isize;
        if f_idx_signed < scan_start as isize || f_idx_signed > scan_end as isize {
            continue;
        }
        let f_idx = f_idx_signed as usize;
        if f_idx >= trimmed_file_lines.len() {
            continue;
        }
        let (f_line, t_line) = (trimmed_file_lines[f_idx], target_lines[k]);
        if f_line.is_empty() || t_line.is_empty() {
            continue;
        }
        let t_tokens = &target_token_sets[k];
        let t_char_len = t_line.chars().count();
        let is_high_entropy = t_char_len >= 12 && t_tokens.len() >= 2;
        if f_line == t_line {
            total += if is_high_entropy {
                8.0 + (t_char_len as f64 / 14.0).min(6.0)
            } else {
                4.0
            };
        } else if t_char_len >= 8
            && ((is_substantive_substring_candidate(t_line) && f_line.contains(t_line))
                || (is_substantive_substring_candidate(f_line) && t_line.contains(f_line)))
        {
            total += if is_high_entropy { 6.0 } else { 3.5 };
        } else if let Some(hits) = has_sufficient_token_overlap(f_line, t_tokens) {
            let weight = if is_high_entropy { 4.5 } else { 3.0 };
            total += weight * (hits as f64 / t_tokens.len() as f64);
        }
    }
    total
}

struct ClosestRegionMatch<'a> {
    file_lines: Vec<&'a str>,
    target_line_count: usize,
    best_start: usize,
    diff: Option<Mismatch>,
    eof_missing_trailing_nl: bool,
}

fn find_closest_region_match<'a>(
    normalized_content: &'a str,
    norm_target: &str,
    range_start_line: Option<usize>,
    range_end_line: Option<usize>,
) -> Option<ClosestRegionMatch<'a>> {
    let file_lines = split_content_lines(normalized_content);
    if file_lines.is_empty() {
        return None;
    }

    let raw_target_body = norm_target.strip_suffix('\n').unwrap_or(norm_target);
    let raw_target_lines: Vec<&str> = raw_target_body.split('\n').collect();
    let norm_target_lines: Vec<&str> = raw_target_lines.iter().map(|l| l.trim()).collect();
    let non_empty_indices: Vec<usize> = norm_target_lines
        .iter()
        .enumerate()
        .filter_map(|(idx, l)| (!l.is_empty()).then_some(idx))
        .collect();
    if non_empty_indices.is_empty() {
        return None;
    }

    let first_non_empty_idx = non_empty_indices[0];
    let (anchors, anchor_indices) = select_hunk_anchors(&norm_target_lines, &non_empty_indices);
    let target_token_sets: Vec<HashSet<String>> = norm_target_lines
        .iter()
        .map(|tl| {
            if tl.is_empty() {
                HashSet::new()
            } else {
                extract_line_tokens(tl).into_iter().collect()
            }
        })
        .collect();
    let trimmed_file_lines: Vec<&str> = file_lines.iter().map(|l| l.trim()).collect();

    let scan_start = range_start_line.unwrap_or(1).saturating_sub(1);
    let scan_end = range_end_line
        .unwrap_or(trimmed_file_lines.len())
        .min(trimmed_file_lines.len())
        .saturating_sub(1);
    if scan_start > scan_end {
        return None;
    }

    let mut score_index_set: HashSet<usize> = non_empty_indices.iter().take(10).copied().collect();
    score_index_set.extend(anchor_indices);
    let mut score_indices: Vec<usize> = score_index_set.into_iter().collect();
    score_indices.sort_unstable();

    let min_cand_start = scan_start as isize - first_non_empty_idx as isize;
    let mut evaluated_starts = HashSet::new();
    let mut best_start: Option<isize> = None;
    let mut best_score = 0.0f64;

    for (i, &line) in trimmed_file_lines
        .iter()
        .enumerate()
        .take(scan_end + 1)
        .skip(scan_start)
    {
        if line.is_empty() {
            continue;
        }
        for anchor in &anchors {
            if !matches_anchor_line(line, anchor) {
                continue;
            }
            let cand_start =
                (i as isize - anchor.idx as isize).clamp(min_cand_start, scan_end as isize);
            if !evaluated_starts.insert(cand_start) {
                continue;
            }
            let score = score_candidate_window(
                cand_start,
                scan_start,
                scan_end,
                &score_indices,
                &trimmed_file_lines,
                &norm_target_lines,
                &target_token_sets,
            );
            if score > best_score {
                best_score = score;
                best_start = Some(cand_start);
            }
        }
    }

    if (best_start.is_none() || best_score < 2.5)
        && raw_target_lines.len() == 1
        && let Some(&target_norm) = norm_target_lines.first()
        && target_norm.chars().count() >= 6
    {
        let t_chars: Vec<char> = target_norm.chars().collect();
        let mut best_single: Option<(usize, f64)> = None;
        for (i, &line) in trimmed_file_lines
            .iter()
            .enumerate()
            .take(scan_end + 1)
            .skip(scan_start)
        {
            if line.is_empty() {
                continue;
            }
            let f_chars: Vec<char> = line.chars().collect();
            let prefix = t_chars
                .iter()
                .zip(f_chars.iter())
                .take_while(|(a, b)| a == b)
                .count();
            let max_suffix = t_chars.len().min(f_chars.len()).saturating_sub(prefix);
            let suffix = t_chars
                .iter()
                .rev()
                .zip(f_chars.iter().rev())
                .take(max_suffix)
                .take_while(|(a, b)| a == b)
                .count();
            let ratio = (prefix + suffix) as f64 / t_chars.len().max(f_chars.len()) as f64;
            if ratio >= 0.70 && best_single.is_none_or(|(_, prev)| ratio > prev) {
                best_single = Some((i, ratio));
            }
        }
        if let Some((idx, _)) = best_single {
            best_start = Some(idx as isize);
            best_score = 3.0;
        }
    }

    let best_start = best_start?;
    if best_score < 2.5 {
        return None;
    }

    let aligned_start = best_start.max(0) as usize;
    let display_start = (best_start + first_non_empty_idx as isize)
        .clamp(0, (file_lines.len() - 1) as isize) as usize;
    let candidate_end = (aligned_start + raw_target_lines.len()).min(file_lines.len());
    let candidate_slice = file_lines[aligned_start..candidate_end].join("\n");
    let eof_missing_trailing_nl = norm_target.ends_with('\n')
        && candidate_end == file_lines.len()
        && !normalized_content.ends_with('\n');
    let mut diff =
        format_char_level_mismatch_diagnostic(raw_target_body, &candidate_slice, aligned_start + 1);
    if diff.is_none() && eof_missing_trailing_nl {
        diff = Some(Mismatch {
            line: candidate_end,
            column: file_lines[candidate_end - 1].chars().count(),
            text: format!(
                "Diff L{candidate_end}: trailing newline mismatch ({{-\\n-}}{{+<no trailing newline at EOF>+}})"
            ),
        });
    }

    Some(ClosestRegionMatch {
        file_lines,
        target_line_count: raw_target_lines
            .len()
            .saturating_sub(first_non_empty_idx)
            .max(1),
        best_start: display_start,
        diff,
        eof_missing_trailing_nl,
    })
}

pub(crate) fn revision_context(text: &str, target: &str, hint: Option<usize>) -> String {
    use std::fmt::Write;
    let lines = split_content_lines(text);
    if lines.is_empty() {
        return "(empty file)".into();
    }
    let exact_line = (!target.is_empty())
        .then(|| {
            let mut matches = text
                .match_indices(target)
                .map(|(offset, _)| text[..offset].bytes().filter(|b| *b == b'\n').count() + 1);
            match hint {
                Some(target_line) => matches.min_by_key(|&ln| ln.abs_diff(target_line)),
                None => matches.next(),
            }
        })
        .flatten();
    let closest = if exact_line.is_none() && !target.is_empty() {
        find_closest_region_match(text, target, None, None)
    } else {
        None
    };
    let diff = closest.as_ref().and_then(|m| m.diff.as_ref());
    let center = exact_line
        .or_else(|| closest.as_ref().map(|m| m.best_start + 1))
        .or(hint)
        .unwrap_or(1)
        .clamp(1, lines.len());
    let from = center.saturating_sub(8).max(1);
    let to = center.saturating_add(8).min(lines.len());
    let (from, to) = focus_window(from, to, (1, lines.len()), diff);
    let mut out = format!("Current lines {from}-{to}:");
    for (i, line) in lines[from - 1..to].iter().enumerate() {
        let _ = write!(
            out,
            "\n  {} | {}",
            from + i,
            clip_snippet(line, from + i, 240, diff)
        );
    }
    out
}

pub(super) fn find_closest_region_inline_diff(
    normalized_content: &str,
    norm_target: &str,
    range_start_line: Option<usize>,
    range_end_line: Option<usize>,
) -> Option<Mismatch> {
    find_closest_region_match(
        normalized_content,
        norm_target,
        range_start_line,
        range_end_line,
    )
    .and_then(|m| m.diff)
}

pub(crate) fn find_closest_region_snippet(
    normalized_content: &str,
    norm_target: &str,
    range_start_line: Option<usize>,
    range_end_line: Option<usize>,
) -> String {
    let Some(m) = find_closest_region_match(
        normalized_content,
        norm_target,
        range_start_line,
        range_end_line,
    ) else {
        return String::new();
    };
    let span = m.target_line_count.clamp(4, 8);
    let from = (m.best_start + 1).saturating_sub(2).max(1);
    let to = (m.best_start + 1 + span + 2)
        .min(from + 13)
        .min(m.file_lines.len());
    let lower = range_start_line.unwrap_or(1).saturating_sub(2).max(1);
    let upper = range_end_line
        .unwrap_or(m.file_lines.len())
        .saturating_add(2)
        .min(m.file_lines.len());
    let (from, to) = focus_window(from, to.min(upper), (lower, upper), m.diff.as_ref());
    let (mut snippet, has_leading_tab) =
        render_clipped_snippet_lines(&m.file_lines, from, to, m.diff.as_ref());
    if m.eof_missing_trailing_nl
        && to == m.file_lines.len()
        && let Some(last_line) = snippet.last_mut()
    {
        last_line.push_str(" <no trailing newline at EOF>");
    }
    let tab_legend = if has_leading_tab { " (→ = tab)" } else { "" };
    let diff_section = m
        .diff
        .map_or_else(String::new, |d| format!("\n  {}", d.text));
    format!(
        "\n  Closest match near line {} (lines {from}-{to}){tab_legend}:{diff_section}\n{}",
        m.best_start + 1,
        snippet.join("\n")
    )
}

pub(crate) struct TargetMissHintContext<'a> {
    pub(crate) content: &'a str,
    pub(crate) line_starts: &'a [usize],
    pub(crate) line_count: usize,
    pub(crate) norm_target: &'a str,
    pub(crate) window_start: usize,
    pub(crate) window_end: usize,
    pub(crate) search_start: usize,
    pub(crate) search_end: usize,
    pub(crate) has_range: bool,
    pub(crate) ignore_indentation: bool,
    pub(crate) has_symbol: bool,
}

pub(crate) fn build_target_miss_hint(ctx: TargetMissHintContext<'_>) -> String {
    let ws_match = if !ctx.ignore_indentation {
        detect_whitespace_mismatch(
            ctx.content,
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
        ctx.content,
        ctx.norm_target,
        ctx.window_start,
        ctx.window_end,
        ctx.has_symbol,
    )
    .map(|h| format!("\n  Hint: {h}"))
    .unwrap_or_default();

    if !ctx.has_range {
        let snippet = find_closest_region_snippet(ctx.content, ctx.norm_target, None, None);
        return format!("{ws_hint}{snippet}{eof_nl_hint}");
    }

    if let Some(ws) = ws_match.as_ref().filter(|m| m.outside_range) {
        let inline_diff = find_closest_region_inline_diff(
            ctx.content,
            ctx.norm_target,
            Some(ws.start_line),
            Some(ws.end_line),
        );
        let nearby = format_nearby_lines(
            ctx.content,
            Some(ws.start_line),
            Some(ws.end_line),
            inline_diff.as_ref(),
        );
        return format!("{ws_hint}{nearby}{eof_nl_hint}");
    }

    if ctx.line_count == 0 {
        return format!("{ws_hint}{eof_nl_hint}");
    }
    if ctx.search_start > ctx.line_count {
        let mut snippet = find_closest_region_snippet(ctx.content, ctx.norm_target, None, None);
        if snippet.is_empty() {
            snippet = format_nearby_lines(
                ctx.content,
                Some(ctx.line_count.saturating_sub(5).max(1)),
                Some(ctx.line_count),
                None,
            );
        }
        return format!("{ws_hint}{snippet}{eof_nl_hint}");
    }

    let eff_end = ctx.search_end.min(ctx.line_count);
    if eff_end.saturating_sub(ctx.search_start) + 1 > MAX_NEARBY_LINES - 4 {
        let mut snippet = find_closest_region_snippet(
            ctx.content,
            ctx.norm_target,
            Some(ctx.search_start),
            Some(eff_end),
        );
        if snippet.is_empty() {
            snippet = find_closest_region_snippet(ctx.content, ctx.norm_target, None, None);
        }
        if snippet.is_empty() {
            snippet = format_nearby_lines(ctx.content, Some(ctx.search_start), Some(eff_end), None);
        }
        return format!("{ws_hint}{snippet}{eof_nl_hint}");
    }

    let inline_diff = find_closest_region_inline_diff(
        ctx.content,
        ctx.norm_target,
        Some(ctx.search_start),
        Some(eff_end),
    );
    let nearby = format_nearby_lines(
        ctx.content,
        Some(ctx.search_start),
        Some(eff_end),
        inline_diff.as_ref(),
    );
    format!("{ws_hint}{nearby}{eof_nl_hint}")
}
