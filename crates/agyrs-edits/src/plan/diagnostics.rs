//! Line indexing, char-level inline diff, EOF newline hints, and regex literal token scoring.

use crate::plan::matcher::{HunkMatchContext, get_line_info};
use crate::plan::reindent::get_leading_whitespace;
use agyrs_core::OutlineSymbol;
use agyrs_core::budget::{slice_safe_chars, slice_safe_chars_tail};
use std::borrow::Cow;
use std::cmp::Reverse;
use std::fmt::Write;

const MAX_CONTEXT_CHARS: usize = 30;
const MAX_DIFF_SEGMENT_CHARS: usize = 80;
const MAX_WS_MISMATCH_SCAN_LINES: usize = 5_000;
const MAX_AMBIGUOUS_SNIPPETS: usize = 6;
const MAX_AMBIGUOUS_LINE_CHARS: usize = 100;

pub(crate) fn clip_chars_with_ellipsis(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        format!(
            "{}...",
            slice_safe_chars(text, max_chars.saturating_sub(3).max(1))
        )
    }
}

pub(crate) fn compute_line_starts(text: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    for (idx, b) in text.bytes().enumerate() {
        if b == b'\n' {
            starts.push(idx + 1);
        }
    }
    starts
}

pub(crate) fn offset_to_line(line_starts: &[usize], offset: usize) -> usize {
    line_starts.partition_point(|&start| start <= offset).max(1)
}

pub(crate) fn get_content_line_count(content: &str, line_starts: &[usize]) -> usize {
    if content.is_empty() {
        0
    } else if content.ends_with('\n') && line_starts.len() > 1 {
        line_starts.len() - 1
    } else {
        line_starts.len()
    }
}

pub(crate) fn split_content_lines(normalized_content: &str) -> Vec<&str> {
    if normalized_content.is_empty() {
        return Vec::new();
    }
    if normalized_content == "\n" {
        return vec![""];
    }
    normalized_content
        .strip_suffix('\n')
        .unwrap_or(normalized_content)
        .split('\n')
        .collect()
}

pub(crate) fn format_match_line_range(
    line_starts: &[usize],
    offset: usize,
    byte_len: usize,
    prefix: &str,
) -> String {
    let start_line = offset_to_line(line_starts, offset);
    let end_offset = if byte_len > 0 {
        offset + byte_len - 1
    } else {
        offset
    };
    let end_line = offset_to_line(line_starts, end_offset);
    if start_line == end_line {
        format!("{prefix}{start_line}")
    } else {
        format!("{prefix}{start_line}-{prefix}{end_line}")
    }
}

pub(super) fn enclosing_callable(
    symbols: &[OutlineSymbol],
    line: usize,
) -> Option<(usize, usize, Vec<&str>)> {
    let mut enclosing = symbols
        .iter()
        .filter(|symbol| (symbol.start_line..=symbol.end_line).contains(&line));
    let symbol = enclosing.next()?;
    // Shared declaration lines cannot be scoped safely with a line-based symbol selector.
    if enclosing.next().is_some() || symbol.name.is_empty() || symbol.name.contains(['\r', '\n']) {
        return None;
    }
    if let Some((start, end, mut chain)) = enclosing_callable(&symbol.children, line) {
        chain.insert(0, symbol.name.as_str());
        return Some((start, end, chain));
    }
    matches!(
        symbol.kind.as_str(),
        "fn" | "function" | "method" | "constructor" | "lambda" | "test"
    )
    .then(|| {
        (
            symbol.start_line,
            symbol.end_line,
            vec![symbol.name.as_str()],
        )
    })
}

fn strip_generic_and_last_path_seg(part: &str) -> &str {
    let no_gen = part.split('<').next().unwrap_or(part).trim();
    no_gen
        .rsplit("::")
        .next()
        .unwrap_or(no_gen)
        .rsplit('.')
        .next()
        .unwrap_or(no_gen)
        .trim()
}

