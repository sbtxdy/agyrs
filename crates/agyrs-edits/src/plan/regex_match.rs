//! Regex hunk matching, flag parsing, capture/backreference expansion, and miss diagnostics.

use crate::plan::closest_region::{MAX_NEARBY_LINES, format_nearby_lines};
use crate::plan::diagnostics::{
    find_best_line_for_regex_pattern, format_ambiguous_match_snippets, format_match_line_range,
    get_content_line_count, offset_to_line, split_content_lines,
};
use crate::plan::matcher::{HunkMatchContext, SingleHunkOutcome, disambiguate_by_start_line_only};
use crate::types::MatchSpan;
use regex::{Captures, Regex, RegexBuilder};
use std::collections::HashSet;

pub(crate) const MAX_REGEX_COMPILED_BYTES: usize = 10 * 1024 * 1024;

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ParsedRegexFlags {
    pub(crate) case_insensitive: bool,
    pub(crate) multi_line: bool,
    pub(crate) dot_matches_new_line: bool,
}

pub(crate) fn parse_regex_flags(raw_flags: Option<&str>) -> Result<ParsedRegexFlags, char> {
    let mut flags = ParsedRegexFlags::default();
    if let Some(raw) = raw_flags {
        for ch in raw.chars() {
            match ch {
                'u' => {}
                'i' => flags.case_insensitive = true,
                'm' => flags.multi_line = true,
                's' => flags.dot_matches_new_line = true,
                other => return Err(other),
            }
        }
    }
    Ok(flags)
}

pub(crate) fn build_regex(pattern: &str, flags: ParsedRegexFlags) -> Result<Regex, regex::Error> {
    RegexBuilder::new(pattern)
        .case_insensitive(flags.case_insensitive)
        .multi_line(flags.multi_line)
        .dot_matches_new_line(flags.dot_matches_new_line)
        .size_limit(MAX_REGEX_COMPILED_BYTES)
        .build()
}

enum DollarRef<'a> {
    LiteralDollar,
    WholeMatch,
    BeforeMatch,
    AfterMatch,
    Named(&'a str),
    Index(usize),
}

fn parse_dollar_ref<'a>(
    template: &'a str,
    i: usize,
    declared_names: &HashSet<&str>,
    captures_len: usize,
) -> Option<(DollarRef<'a>, usize)> {
    let bytes = template.as_bytes();
    if i + 1 >= bytes.len() || bytes[i] != b'$' {
        return None;
    }
    let next = bytes[i + 1];
    match next {
        b'$' => Some((DollarRef::LiteralDollar, 2)),
        b'&' => Some((DollarRef::WholeMatch, 2)),
        b'`' => Some((DollarRef::BeforeMatch, 2)),
        b'\'' => Some((DollarRef::AfterMatch, 2)),
        b'<' | b'{' => {
            let close_ch = if next == b'<' { '>' } else { '}' };
            let rel_close = template[i + 2..].find(close_ch)?;
            let group_name = &template[i + 2..i + 2 + rel_close];
            let advance = 2 + rel_close + 1;
            if declared_names.contains(group_name) {
                Some((DollarRef::Named(group_name), advance))
            } else if !group_name.is_empty()
                && group_name.bytes().all(|b| b.is_ascii_digit())
                && let Ok(num) = group_name.parse::<usize>()
                && num < captures_len
            {
                Some((DollarRef::Index(num), advance))
            } else {
                None
            }
        }
        b'0'..=b'9' => {
            let two_digit = (i + 2 < bytes.len() && bytes[i + 2].is_ascii_digit())
                .then(|| template[i + 1..i + 3].parse::<usize>().ok())
                .flatten();
            if let Some(num) = two_digit
                && (1..captures_len).contains(&num)
            {
                return Some((DollarRef::Index(num), 3));
            }
            let one_digit = (next - b'0') as usize;
            (one_digit < captures_len).then_some((DollarRef::Index(one_digit), 2))
        }
        _ => None,
    }
}

fn has_dollar_capture_ref(
    template: &str,
    declared_names: &HashSet<&str>,
    captures_len: usize,
) -> bool {
    let bytes = template.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        match parse_dollar_ref(template, i, declared_names, captures_len) {
            Some((DollarRef::LiteralDollar, adv)) => i += adv,
            Some(_) => return true,
            None => i += 1,
        }
    }
    false
}

