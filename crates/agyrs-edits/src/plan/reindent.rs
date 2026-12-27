//! Indentation detection and replacement re-indentation for `ignore_indentation: true`.

use super::matcher::{HunkMatchContext, get_line_info};
use super::planner::HunkSource;
use crate::types::{EditHunk, InsertMode, MatchSpan};
use agyrs_core::encoding::normalize_crlf_cow;
use agyrs_core::lang::{FileLang, detect_file_lang};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileIndentStyle {
    pub(crate) uses_tabs: bool,
    pub(crate) step: usize,
}

pub(crate) fn get_leading_whitespace(line: &str) -> &str {
    let end = line
        .bytes()
        .take_while(|&b| b == b' ' || b == b'\t')
        .count();
    &line[..end]
}

pub(crate) fn measure_indent_cols(ws: &str, tab_width: usize) -> usize {
    let mut cols = 0usize;
    for b in ws.bytes() {
        if b == b'\t' {
            cols += tab_width - (cols % tab_width);
        } else {
            cols += 1;
        }
    }
    cols
}

fn detect_space_indent_step(lines: &[&str], base_cols: usize, fallback_step: usize) -> usize {
    let mut votes = [0usize; 9];
    let mut prev_cols = base_cols;
    let mut sampled = 0usize;
    for &line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('*') {
            continue;
        }
        let ws = get_leading_whitespace(line);
        if ws.contains('\t') {
            continue;
        }
        let cols = ws.len();
        if cols != base_cols {
            sampled += 1;
            if sampled > 120 {
                break;
            }
        }
        if cols == prev_cols {
            continue;
        }
        if let Some(d_base) = cols.checked_sub(base_cols)
            && (2..=8).contains(&d_base)
        {
            votes[d_base] += 1;
        }
        let d_prev = cols.abs_diff(prev_cols);
        if (2..=8).contains(&d_prev) {
            votes[d_prev] += 1;
        }
        prev_cols = cols;
    }
    (2..=8)
        .filter(|&step| votes[step] > 0)
        .max_by_key(|&step| {
            (
                votes[step],
                matches!(step, 2 | 4 | 8),
                step == fallback_step,
                std::cmp::Reverse(step),
            )
        })
        .unwrap_or_else(|| fallback_step.max(1))
}

pub(crate) fn detect_file_indent_step(
    normalized_content: &str,
    file_base_indent: &str,
) -> FileIndentStyle {
    if file_base_indent.contains('\t') {
        return FileIndentStyle {
            uses_tabs: true,
            step: 4,
        };
    }
    let mut tab_lines = 0usize;
    let mut space_lines = 0usize;
    let mut sample_lines: Vec<&str> = Vec::new();
    for line in normalized_content.split('\n') {
        if tab_lines + space_lines >= 120 {
            break;
        }
        if line.trim().is_empty() {
            continue;
        }
        let ws = get_leading_whitespace(line);
        if ws.is_empty() {
            // Preserve zero-indent boundaries once indented lines start so separate top-level
            // blocks reset `prev_cols` instead of collapsing `0 -> step` transitions.
            if sample_lines
                .last()
                .is_some_and(|prev| !get_leading_whitespace(prev).is_empty())
            {
                sample_lines.push(line);
            }
            continue;
        }
        if ws.contains('\t') {
            tab_lines += 1;
        } else {
            space_lines += 1;
        }
        sample_lines.push(line);
    }
    if file_base_indent.is_empty() && tab_lines > space_lines && tab_lines >= 2 {
        return FileIndentStyle {
            uses_tabs: true,
            step: 4,
        };
    }
    let base_step = if (2..=8).contains(&file_base_indent.len()) {
        file_base_indent.len()
    } else {
        2
    };
    let detected = detect_space_indent_step(&sample_lines, 0, base_step);
    FileIndentStyle {
        uses_tabs: false,
        step: detected,
    }
}

fn unsafe_indent(path: &str, idx: usize, reason: &str) -> String {
    format!(
        "{path} hunk #{}: cannot safely reindent ({reason}). Read the current lines and retry with exact indentation and ignore_indentation: false.",
        idx + 1
    )
}