fn pick_symbol_selector(
    chain: &[&str],
    start_line: usize,
    end_line: usize,
    resolve_symbol: &dyn Fn(&str) -> Option<(usize, usize)>,
) -> Option<(String, bool)> {
    let target_span = (start_line.max(1), end_line);
    let raw = chain.join("::");
    let fits = |name: &str| name.chars().count() <= MAX_AMBIGUOUS_LINE_CHARS;
    let resolves_uniquely = |name: &str| fits(name) && resolve_symbol(name) == Some(target_span);

    if resolves_uniquely(&raw) {
        return Some((raw, true));
    }
    if let [leaf] = chain {
        let top_level = format!("::{leaf}");
        if resolves_uniquely(&top_level) {
            return Some((top_level, true));
        }
    } else if let [owner, leaf] = chain
        && let Some((tr, ty)) = owner.split_once(" for ")
    {
        for base in [
            strip_generic_and_last_path_seg(ty),
            strip_generic_and_last_path_seg(tr),
        ] {
            if !base.is_empty() {
                let candidate = format!("{base}::{leaf}");
                if resolves_uniquely(&candidate) {
                    return Some((candidate, true));
                }
            }
        }
    }
    fits(&raw).then_some((raw, false))
}

fn grouped_match_lines(
    symbols: &[OutlineSymbol],
    resolve_symbol: &dyn Fn(&str) -> Option<(usize, usize)>,
    lines: &[usize],
) -> Option<(String, usize, bool)> {
    let mut groups: Vec<(usize, String, String)> = Vec::new();
    let mut all_resolvable = true;
    for &line in lines {
        let (start, end, chain) = enclosing_callable(symbols, line)?;
        let (name, resolvable) = pick_symbol_selector(&chain, start, end, resolve_symbol)?;
        all_resolvable &= resolvable;
        if let Some((first, _, rows)) = groups.iter_mut().find(|(_, owner, _)| *owner == name) {
            if *first != start {
                return None;
            }
            let _ = write!(rows, ",{line}");
        } else {
            groups.push((start, name, line.to_string()));
        }
    }
    let width = groups.iter().map(|(_, _, rows)| rows.len()).max()?;
    let mut out = String::new();
    for (_, name, rows) in &groups {
        let _ = write!(out, "\n  L{rows:width$}  {name}");
    }
    Some((out, groups.len(), all_resolvable))
}

fn match_preview(content: &str, starts: &[usize], line: usize, limit: usize) -> String {
    let raw = get_line_info(content, starts, line)
        .text
        .trim_end_matches('\r');
    clip_chars_with_ellipsis(raw, limit).replace('\t', "→")
}

fn append_callable_context(out: &mut String, ctx: &HunkMatchContext<'_>, hits: &[usize]) {
    let count = get_content_line_count(ctx.normalized_content, ctx.line_starts);
    let rows: std::collections::BTreeSet<_> = hits
        .iter()
        .flat_map(|&line| line.saturating_sub(1).max(1)..=(line + 1).min(count))
        .collect();
    // Share the existing preview budget among distinct rows of merged windows.
    let limit = MAX_AMBIGUOUS_LINE_CHARS
        .min(MAX_AMBIGUOUS_SNIPPETS * MAX_AMBIGUOUS_LINE_CHARS / rows.len().max(1));
    for line in rows {
        let mark = if hits.contains(&line) { '>' } else { ' ' };
        let preview = match_preview(ctx.normalized_content, ctx.line_starts, line, limit);
        let _ = write!(out, "\n  {mark} L{line}: {preview}");
    }
}

pub(super) fn format_hunk_ambiguity(
    ctx: &HunkMatchContext<'_>,
    match_lines: &[usize],
    unscoped_advice: &str,
) -> String {
    let advice = if ctx.hunk.symbol.is_none() {
        unscoped_advice
    } else if ctx.hunk.end_target.is_some() {
        "Make the anchors more specific or replace 'symbol' with start_line/end_line."
    } else {
        "Narrow the target, replace 'symbol' with start_line/end_line, or use replace_all: true for all matches in this symbol."
    };
    let mut distinct = match_lines.chunk_by(|a, b| a == b).map(|chunk| chunk[0]);
    let shown: Vec<_> = distinct.by_ref().take(MAX_AMBIGUOUS_SNIPPETS).collect();
    if let Some((mut out, groups, all_resolvable)) =
        grouped_match_lines((ctx.symbols)(), ctx.resolve_symbol, &shown)
    {
        if groups == 1 {
            append_callable_context(&mut out, ctx, &shown);
        }
        if let Some(next) = distinct.next() {
            let omitted = 1 + distinct.count();
            let read =
                serde_json::json!({"slices":[{"path":ctx.display_path,"line":next,"radius":2}]});
            let _ = write!(
                out,
                "\n  ... (+{omitted} more match lines)\n  read_slices {read}"
            );
        }
        if groups > 1
            && all_resolvable
            && ctx.hunk.symbol.is_none()
            && ctx.hunk.end_target.is_none()
            && ctx.hunk.patch_anchor.is_none()
        {
            if ctx.has_range {
                out.push_str("\n  Hint: replace line filters with symbol to scope the target.");
            } else {
                out.push_str("\n  Hint: set symbol to scope the target.");
            }
            return out;
        }
        return format!(" {advice}{out}");
    }
    let snippets = format_ambiguous_match_snippets(
        ctx.display_path,
        ctx.normalized_content,
        ctx.line_starts,
        match_lines,
    );
    format!(" {advice}{snippets}")
}

