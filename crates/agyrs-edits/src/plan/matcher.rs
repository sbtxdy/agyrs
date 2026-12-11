//! Single-hunk matching primitives: `start_line` disambiguation, trailing-ws tolerance, and `ignore_indentation`.

use crate::plan::diagnostics::{format_ambiguous_match_snippets, offset_to_line};
use crate::plan::reindent::{
    detect_file_indent_step, get_leading_whitespace, measure_indent_cols, reindent_replacement,
};
use crate::types::{EditHunk, MatchSpan};

/// When `start_line` is provided without `end_line` (and `replace_all` is false),
/// disambiguate multiple matches by choosing the unique match starting at `start_line`,
/// or if none starts at `start_line`, the unique match on the first matched line >= `start_line`.
pub(crate) fn disambiguate_by_start_line_only(
    hunk: &EditHunk,
    match_start_lines: &[usize],
) -> Option<(usize, String)> {
    if hunk.replace_all || hunk.end_line.is_some() {
        return None;
    }
    let req_start = hunk.start_line?;
    if match_start_lines.len() <= 1 {
        return None;
    }

    let exact: Vec<usize> = match_start_lines
        .iter()
        .enumerate()
        .filter_map(|(idx, &line)| (line == req_start).then_some(idx))
        .collect();
    if exact.len() == 1 {
        return Some((exact[0], format!("disambiguated at L{req_start}")));
    }
    if exact.len() > 1 {
        return None;
    }

    let first_idx = match_start_lines
        .iter()
        .position(|&line| line >= req_start)?;
    let first_line = match_start_lines[first_idx];
    if match_start_lines
        .iter()
        .filter(|&&l| l == first_line)
        .count()
        == 1
    {
        return Some((
            first_idx,
            format!("first match from L{req_start} at L{first_line}"),
        ));
    }
    None
}

pub(crate) struct HunkMatchContext<'a> {
    pub(crate) normalized_content: &'a str,
    pub(crate) line_starts: &'a [usize],
    pub(crate) window_start: usize,
    pub(crate) window_end: usize,
    pub(crate) norm_target: &'a str,
    pub(crate) norm_replacement: &'a str,
    pub(crate) hunk: &'a EditHunk,
    pub(crate) idx: usize,
    pub(crate) display_path: &'a str,
    pub(crate) has_range: bool,
    pub(crate) range_note: &'a str,
}

pub(crate) enum SingleHunkOutcome {
    Matched {
        spans: Vec<MatchSpan>,
        notes: Vec<String>,
    },
    Error(String),
}

pub(crate) struct LineInfo<'a> {
    pub(crate) start: usize,
    pub(crate) text_end: usize,
    pub(crate) full_end: usize,
    pub(crate) text: &'a str,
}

pub(crate) fn get_line_info<'a>(
    content: &'a str,
    line_starts: &[usize],
    line_num: usize,
) -> LineInfo<'a> {
    let idx = line_num - 1;
    let start = line_starts[idx];
    let full_end = if idx + 1 < line_starts.len() {
        line_starts[idx + 1]
    } else {
        content.len()
    };
    let has_nl = full_end > start && content.as_bytes()[full_end - 1] == b'\n';
    let text_end = if has_nl { full_end - 1 } else { full_end };
    LineInfo {
        start,
        text_end,
        full_end,
        text: &content[start..text_end],
    }
}

struct TrimLineSeg {
    norm_start: usize,
    norm_end: usize,
    orig_start: usize,
    orig_end: usize,
}

struct TrailingWsMap {
    norm: String,
    segs: Vec<TrimLineSeg>,
}

impl TrailingWsMap {
    fn from_text(text: &str) -> Self {
        let mut norm = String::with_capacity(text.len());
        let mut segs = Vec::new();
        let mut orig_pos = 0usize;
        for (i, line) in text.split('\n').enumerate() {
            if i > 0 {
                norm.push('\n');
                orig_pos += 1;
            }
            let trimmed = line.trim_end_matches([' ', '\t']);
            let norm_start = norm.len();
            norm.push_str(trimmed);
            segs.push(TrimLineSeg {
                norm_start,
                norm_end: norm.len(),
                orig_start: orig_pos,
                orig_end: orig_pos + line.len(),
            });
            orig_pos += line.len();
        }
        Self { norm, segs }
    }