/// Shifting a block may change its base and step, but must not merge or reverse
/// nesting levels. A flattened Python block can still parse after changing scope.
pub(super) fn matched_indent_levels<'a>(
    ctx: &HunkMatchContext<'a>,
    first_row: usize,
    target: &[&str],
) -> Result<BTreeMap<usize, &'a str>, String> {
    let mut levels = BTreeMap::new();
    if target.len() < 2
        || ctx.norm_replacement.is_empty()
        || !matches!(
            detect_file_lang(Path::new(ctx.display_path)),
            Some(FileLang::Python | FileLang::Yaml | FileLang::GdScript)
        )
    {
        return Ok(levels);
    }
    let mismatch = || {
        unsafe_indent(
            ctx.display_path,
            ctx.idx,
            "target nesting differs from file",
        )
    };
    for (offset, line) in target.iter().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let file = get_line_info(ctx.normalized_content, ctx.line_starts, first_row + offset);
        let depth = measure_indent_cols(get_leading_whitespace(line), 4);
        let actual = get_leading_whitespace(file.text);
        if levels
            .insert(depth, actual)
            .is_some_and(|prev| prev != actual)
        {
            return Err(mismatch());
        }
    }
    if !levels
        .values()
        .map(|ws| measure_indent_cols(ws, 4))
        .is_sorted_by(|left, right| left < right)
    {
        return Err(mismatch());
    }
    Ok(levels)
}

fn indent_runs<'a>(lines: impl Iterator<Item = &'a str>) -> impl Iterator<Item = &'a str> {
    let mut last = None;
    lines
        .filter(|line| !line.trim().is_empty())
        .map(get_leading_whitespace)
        .filter(move |&prefix| last.replace(prefix) != Some(prefix))
}

// A dedent can cross several scopes at once. Reuse each matched prefix when
// the replacement keeps the same nesting, including repeated sibling lines.
fn map_existing_indents(
    raw: &str,
    target: &[&str],
    levels: &BTreeMap<usize, &str>,
) -> Option<String> {
    if levels.len() < 2 || !indent_runs(raw.lines()).eq(indent_runs(target.iter().copied())) {
        return None;
    }
    // A closing delimiter can anchor a hanging continuation rather than
    // an outer scope. Keep the file's existing continuation formatting rule.
    if levels.len() == 2
        && target.last()?.trim_start().starts_with([')', ']', '}'])
        && !raw.split_terminator('\n').eq(target.iter().copied())
    {
        return None;
    }
    let mut out = String::with_capacity(raw.len());
    for line in raw.split_inclusive('\n') {
        if line.trim().is_empty() {
            out.push_str(line);
            continue;
        }
        let prefix = get_leading_whitespace(line);
        out.push_str(levels.get(&measure_indent_cols(prefix, 4))?);
        out.push_str(&line[prefix.len()..]);
    }
    Some(out)
}

/// Match the base against the entire block. An already aligned block can include
/// deeper lines, and a relative block can begin with a continuation or a closer.
pub(super) fn reindent_replacement<'a>(
    ctx: &HunkMatchContext<'_>,
    raw: &'a str,
    target_base: &str,
    file_base: &str,
    insertion: bool,
    first_row: usize,
    target: &[&str],
) -> Result<Cow<'a, str>, String> {
    let levels = matched_indent_levels(ctx, first_row, target)?;
    if !insertion && let Some(mapped) = map_existing_indents(raw, target, &levels) {
        return Ok(Cow::Owned(mapped));
    }
    let file_cols = measure_indent_cols(file_base, 4);
    let mut at_file_base = false;
    let mut under_file_base = true;
    let mut at_target_base = false;
    let mut flush_left = true;
    for line in raw.split('\n').filter(|l| !l.trim().is_empty()) {
        let lead = get_leading_whitespace(line);
        at_file_base |= lead == file_base;
        under_file_base &= lead == file_base || measure_indent_cols(lead, 4) > file_cols;
        at_target_base |= lead == target_base;
        flush_left &= lead.is_empty();
    }
    let aligned = at_file_base && under_file_base;
    if raw.trim().is_empty() || (aligned && file_base == target_base) {
        return Ok(Cow::Borrowed(raw));
    }
    // An insertion has no replaced line that proves the intended depth.
    // A block containing both bases could instead be a relative dedent.
    if aligned && !at_target_base && !insertion {
        return Ok(Cow::Borrowed(raw));
    }
    // A completely flush-left block has no supplied nesting to disambiguate.
    // Keep the existing signed-offset behaviour for shallower replacements.
    if file_base != target_base && (aligned || (!at_target_base && !flush_left)) {
        return Err(unsafe_indent(
            ctx.display_path,
            ctx.idx,
            "ambiguous replacement indentation",
        ));
    }
    let style = detect_file_indent_step(ctx.normalized_content, file_base);
    let shifted = apply_indent_shift(raw, target_base, file_base, style);
    Ok(if shifted == raw {
        Cow::Borrowed(raw)
    } else {
        // Literal boundaries are checked once on the assembled file. Another
        // hunk can supply either delimiter, including across patch change runs.
        Cow::Owned(shifted)
    })
}