/// Formats compact single-line previews for ambiguous multi-match errors so callers can
/// disambiguate with `start_line`/`end_line` or extra context without an extra file read.
pub(crate) fn format_ambiguous_match_snippets(
    path: &str,
    normalized_content: &str,
    line_starts: &[usize],
    match_lines: &[usize],
) -> String {
    if match_lines.is_empty() || line_starts.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    let mut shown = 0usize;
    let mut last_line = 0usize;
    let mut slices = Vec::new();
    for &line_num in match_lines {
        if line_num == 0 || line_num > line_starts.len() || line_num == last_line {
            continue;
        }
        if shown >= MAX_AMBIGUOUS_SNIPPETS {
            break;
        }
        last_line = line_num;
        slices.push(serde_json::json!({"path": path, "line": line_num, "radius": 2}));
        let clipped = match_preview(
            normalized_content,
            line_starts,
            line_num,
            MAX_AMBIGUOUS_LINE_CHARS,
        );
        out.push_str(&format!("\n  L{line_num}: {clipped}"));
        shown += 1;
    }
    let distinct_total = {
        let mut prev = 0usize;
        match_lines
            .iter()
            .filter(|&&ln| {
                if ln == 0 || ln > line_starts.len() || ln == prev {
                    false
                } else {
                    prev = ln;
                    true
                }
            })
            .count()
    };
    if distinct_total > shown {
        out.push_str(&format!(
            "\n  ... (+{} more match lines)",
            distinct_total - shown
        ));
    }
    if !slices.is_empty() {
        out.push_str(&format!(
            "\n  read_slices {}",
            serde_json::json!({"slices": slices})
        ));
    }
    out
}

pub(crate) fn get_line_window_offsets(
    text: &str,
    line_starts: &[usize],
    start_line: Option<usize>,
    end_line: Option<usize>,
) -> Result<(usize, usize), String> {
    if let Some(s) = start_line
        && s < 1
    {
        return Err(format!("Invalid start_line: {s} (must be integer >= 1)"));
    }
    if let Some(e) = end_line
        && e < 1
    {
        return Err(format!("Invalid end_line: {e} (must be integer >= 1)"));
    }

    let total_lines = line_starts.len();
    let s_line = start_line.unwrap_or(1);
    if let Some(raw_end) = end_line
        && s_line > raw_end
    {
        return Err(format!(
            "Invalid line range: start_line ({s_line}) > end_line ({raw_end})"
        ));
    }

    let e_line = end_line.map_or(total_lines, |e| e.min(total_lines));
    if s_line > total_lines {
        return Ok((text.len(), text.len()));
    }

    let window_start = line_starts[s_line - 1];
    let window_end = if e_line < total_lines {
        line_starts[e_line]
    } else {
        text.len()
    };
    Ok((window_start, window_end))
}

/// The displayed diff and its position describe the same candidate. Lines are
/// one-based, columns count Unicode scalar values before the first difference.
pub(super) struct Mismatch {
    pub line: usize,
    pub column: usize,
    pub text: String,
}