fn find_out_of_range_backslash_backref(template: &str, captures_len: usize) -> Option<usize> {
    if captures_len <= 1 {
        return None;
    }
    let bytes = template.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            let bs_start = i;
            while i < bytes.len() && bytes[i] == b'\\' {
                i += 1;
            }
            if i < bytes.len() && matches!(bytes[i], b'1'..=b'9') {
                let followed_by_digit = i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit();
                if !followed_by_digit && ((i - bs_start) & 1) == 1 {
                    let group = (bytes[i] - b'0') as usize;
                    if group >= captures_len {
                        return Some(group);
                    }
                }
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    None
}

fn expand_regex_replacement(
    template: &str,
    caps: &Captures<'_>,
    full_input: &str,
    declared_names: &HashSet<&str>,
    captures_len: usize,
    allow_backslash_backrefs: bool,
) -> String {
    let whole = caps.get(0);
    let match_text = whole.map_or("", |m| m.as_str());
    let match_start = whole.map_or(0, |m| m.start());
    let match_end = whole.map_or(0, |m| m.end());

    let bytes = template.as_bytes();
    let mut out = String::with_capacity(template.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let ch = template[i..].chars().next().unwrap_or('\0');
        let ch_len = ch.len_utf8();
        if ch == '\\' && allow_backslash_backrefs {
            let bs_start = i;
            while i < bytes.len() && bytes[i] == b'\\' {
                i += 1;
            }
            let bs_count = i - bs_start;
            if i < bytes.len() && matches!(bytes[i], b'1'..=b'9') {
                let followed_by_digit = i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit();
                let group = (bytes[i] - b'0') as usize;
                if !followed_by_digit && group < captures_len {
                    for _ in 0..(bs_count / 2) {
                        out.push('\\');
                    }
                    if (bs_count & 1) == 1 {
                        out.push_str(caps.get(group).map_or("", |m| m.as_str()));
                    } else {
                        out.push(bytes[i] as char);
                    }
                    i += 1;
                    continue;
                }
            }
            out.push_str(&template[bs_start..i]);
            continue;
        }
        if let Some((dref, adv)) = parse_dollar_ref(template, i, declared_names, captures_len) {
            match dref {
                DollarRef::LiteralDollar => out.push('$'),
                DollarRef::WholeMatch => out.push_str(match_text),
                DollarRef::BeforeMatch => out.push_str(&full_input[..match_start]),
                DollarRef::AfterMatch => out.push_str(&full_input[match_end..]),
                DollarRef::Named(name) => out.push_str(caps.name(name).map_or("", |m| m.as_str())),
                DollarRef::Index(num) => out.push_str(caps.get(num).map_or("", |m| m.as_str())),
            }
            i += adv;
            continue;
        }
        out.push(ch);
        i += ch_len;
    }
    out
}

fn build_regex_not_found_error(
    ctx: &HunkMatchContext<'_>,
    compiled: &Regex,
    flags: ParsedRegexFlags,
) -> String {
    let mut hint_section = String::new();
    let mut multiline_hit_line: Option<usize> = None;

    if !flags.multi_line
        && (ctx.norm_target.contains('^') || ctx.norm_target.contains('$'))
        && let Ok(ml_re) = build_regex(
            ctx.norm_target,
            ParsedRegexFlags {
                multi_line: true,
                ..flags
            },
        )
        && let Some(m) = ml_re
            .find_iter(&ctx.normalized_content[ctx.window_start..ctx.window_end])
            .find(|m| !m.is_empty())
    {
        let hit_line = offset_to_line(ctx.line_starts, ctx.window_start + m.start());
        multiline_hit_line = Some(hit_line);
        hint_section.push_str(&format!(
            "\n  Hint: pattern uses ^/$ without multiline mode; add regex_flags: \"m\" (would match near line {hit_line})"
        ));
    }

    if multiline_hit_line.is_none()
        && ctx.has_range
        && let Some(m) = compiled
            .find_iter(ctx.normalized_content)
            .find(|m| !m.is_empty())
    {
        let hit_label = format_match_line_range(ctx.line_starts, m.start(), m.len(), "L");
        let outside_msg = match ctx.hunk.symbol.as_deref() {
            Some(sym) => format!(
                "\n  Hint: regex matched outside symbol '{sym}' at {hit_label} — adjust or omit 'symbol'."
            ),
            None => format!(
                "\n  Hint: regex matched outside range at {hit_label} — adjust start_line/end_line or omit them."
            ),
        };
        hint_section.push_str(&outside_msg);
    }

    let line_count = get_content_line_count(ctx.normalized_content, ctx.line_starts);
    let nearby_range = if line_count == 0 {
        None
    } else if let Some(hit_line) = multiline_hit_line {
        Some((hit_line, hit_line))
    } else {
        let eff_start = ctx.hunk.start_line.unwrap_or(1);
        let clamped_end = ctx.hunk.end_line.map_or(line_count, |e| e.min(line_count));
        if ctx.has_range && eff_start <= line_count && clamped_end - eff_start < MAX_NEARBY_LINES {
            Some((eff_start, clamped_end))
        } else {
            let file_lines = split_content_lines(ctx.normalized_content);
            let (scan_start, scan_end, fallback) = if !ctx.has_range {
                (0, line_count - 1, None)
            } else if eff_start > line_count {
                (
                    0,
                    line_count - 1,
                    Some((line_count.saturating_sub(5).max(1), line_count)),
                )
            } else {
                (
                    eff_start - 1,
                    clamped_end - 1,
                    Some((eff_start, clamped_end)),
                )
            };
            find_best_line_for_regex_pattern(
                &file_lines,
                ctx.norm_target,
                scan_start,
                scan_end,
                flags.case_insensitive,
            )
            .map(|l| (l, l))
            .or(fallback)
        }
    };
    let nearby = nearby_range.map_or_else(String::new, |(s, e)| {
        format_nearby_lines(ctx.normalized_content, Some(s), Some(e), "")
    });

    format!(
        "{} hunk #{}: regex pattern not found{}.{hint_section}{nearby}",
        ctx.display_path,
        ctx.idx + 1,
        ctx.range_note
    )
}

pub(crate) fn match_regex_hunk(ctx: &HunkMatchContext<'_>) -> SingleHunkOutcome {
    let flags = match parse_regex_flags(ctx.hunk.regex_flags.as_deref()) {
        Ok(f) => f,
        Err('g') => {
            return SingleHunkOutcome::Error(format!(
                "{} hunk #{}: unsupported regex flag 'g' — use replace_all: true for global replacement (allowed: i, m, s, u)",
                ctx.display_path,
                ctx.idx + 1
            ));
        }
        Err(other) => {
            return SingleHunkOutcome::Error(format!(
                "{} hunk #{}: unsupported regex flag '{other}' (allowed: i, m, s, u)",
                ctx.display_path,
                ctx.idx + 1
            ));
        }
    };

    let compiled = match build_regex(ctx.norm_target, flags) {
        Ok(re) => re,
        Err(err) => {
            return SingleHunkOutcome::Error(format!(
                "{} hunk #{}: invalid regex pattern: {err}",
                ctx.display_path,
                ctx.idx + 1
            ));
        }
    };

    let declared_names: HashSet<&str> = compiled.capture_names().flatten().collect();
    let captures_len = compiled.captures_len();
    let allow_backslash_backrefs = captures_len > 1
        && !has_dollar_capture_ref(ctx.norm_replacement, &declared_names, captures_len);
    if allow_backslash_backrefs
        && let Some(group) = find_out_of_range_backslash_backref(ctx.norm_replacement, captures_len)
    {
        let group_count = captures_len - 1;
        let range_hint = if group_count == 1 {
            "$1".to_string()
        } else {
            format!("$1..${group_count}")
        };
        return SingleHunkOutcome::Error(format!(
            "{} hunk #{}: regex replacement references out-of-range backreference '\\{group}' (pattern has {group_count} capture group(s); use {range_hint} or escape as '\\\\{group}' for a literal backslash)",
            ctx.display_path,
            ctx.idx + 1
        ));
    }

    let window_slice = &ctx.normalized_content[ctx.window_start..ctx.window_end];
    let mut spans = Vec::new();
    for caps in compiled.captures_iter(window_slice) {
        let Some(whole) = caps.get(0) else {
            continue;
        };
        if whole.is_empty() {
            return SingleHunkOutcome::Error(format!(
                "{} hunk #{}: regex matched empty string (zero-length matches are disallowed)",
                ctx.display_path,
                ctx.idx + 1
            ));
        }
        spans.push(MatchSpan {
            start: ctx.window_start + whole.start(),
            end: ctx.window_start + whole.end(),
            replacement: expand_regex_replacement(
                ctx.norm_replacement,
                &caps,
                window_slice,
                &declared_names,
                captures_len,
                allow_backslash_backrefs,
            ),
            hunk_index: ctx.idx,
        });
    }

    if spans.is_empty() {
        return SingleHunkOutcome::Error(build_regex_not_found_error(ctx, &compiled, flags));
    }
    if spans.len() > 1 && !ctx.hunk.replace_all {
        let match_lines: Vec<usize> = spans
            .iter()
            .map(|sp| offset_to_line(ctx.line_starts, sp.start))
            .collect();
        if let Some((chosen_idx, note)) = disambiguate_by_start_line_only(ctx.hunk, &match_lines) {
            return SingleHunkOutcome::Matched {
                spans: vec![spans.swap_remove(chosen_idx)],
                notes: vec!["regex".to_string(), note],
            };
        }
        let lines = spans
            .iter()
            .take(10)
            .map(|sp| format_match_line_range(ctx.line_starts, sp.start, sp.end - sp.start, ""))
            .collect::<Vec<_>>()
            .join(", ");
        let snippets = format_ambiguous_match_snippets(
            ctx.display_path,
            ctx.normalized_content,
            ctx.line_starts,
            &match_lines,
        );
        let disambig_advice = if ctx.hunk.symbol.is_some() {
            "Narrow the pattern, omit 'symbol', or set replace_all: true."
        } else {
            "Provide start_line/end_line, narrow the pattern, or set replace_all: true."
        };
        return SingleHunkOutcome::Error(format!(
            "{} hunk #{}: regex matched {} times (lines: {lines}). {disambig_advice}{snippets}",
            ctx.display_path,
            ctx.idx + 1,
            spans.len()
        ));
    }

    SingleHunkOutcome::Matched {
        spans,
        notes: vec!["regex".to_string()],
    }
}