/// Only parse if there is a possible multiline delimiter. The parser, not
/// the delimiter test, distinguishes comments, single-line strings and bodies.
fn may_contain_literal(lang: FileLang, text: &str) -> bool {
    match lang {
        FileLang::Rust | FileLang::CSharp => text.contains('"'),
        FileLang::Python => {
            text.contains("\"\"\"") || text.contains("'''") || text.contains("\\\n")
        }
        FileLang::JavaScript | FileLang::TypeScript | FileLang::Tsx => {
            text.contains('\x60') || text.contains("\\\n")
        }
        FileLang::Go => text.contains('\x60'),
        FileLang::Toml => text.contains("\"\"\"") || text.contains("'''"),
        FileLang::Java => text.contains("\"\"\""),
        FileLang::Cpp => text.contains("R\"") || text.contains("\\\n"),
        FileLang::C => text.contains("\\\n"),
        FileLang::Bash | FileLang::Ruby => {
            text.contains("<<") || text.contains('\'') || text.contains('"')
        }
        FileLang::PowerShell => text.contains('"') || text.contains('\''),
        FileLang::Php => text.contains("<<<") || text.contains('\'') || text.contains('"'),
        FileLang::Yaml => text.contains(['|', '>', '\'', '"']),
        _ => false,
    }
}

fn unshifted_replacement<'a>(
    hunk: &'a EditHunk,
    run: usize,
    span: &MatchSpan,
    text: &str,
) -> Cow<'a, str> {
    if let Some(anchor) = &hunk.patch_anchor {
        return Cow::Borrowed(&hunk.replacement[anchor.changes[run].new_bytes.clone()]);
    }
    let raw = normalize_crlf_cow(&hunk.replacement);
    if hunk.insert.is_some() && !raw.is_empty() {
        let eof = hunk.insert == Some(InsertMode::After)
            && span.start == text.len()
            && !text.ends_with('\n');
        return Cow::Owned(super::anchored::frame_insertion(raw.into_owned(), eof));
    }
    raw
}

/// Match spans are in source order, with one contiguous group per patch.
/// Reindentation never adds or removes a line. Compare just the changed
/// prefixes against the final parse, excluding insertion framing and context.
pub(super) fn check_literal_indents(
    source: &HunkSource<'_>,
    display_path: &str,
    hunks: &[EditHunk],
    spans: &[MatchSpan],
    out: &str,
) -> Result<(), String> {
    if !hunks.iter().any(|h| h.ignore_indentation) {
        return Ok(());
    }
    let Some(lang) = detect_file_lang(source.path) else {
        return Ok(());
    };
    let check_original = lang == FileLang::Yaml && may_contain_literal(lang, source.text);
    if !check_original && !may_contain_literal(lang, out) {
        return Ok(());
    }
    let mut changed = Vec::new();
    // Dedenting YAML can turn a scalar body into valid sibling keys. Check
    // both interpretations even if the resulting document parses cleanly.
    let mut original = Vec::new();
    let mut original_line = 1;
    let mut line = 1;
    let mut cursor = 0;
    for group in spans.chunk_by(|a, b| a.hunk_index == b.hunk_index) {
        for (run, span) in group.iter().enumerate() {
            let gap = &source.text[cursor..span.start];
            let gap_lines = gap.matches('\n').count();
            line += gap_lines;
            original_line += gap_lines;
            let removed = &source.text[span.start..span.end];
            let removed_breaks = removed.matches('\n').count();
            let raw = match hunks.get(span.hunk_index).filter(|h| h.ignore_indentation) {
                Some(hunk) => unshifted_replacement(hunk, run, span, source.text),
                None => Cow::Borrowed(span.replacement.as_str()),
            };
            if raw != span.replacement {
                if check_original && !removed.is_empty() {
                    let end = original_line + removed_breaks - usize::from(removed.ends_with('\n'));
                    original.push((original_line..=end, span.hunk_index));
                }
                for (i, (before, after)) in raw
                    .split('\n')
                    .zip(span.replacement.split('\n'))
                    .enumerate()
                {
                    if get_leading_whitespace(before) != get_leading_whitespace(after) {
                        changed.push((line + i..=line + i, span.hunk_index));
                    }
                }
            }
            line += span.replacement.matches('\n').count();
            original_line += removed_breaks;
            cursor = span.end;
        }
    }
    if changed.is_empty() {
        return Ok(());
    }
    check_literal_rows(source, display_path, out, &changed)?;
    if !original.is_empty() {
        check_literal_rows(source, display_path, source.text, &original)?;
    }
    Ok(())
}