    fn map_span(
        &self,
        norm_start: usize,
        norm_end_excl: usize,
        leading_blank: bool,
        trailing_blank: bool,
    ) -> (usize, usize) {
        let s_idx = self
            .segs
            .partition_point(|s| s.norm_start <= norm_start)
            .saturating_sub(1);
        let s = &self.segs[s_idx];
        let orig_start = if leading_blank {
            s.orig_start
        } else if norm_start == s.norm_end {
            s.orig_end
        } else {
            s.orig_start + (norm_start - s.norm_start)
        };

        let last_byte = norm_end_excl - 1;
        let e_idx = self
            .segs
            .partition_point(|seg| seg.norm_start <= last_byte)
            .saturating_sub(1);
        let e = &self.segs[e_idx];
        let orig_end = if trailing_blank {
            self.segs[e_idx + 1].orig_end
        } else if last_byte == e.norm_end {
            e.orig_end + 1
        } else if norm_end_excl == e.norm_end {
            e.orig_end
        } else {
            e.orig_start + (norm_end_excl - e.norm_start)
        };
        (orig_start, orig_end)
    }

    fn ends_at_line_end(&self, norm_end_excl: usize) -> bool {
        norm_end_excl == self.norm.len() || self.norm.as_bytes().get(norm_end_excl) == Some(&b'\n')
    }
}