pub(super) fn format_char_level_mismatch_diagnostic(
    target_block: &str,
    candidate_block: &str,
    candidate_start_line: usize,
) -> Option<Mismatch> {
    let target_lines: Vec<&str> = target_block.split('\n').collect();
    let cand_lines: Vec<&str> = candidate_block.split('\n').collect();
    let common_count = target_lines.len().min(cand_lines.len());

    let (target_line, cand_line, line_num) = if let Some(idx) =
        (0..common_count).find(|&i| target_lines[i] != cand_lines[i])
    {
        (
            target_lines[idx],
            cand_lines[idx],
            candidate_start_line + idx,
        )
    } else if target_lines.len() != cand_lines.len() {
        let t_extra = target_lines.get(common_count).copied().unwrap_or("");
        let c_extra = cand_lines.get(common_count).copied().unwrap_or("");
        if t_extra.is_empty() && c_extra.is_empty() {
            let line_num = candidate_start_line + common_count;
            let text = if target_lines.len() > cand_lines.len() {
                format!(
                    "Diff L{line_num}: {{-\\n-}} (target has extra trailing newline / blank line)"
                )
            } else {
                format!(
                    "Diff L{line_num}: {{+\\n+}} (file has extra trailing newline / blank line)"
                )
            };
            return Some(Mismatch {
                line: line_num,
                column: 0,
                text,
            });
        }
        (t_extra, c_extra, candidate_start_line + common_count)
    } else {
        return None;
    };

    let t_chars: Vec<char> = target_line.chars().collect();
    let c_chars: Vec<char> = cand_line.chars().collect();
    let min_len = t_chars.len().min(c_chars.len());
    let prefix_len = t_chars
        .iter()
        .zip(c_chars.iter())
        .take_while(|(a, b)| a == b)
        .count();
    let suffix_len = t_chars
        .iter()
        .rev()
        .zip(c_chars.iter().rev())
        .take(min_len - prefix_len)
        .take_while(|(a, b)| a == b)
        .count();

    let raw_prefix: String = t_chars[..prefix_len].iter().collect();
    let removed: String = t_chars[prefix_len..t_chars.len() - suffix_len]
        .iter()
        .collect();
    let added: String = c_chars[prefix_len..c_chars.len() - suffix_len]
        .iter()
        .collect();
    let raw_suffix: String = t_chars[t_chars.len() - suffix_len..].iter().collect();

    let bounded_prefix = if raw_prefix.chars().count() <= MAX_CONTEXT_CHARS {
        raw_prefix
    } else {
        format!(
            "...{}",
            slice_safe_chars_tail(&raw_prefix, MAX_CONTEXT_CHARS)
        )
    };
    let bounded_suffix = if raw_suffix.chars().count() <= MAX_CONTEXT_CHARS {
        raw_suffix
    } else {
        format!("{}...", slice_safe_chars(&raw_suffix, MAX_CONTEXT_CHARS))
    };
    let bounded_removed = clip_chars_with_ellipsis(&removed, MAX_DIFF_SEGMENT_CHARS);
    let bounded_added = clip_chars_with_ellipsis(&added, MAX_DIFF_SEGMENT_CHARS);

    let mut mid = String::new();
    if !bounded_removed.is_empty() {
        mid.push_str(&format!("{{-{bounded_removed}-}}"));
    }
    if !bounded_added.is_empty() {
        mid.push_str(&format!("{{+{bounded_added}+}}"));
    }
    Some(Mismatch {
        line: line_num,
        column: prefix_len,
        text: format!("Diff L{line_num}: {bounded_prefix}{mid}{bounded_suffix}"),
    })
}

fn describe_leading_ws(ws: &str) -> String {
    if ws.is_empty() {
        return "none".to_string();
    }
    let tabs = ws.bytes().filter(|&b| b == b'\t').count();
    let spaces = ws.bytes().filter(|&b| b == b' ').count();
    match (tabs, spaces) {
        (1, 0) => "1 tab".to_string(),
        (t, 0) => format!("{t} tabs"),
        (0, 1) => "1 space".to_string(),
        (0, s) => format!("{s} spaces"),
        (t, s) => format!("{t}t+{s}s"),
    }
}