fn check_literal_rows(
    source: &HunkSource<'_>,
    display_path: &str,
    out: &str,
    changed: &[(std::ops::RangeInclusive<usize>, usize)],
) -> Result<(), String> {
    let ranges = source
        .analyzer
        .and_then(|a| a.literal_indent_ranges(source.path, out))
        .ok_or_else(|| {
            unsafe_indent(
                display_path,
                changed[0].1,
                "cannot verify multiline literal boundaries",
            )
        })?;
    for range in ranges {
        let pos = changed.partition_point(|(lines, _)| lines.end() < range.start());
        if let Some((lines, hunk)) = changed.get(pos)
            && lines.start() <= range.end()
        {
            let row = range.start().max(lines.start());
            return Err(unsafe_indent(
                display_path,
                *hunk,
                &format!("would change multiline literal content at L{row}"),
            ));
        }
    }
    Ok(())
}

pub(crate) fn apply_indent_shift(
    norm_replacement: &str,
    target_base_indent: &str,
    file_base_indent: &str,
    file_style: FileIndentStyle,
) -> String {
    let file_uses_tabs = file_style.uses_tabs;
    let file_step = file_style.step.max(1);
    let (body, had_trailing_nl) = match norm_replacement.strip_suffix('\n') {
        Some(stripped) => (stripped, true),
        None => (norm_replacement, false),
    };
    let raw_lines: Vec<&str> = body.split('\n').collect();

    let has_mixed_tabs_or_style_diff = (file_base_indent.contains('\t')
        && file_base_indent.contains(' '))
        || (target_base_indent.contains('\t') && target_base_indent.contains(' '))
        || (!file_base_indent.is_empty() && file_base_indent.contains('\t') != file_uses_tabs)
        || (!target_base_indent.is_empty() && target_base_indent.contains('\t') != file_uses_tabs)
        || raw_lines.iter().any(|&line| {
            if line.trim().is_empty() {
                return false;
            }
            let ws = get_leading_whitespace(line);
            (ws.contains('\t') && ws.contains(' '))
                || (!ws.is_empty() && ws.contains('\t') != file_uses_tabs)
        });

    let target_base_cols = measure_indent_cols(target_base_indent, 4);
    let file_base_cols = measure_indent_cols(file_base_indent, 4);
    let raw_uses_tabs = raw_lines
        .iter()
        .any(|&line| !line.trim().is_empty() && get_leading_whitespace(line).contains('\t'));
    let raw_uses_space_only = raw_lines.iter().any(|&line| {
        if line.trim().is_empty() {
            return false;
        }
        let ws = get_leading_whitespace(line);
        !ws.is_empty() && !ws.contains('\t')
    });
    let target_step =
        if target_base_indent.contains('\t') || (raw_uses_tabs && !raw_uses_space_only) {
            4
        } else {
            let fallback = if (2..=8).contains(&target_base_cols) {
                target_base_cols
            } else {
                file_step
            };
            detect_space_indent_step(&raw_lines, target_base_cols, fallback)
        };
    let needs_col_scaling =
        has_mixed_tabs_or_style_diff || (!file_uses_tabs && target_step != file_step);

    if target_base_indent == file_base_indent && !needs_col_scaling {
        return norm_replacement.to_string();
    }

    let same_style_unit = if file_uses_tabs { "\t" } else { " " };
    let mut lines: Vec<String> = Vec::with_capacity(raw_lines.len());
    for &line in &raw_lines {
        if line.trim().is_empty() {
            lines.push(line.to_string());
            continue;
        }
        let lead = get_leading_whitespace(line);
        let rest = &line[lead.len()..];

        if !needs_col_scaling {
            let signed_len = file_base_indent.len() as isize
                + (lead.len() as isize - target_base_indent.len() as isize);
            let out_len = signed_len.max(0) as usize;
            lines.push(format!("{}{rest}", same_style_unit.repeat(out_len)));
            continue;
        }

        let line_cols = measure_indent_cols(lead, 4);
        let rel_cols = line_cols as isize - target_base_cols as isize;
        if rel_cols == 0 {
            lines.push(format!("{file_base_indent}{rest}"));
            continue;
        }
        if rel_cols > 0 {
            let pos = rel_cols as usize;
            let levels = pos / target_step;
            let rem = pos % target_step;
            if file_uses_tabs {
                lines.push(format!(
                    "{file_base_indent}{}{}{rest}",
                    "\t".repeat(levels),
                    " ".repeat(rem)
                ));
            } else {
                lines.push(format!(
                    "{file_base_indent}{}{rest}",
                    " ".repeat(levels * file_step + rem)
                ));
            }
            continue;
        }

        let neg = rel_cols.unsigned_abs();
        let neg_levels = neg / target_step;
        let neg_rem = neg % target_step;
        if file_uses_tabs {
            let delta_cols = neg_levels * 4 + neg_rem;
            let target_cols = file_base_cols.saturating_sub(delta_cols);
            lines.push(format!(
                "{}{}{rest}",
                "\t".repeat(target_cols / 4),
                " ".repeat(target_cols % 4)
            ));
        } else {
            let delta_cols = neg_levels * file_step + neg_rem;
            let target_cols = file_base_cols.saturating_sub(delta_cols);
            lines.push(format!("{}{rest}", " ".repeat(target_cols)));
        }
    }

    let mut out = lines.join("\n");
    if had_trailing_nl {
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{detect_file_indent_step, detect_space_indent_step};

    #[test]
    fn space_indent_step_uses_mode_and_tie_breakers() {
        // 4-space file with a single 2-space continuation line (4 -> 6) stays step = 4.
        let rust_src = concat!(
            "fn demo() {\n",
            "    let a = 1;\n",
            "    let b = call(\n",
            "      arg_one,\n",
            "    );\n",
            "    if ok {\n",
            "        work();\n",
            "    }\n",
            "}\n",
        );
        assert_eq!(detect_file_indent_step(rust_src, "    ").step, 4);

        // Multiple top-level 4-space functions with a 2-space continuation still detect step = 4.
        let flat_fns = concat!(
            "fn f1() {\n",
            "    step1();\n",
            "}\n",
            "fn f2() {\n",
            "    step2();\n",
            "}\n",
            "fn f3() {\n",
            "    call(\n",
            "      arg,\n",
            "    );\n",
            "}\n",
        );
        assert_eq!(detect_file_indent_step(flat_fns, "").step, 4);

        // 2-space file with many lines at depth 2 (4 spaces) still detects step = 2.
        let two_space = concat!(
            "export function run(ok: boolean) {\n",
            "  if (ok) {\n",
            "    a1();\n",
            "    a2();\n",
            "    a3();\n",
            "    a4();\n",
            "    a5();\n",
            "    a6();\n",
            "  }\n",
            "}\n",
        );
        assert_eq!(detect_file_indent_step(two_space, "  ").step, 2);

        // Exact 3 vs 3 tie between common steps (2 and 4) prefers fallback_step, else smaller.
        let tie_lines = ["  a", "b", "    c", "d"];
        assert_eq!(detect_space_indent_step(&tie_lines, 0, 4), 4);
        assert_eq!(detect_space_indent_step(&tie_lines, 0, 8), 2);

        // Common step (2/4/8) beats uncommon step (3) on exact tie; dominant 3-space still wins.
        let tie_uncommon = ["   a", "b", "  c", "d"];
        assert_eq!(detect_space_indent_step(&tie_uncommon, 0, 3), 2);
        let three_space = "def f():\n   if ok:\n      work()\n   return 1\n";
        assert_eq!(detect_file_indent_step(three_space, "   ").step, 3);
    }
}