fn is_ascii_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn strip_trailing_ws_text(text: &str) -> String {
    text.split('\n')
        .map(|line| line.trim_end_matches([' ', '\t']))
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) fn match_trailing_ws_fallback(
    ctx: &HunkMatchContext<'_>,
) -> Option<(Vec<MatchSpan>, Option<String>)> {
    let tw_mapped =
        TrailingWsMap::from_text(&ctx.normalized_content[ctx.window_start..ctx.window_end]);
    let tw_target = strip_trailing_ws_text(ctx.norm_target);
    if !tw_target.chars().any(|c| !c.is_whitespace()) {
        return None;
    }

    // When trailing whitespace was stripped from the final line of `norm_target`,
    // only accept hits whose stripped end aligns with a line end / EOF (and whose
    // single-line identifier start does not split an identifier mid-word).
    let target_trimmed_end = ctx.norm_target.ends_with([' ', '\t']);
    let leading_blank = tw_target.starts_with('\n') && ctx.norm_target.starts_with([' ', '\t']);
    let trailing_blank = tw_target.ends_with('\n') && target_trimmed_end;
    let map_hit =
        |hit| tw_mapped.map_span(hit, hit + tw_target.len(), leading_blank, trailing_blank);
    let single_line_word_start = target_trimmed_end
        && !tw_target.contains('\n')
        && tw_target
            .as_bytes()
            .first()
            .is_some_and(|&b| is_ascii_word_byte(b));
    let is_valid_hit = |hit: usize| -> bool {
        if leading_blank && hit > 0 && tw_mapped.norm.as_bytes()[hit - 1] != b'\n' {
            return false;
        }
        if !target_trimmed_end {
            return true;
        }
        if !tw_mapped.ends_at_line_end(hit + tw_target.len()) {
            return false;
        }
        if single_line_word_start
            && hit > 0
            && is_ascii_word_byte(tw_mapped.norm.as_bytes()[hit - 1])
        {
            return false;
        }
        true
    };
    let next_char_step = |pos: usize| -> usize {
        tw_mapped.norm[pos..]
            .chars()
            .next()
            .map_or(1, char::len_utf8)
    };
    let find_next_valid = |mut pos: usize| -> Option<usize> {
        while pos + tw_target.len() <= tw_mapped.norm.len() {
            let rel_hit = tw_mapped.norm[pos..].find(&tw_target)?;
            let hit = pos + rel_hit;
            if is_valid_hit(hit) {
                return Some(hit);
            }
            pos = hit + next_char_step(hit);
        }
        None
    };

    let collect_all =
        ctx.hunk.replace_all || (ctx.hunk.start_line.is_some() && ctx.hunk.end_line.is_none());
    let mut tw_spans: Vec<(usize, usize)> = Vec::new();
    let mut tw_norm_hits: Vec<usize> = Vec::new();
    if !collect_all {
        let hit = find_next_valid(0)?;
        if find_next_valid(hit + next_char_step(hit)).is_some() {
            return None;
        }
        let (s, e) = map_hit(hit);
        tw_spans.push((ctx.window_start + s, ctx.window_start + e));
        tw_norm_hits.push(hit);
    } else {
        let mut tw_pos = 0usize;
        while let Some(hit) = find_next_valid(tw_pos) {
            let (s, e) = map_hit(hit);
            tw_spans.push((ctx.window_start + s, ctx.window_start + e));
            tw_norm_hits.push(hit);
            tw_pos = hit + tw_target.len().max(1);
        }
    }

    if !ctx.hunk.replace_all && tw_spans.len() == 1 && collect_all {
        let first_hit = tw_norm_hits[0];
        if find_next_valid(first_hit + next_char_step(first_hit)).is_some() {
            return None;
        }
    }

    if tw_spans.len() == 1 || (tw_spans.len() > 1 && ctx.hunk.replace_all) {
        return Some((
            tw_spans
                .into_iter()
                .map(|(start, end)| MatchSpan {
                    start,
                    end,
                    replacement: ctx.norm_replacement.to_string(),
                    hunk_index: ctx.idx,
                })
                .collect(),
            None,
        ));
    }

    if tw_spans.len() > 1 {
        let match_lines: Vec<usize> = tw_spans
            .iter()
            .map(|&(start, _)| offset_to_line(ctx.line_starts, start))
            .collect();
        if let Some((chosen_idx, note)) = disambiguate_by_start_line_only(ctx.hunk, &match_lines) {
            let chosen_hit = tw_norm_hits[chosen_idx];
            let chosen_line = match_lines[chosen_idx];
            let overlap_start = chosen_hit + next_char_step(chosen_hit);
            let has_same_line_overlap = find_next_valid(overlap_start).is_some_and(|next_hit| {
                let (orig_s, _) = map_hit(next_hit);
                offset_to_line(ctx.line_starts, ctx.window_start + orig_s) == chosen_line
            });
            if has_same_line_overlap {
                return None;
            }
            let (start, end) = tw_spans[chosen_idx];
            return Some((
                vec![MatchSpan {
                    start,
                    end,
                    replacement: ctx.norm_replacement.to_string(),
                    hunk_index: ctx.idx,
                }],
                Some(note),
            ));
        }
    }
    None
}

struct IndentationMatch<'a> {
    start: usize,
    end: usize,
    line_num: usize,
    file_base_indent: &'a str,
    target_base_indent: &'a str,
    indent_diff: bool,
}

pub(crate) enum IgnoreIndentOutcome {
    Matched {
        spans: Vec<MatchSpan>,
        adjusted: bool,
        extra_note: Option<String>,
    },
    Error(String),
    None,
}