fn analyze_whitespace_mismatch_reasons(target_lines: &[&str], file_slice: &[&str]) -> Vec<String> {
    let mut reasons = Vec::new();
    for (&t_line, &f_line) in target_lines.iter().zip(file_slice.iter()) {
        if t_line == f_line {
            continue;
        }
        let t_lead = get_leading_whitespace(t_line);
        let f_lead = get_leading_whitespace(f_line);
        let reason = if t_lead != f_lead {
            let t_tab = t_lead.contains('\t');
            let f_tab = f_lead.contains('\t');
            let t_sp = t_lead.contains(' ');
            let f_sp = f_lead.contains(' ');
            if (t_tab && t_sp) || (f_tab && f_sp) {
                format!(
                    "mixed tab/space indentation (target: {}, file: {})",
                    describe_leading_ws(t_lead),
                    describe_leading_ws(f_lead)
                )
            } else if !t_tab && f_tab {
                if t_sp {
                    "target uses spaces while file uses tabs".to_string()
                } else {
                    format!(
                        "indentation differs (target: none, file: {})",
                        describe_leading_ws(f_lead)
                    )
                }
            } else if t_tab && !f_tab {
                if f_sp {
                    "target uses tabs while file uses spaces".to_string()
                } else {
                    format!(
                        "indentation differs (target: {}, file: none)",
                        describe_leading_ws(t_lead)
                    )
                }
            } else {
                format!(
                    "indentation differs (target: {}, file: {})",
                    describe_leading_ws(t_lead),
                    describe_leading_ws(f_lead)
                )
            }
        } else if t_line.trim_end_matches([' ', '\t']) == f_line.trim_end_matches([' ', '\t']) {
            "trailing whitespace differs".to_string()
        } else {
            "whitespace differs".to_string()
        };
        if !reasons.contains(&reason) {
            reasons.push(reason);
        }
        if reasons.len() >= 2 {
            break;
        }
    }
    reasons
}

fn find_trimmed_line_matches(
    file_lines: &[&str],
    target_lines: &[&str],
    target_trimmed: &[&str],
    scan_start: usize,
    scan_end_excl: usize,
) -> Vec<usize> {
    let k = target_lines.len();
    if k == 0 || scan_start + k > scan_end_excl {
        return Vec::new();
    }
    let bounded_end = scan_end_excl.min(scan_start.saturating_add(MAX_WS_MISMATCH_SCAN_LINES));
    if scan_start + k > bounded_end {
        return Vec::new();
    }
    let mut hits = Vec::new();
    let mut i = scan_start;
    while i + k <= bounded_end {
        let mut trimmed_eq = true;
        let mut raw_diff = false;
        for j in 0..k {
            let f_line = file_lines[i + j];
            if f_line.trim() != target_trimmed[j] {
                trimmed_eq = false;
                break;
            }
            if f_line != target_lines[j] {
                raw_diff = true;
            }
        }
        if trimmed_eq && raw_diff {
            hits.push(i);
            if hits.len() >= 16 {
                break;
            }
        }
        i += 1;
    }
    hits
}

pub(crate) struct WhitespaceMismatchHint {
    pub(crate) message: String,
    pub(crate) start_line: usize,
    pub(crate) end_line: usize,
    pub(crate) outside_range: bool,
}

/// Detects when a failed literal target matches file lines modulo leading/trailing whitespace
/// (e.g. tab-vs-space or indentation width mismatch), within a bounded line scan budget.
pub(crate) fn detect_whitespace_mismatch(
    normalized_content: &str,
    norm_target: &str,
    window_start: usize,
    window_end: usize,
    has_range: bool,
    line_starts: &[usize],
) -> Option<WhitespaceMismatchHint> {
    detect_whitespace_mismatch_inner(
        normalized_content,
        norm_target,
        window_start,
        window_end,
        has_range,
        line_starts,
        true,
    )
}

pub(crate) fn detect_whitespace_mismatch_exact(
    normalized_content: &str,
    norm_target: &str,
    window_start: usize,
    window_end: usize,
    has_range: bool,
    line_starts: &[usize],
) -> Option<WhitespaceMismatchHint> {
    detect_whitespace_mismatch_inner(
        normalized_content,
        norm_target,
        window_start,
        window_end,
        has_range,
        line_starts,
        false,
    )
}

fn detect_whitespace_mismatch_inner(
    normalized_content: &str,
    norm_target: &str,
    window_start: usize,
    window_end: usize,
    has_range: bool,
    line_starts: &[usize],
    suggest_ignore_indent: bool,
) -> Option<WhitespaceMismatchHint> {
    let body = norm_target.strip_suffix('\n').unwrap_or(norm_target);
    let target_lines: Vec<&str> = body.split('\n').collect();
    let target_trimmed: Vec<&str> = target_lines.iter().map(|l| l.trim()).collect();
    if !target_trimmed.iter().any(|l| !l.is_empty()) {
        return None;
    }

    let file_lines = split_content_lines(normalized_content);
    if file_lines.len() < target_lines.len() {
        return None;
    }

    let win_start_idx = offset_to_line(line_starts, window_start)
        .saturating_sub(1)
        .min(file_lines.len());
    let win_end_excl = if window_end >= normalized_content.len() {
        file_lines.len()
    } else {
        offset_to_line(line_starts, window_end.saturating_sub(1)).min(file_lines.len())
    };

    let mut outside_range = false;
    let mut hits = find_trimmed_line_matches(
        &file_lines,
        &target_lines,
        &target_trimmed,
        win_start_idx,
        win_end_excl,
    );
    if hits.is_empty() && has_range {
        hits = find_trimmed_line_matches(
            &file_lines,
            &target_lines,
            &target_trimmed,
            0,
            file_lines.len(),
        );
        if !hits.is_empty() {
            outside_range = true;
        }
    }
    let &first_idx = hits.first()?;
    let reasons = analyze_whitespace_mismatch_reasons(
        &target_lines,
        &file_lines[first_idx..first_idx + target_lines.len()],
    );
    if reasons.is_empty() {
        return None;
    }
    let start_ln = first_idx + 1;
    let end_ln = first_idx + target_lines.len();
    let loc = if start_ln == end_ln {
        format!("L{start_ln}")
    } else {
        format!("L{start_ln}-L{end_ln}")
    };
    let more_suffix = if hits.len() > 1 {
        format!(" (+{} more)", hits.len() - 1)
    } else {
        String::new()
    };
    let scope_prefix = if outside_range { " outside range" } else { "" };
    let only_trailing = reasons.len() == 1 && reasons[0] == "trailing whitespace differs";
    let advice = if only_trailing {
        "Match trailing whitespace or inspect nearby lines."
    } else if suggest_ignore_indent {
        "Match file indentation (→ = tab) or retry with ignore_indentation: true."
    } else {
        "Match file indentation (→ = tab)."
    };
    Some(WhitespaceMismatchHint {
        message: format!(
            "Whitespace mismatch{scope_prefix} at {loc}{more_suffix}: {}. {advice}",
            reasons.join("; ")
        ),
        start_line: start_ln,
        end_line: end_ln,
        outside_range,
    })
}

pub(crate) fn detect_eof_trailing_newline_mismatch_hint(
    normalized_content: &str,
    norm_target: &str,
    window_start: usize,
    window_end: usize,
    has_symbol: bool,
) -> Option<String> {
    let stripped = norm_target.strip_suffix('\n')?;
    if stripped.is_empty() {
        return None;
    }
    let window_slice = &normalized_content[window_start..window_end];
    if !normalized_content.ends_with('\n') {
        if window_end == normalized_content.len() && window_slice.ends_with(stripped) {
            return Some(
                "target has a trailing newline ('\\n') but the file ends without a trailing newline at EOF; omit the trailing '\\n' in target."
                    .to_string(),
            );
        }
        if normalized_content.ends_with(stripped) {
            let scope_hint = if has_symbol {
                "'symbol'"
            } else {
                "start_line/end_line"
            };
            return Some(format!(
                "target has a trailing newline ('\\n') and the file ends without a trailing newline at EOF; omit the trailing '\\n' in target (and check {scope_hint})."
            ));
        }
    } else if stripped.ends_with('\n')
        && !normalized_content.ends_with("\n\n")
        && window_end == normalized_content.len()
        && window_slice.ends_with(stripped)
    {
        return Some(
            "target has an extra trailing newline ('\\n') at EOF; remove the extra trailing '\\n' in target."
                .to_string(),
        );
    }
    None
}