pub(crate) fn match_ignore_indent_fallback(ctx: &HunkMatchContext<'_>) -> IgnoreIndentOutcome {
    let (target_body, had_trailing_nl) = match ctx.norm_target.strip_suffix('\n') {
        Some(b) => (b, true),
        None => (ctx.norm_target, false),
    };
    let target_lines: Vec<&str> = target_body.split('\n').collect();
    if target_lines.is_empty() {
        return IgnoreIndentOutcome::None;
    }
    let target_trimmed: Vec<&str> = target_lines.iter().map(|l| l.trim()).collect();
    let Some(base_line_idx) = target_lines
        .iter()
        .copied()
        .enumerate()
        .filter(|(idx, _)| !target_trimmed[*idx].is_empty())
        .min_by_key(|(idx, line)| (measure_indent_cols(get_leading_whitespace(line), 4), *idx))
        .map(|(idx, _)| idx)
    else {
        return IgnoreIndentOutcome::None;
    };
    let target_base_indent = get_leading_whitespace(target_lines[base_line_idx]);

    let total_lines = ctx.line_starts.len();
    if total_lines == 0 {
        return IgnoreIndentOutcome::None;
    }
    let start_line_idx = offset_to_line(ctx.line_starts, ctx.window_start).saturating_sub(1);
    let end_offset = ctx.window_end.saturating_sub(1).max(ctx.window_start);
    let end_line_idx = offset_to_line(ctx.line_starts, end_offset)
        .saturating_sub(1)
        .min(total_lines - 1);

    let mut matches: Vec<IndentationMatch<'_>> = Vec::new();
    let mut i = start_line_idx;
    while i + target_lines.len() <= end_line_idx + 1 {
        let mut ok = true;
        let mut indent_diff = false;
        for (k, &expected_trim) in target_trimmed.iter().enumerate() {
            let file_text = get_line_info(ctx.normalized_content, ctx.line_starts, i + k + 1).text;
            if file_text.trim() != expected_trim {
                ok = false;
                break;
            }
            if !expected_trim.is_empty()
                && get_leading_whitespace(file_text) != get_leading_whitespace(target_lines[k])
            {
                indent_diff = true;
            }
        }
        if !ok {
            i += 1;
            continue;
        }
        let first_info = get_line_info(ctx.normalized_content, ctx.line_starts, i + 1);
        let last_info = get_line_info(
            ctx.normalized_content,
            ctx.line_starts,
            i + target_lines.len(),
        );
        let span_start = first_info.start;
        let span_end = if had_trailing_nl {
            last_info.full_end
        } else {
            last_info.text_end
        };
        if span_start < ctx.window_start || span_end > ctx.window_end {
            i += 1;
            continue;
        }
        let base_line = get_line_info(
            ctx.normalized_content,
            ctx.line_starts,
            i + base_line_idx + 1,
        );
        matches.push(IndentationMatch {
            start: span_start,
            end: span_end,
            line_num: i + 1,
            file_base_indent: get_leading_whitespace(base_line.text),
            target_base_indent,
            indent_diff,
        });
        i += if ctx.hunk.replace_all {
            target_lines.len()
        } else {
            1
        };
    }

    let mut extra_note = None;
    if matches.len() > 1 && !ctx.hunk.replace_all {
        let match_lines: Vec<usize> = matches.iter().map(|im| im.line_num).collect();
        if let Some((chosen_idx, note)) = disambiguate_by_start_line_only(ctx.hunk, &match_lines) {
            let chosen = matches.swap_remove(chosen_idx);
            matches.clear();
            matches.push(chosen);
            extra_note = Some(note);
        }
    }

    if matches.len() == 1 || (matches.len() > 1 && ctx.hunk.replace_all) {
        let mut adjusted = false;
        let spans = matches
            .into_iter()
            .map(|m| {
                let file_style =
                    detect_file_indent_step(ctx.normalized_content, m.file_base_indent);
                let replacement = reindent_replacement(
                    ctx.norm_replacement,
                    m.target_base_indent,
                    m.file_base_indent,
                    file_style,
                );
                adjusted |= m.indent_diff || replacement != ctx.norm_replacement;
                MatchSpan {
                    start: m.start,
                    end: m.end,
                    replacement,
                    hunk_index: ctx.idx,
                }
            })
            .collect();
        return IgnoreIndentOutcome::Matched {
            spans,
            adjusted,
            extra_note,
        };
    }

    if matches.len() > 1 {
        let match_lines: Vec<usize> = matches.iter().map(|im| im.line_num).collect();
        let lines = match_lines
            .iter()
            .take(10)
            .map(ToString::to_string)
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
        return IgnoreIndentOutcome::Error(format!(
            "{} hunk #{}: ignore_indentation matched {} locations (lines: {lines}). {disambig_advice}{snippets}",
            ctx.display_path,
            ctx.idx + 1,
            matches.len()
        ));
    }

    IgnoreIndentOutcome::None
}