fn extract_regex_literal_tokens(pattern: &str) -> Vec<String> {
    let chars: Vec<char> = pattern.chars().collect();
    let (mut runs, mut current, mut i) = (Vec::new(), String::new(), 0usize);
    let flush = |cur: &mut String, out: &mut Vec<String>| {
        let trimmed = cur.trim();
        if trimmed.chars().count() >= 2 && !out.iter().any(|s| s == trimmed) {
            out.push(trimmed.to_string());
        }
        cur.clear();
    };

    while i < chars.len() {
        match chars[i] {
            '\\' if i + 1 < chars.len() => {
                let esc = chars[i + 1];
                if esc.is_ascii_alphanumeric() {
                    flush(&mut current, &mut runs);
                } else {
                    current.push(esc);
                }
                i += 2;
            }
            '[' => {
                flush(&mut current, &mut runs);
                i += 1;
                while i < chars.len() && chars[i] != ']' {
                    i += if chars[i] == '\\' { 2 } else { 1 };
                }
                i = (i + 1).min(chars.len());
            }
            '(' if chars.get(i + 1) == Some(&'?') => {
                flush(&mut current, &mut runs);
                i += 2;
                while i < chars.len() && !matches!(chars[i], ':' | '>' | ')') {
                    i += 1;
                }
                i = (i + 1).min(chars.len());
            }
            '{' => {
                flush(&mut current, &mut runs);
                while i < chars.len() && chars[i] != '}' {
                    i += 1;
                }
                i = (i + 1).min(chars.len());
            }
            '(' | ')' | '|' | '^' | '$' | '.' | '+' | '\\' => {
                flush(&mut current, &mut runs);
                i += 1;
            }
            '*' | '?' => {
                current.pop();
                flush(&mut current, &mut runs);
                i += 1;
            }
            ch => {
                current.push(ch);
                i += 1;
            }
        }
    }
    flush(&mut current, &mut runs);
    runs.sort_by(|a, b| {
        b.chars()
            .any(char::is_alphanumeric)
            .cmp(&a.chars().any(char::is_alphanumeric))
            .then_with(|| b.chars().count().cmp(&a.chars().count()))
    });
    runs
}

fn score_lines_for_tokens(
    file_lines: &[&str],
    tokens: &[String],
    scan_start: usize,
    scan_end: usize,
    case_insensitive: bool,
) -> Option<usize> {
    if tokens.is_empty() || scan_start > scan_end || scan_end >= file_lines.len() {
        return None;
    }
    let probe: Vec<(String, usize)> = tokens
        .iter()
        .take(8)
        .map(|t| {
            let key = if case_insensitive {
                t.to_lowercase()
            } else {
                t.clone()
            };
            (key, t.chars().count())
        })
        .collect();

    let mut best: Option<(usize, usize)> = None;
    for (idx, &raw_line) in file_lines
        .iter()
        .enumerate()
        .take(scan_end + 1)
        .skip(scan_start)
    {
        if raw_line.trim().is_empty() {
            continue;
        }
        let haystack: Cow<'_, str> = if case_insensitive {
            Cow::Owned(raw_line.to_lowercase())
        } else {
            Cow::Borrowed(raw_line)
        };
        let score: usize = probe
            .iter()
            .enumerate()
            .filter(|(_, (tok, _))| haystack.contains(tok.as_str()))
            .map(|(pos, (_, weight))| *weight + usize::from(pos == 0) * 2)
            .sum();
        if score > 0 && best.is_none_or(|(_, best_score)| score > best_score) {
            best = Some((idx + 1, score));
        }
    }
    best.map(|(line_num, _)| line_num)
}

pub(crate) fn find_best_line_for_regex_pattern(
    file_lines: &[&str],
    pattern: &str,
    scan_start: usize,
    scan_end: usize,
    case_insensitive: bool,
) -> Option<usize> {
    if file_lines.is_empty() || scan_start > scan_end {
        return None;
    }
    let clamped_end = scan_end.min(file_lines.len() - 1);
    if scan_start > clamped_end {
        return None;
    }
    let tokens = extract_regex_literal_tokens(pattern);
    if tokens.is_empty() {
        return None;
    }
    let mut subtokens: Vec<String> = Vec::new();
    for tok in &tokens {
        for part in tok.split(|c: char| !c.is_alphanumeric() && c != '_') {
            if part.chars().count() >= 3 && !subtokens.iter().any(|s| s == part) {
                subtokens.push(part.to_string());
            }
        }
    }
    subtokens.sort_by_key(|s| Reverse(s.chars().count()));

    let mut attempts = vec![(&tokens, case_insensitive), (&subtokens, case_insensitive)];
    if !case_insensitive {
        attempts.push((&tokens, true));
        attempts.push((&subtokens, true));
    }
    attempts.into_iter().find_map(|(toks, ci)| {
        score_lines_for_tokens(file_lines, toks, scan_start, clamped_end, ci)
    })
}
