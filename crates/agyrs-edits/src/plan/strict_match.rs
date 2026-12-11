//! Exact matching for rebasing stale revisions and patch matching (including Codex-style
//! `@@ <anchor>` scopes and opt-in `ignore_indentation: true` whitespace/reindent fallback).

use crate::plan::anchored::is_anchor_prefix_match;
use crate::plan::closest_region::find_closest_region_snippet;
use crate::plan::diagnostics::{
    format_ambiguous_match_snippets, get_content_line_count, offset_to_line,
};
use crate::plan::matcher::{HunkMatchContext, SingleHunkOutcome, get_line_info};
use crate::plan::reindent::{
    detect_file_indent_step, get_leading_whitespace, measure_indent_cols, reindent_replacement,
};
use crate::types::{MatchSpan, PatchAnchor};

const ANCHOR_FLAT_DISAMBIG_RADIUS: usize = 30;

pub(crate) enum PatchMatchOutcome {
    Matched {
        full_span: MatchSpan,
        change_spans: Vec<MatchSpan>,
        notes: Vec<String>,
    },
    Error(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AnchorScope {
    start_row: usize,
    end_row: usize,
    is_bounded: bool,
}

#[derive(Debug, Clone, Copy)]
struct PatchCandidate {
    start: usize,
    end: usize,
    start_row: usize,
    end_row: usize,
}

enum SelectOutcome {
    Unique(PatchCandidate),
    Ambiguous(Vec<PatchCandidate>),
    NotFound,
    NotFoundInAnchor,
}

fn is_ini_section_header(trimmed: &str) -> bool {
    trimmed.len() >= 3 && trimmed.starts_with('[') && trimmed.ends_with(']')
}

fn markdown_heading_level(trimmed: &str) -> Option<usize> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    ((1..=6).contains(&hashes) && trimmed.as_bytes().get(hashes) == Some(&b' ')).then_some(hashes)
}

fn is_continuation_opener(trimmed: &str) -> bool {
    if trimmed == "{" || trimmed == "where" || trimmed.starts_with("where ") {
        return true;
    }
    if trimmed.starts_with(')')
        && (trimmed.ends_with('{')
            || trimmed.ends_with(':')
            || trimmed.ends_with("=>")
            || trimmed.contains("->")
            || trimmed.contains("where"))
    {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("else")
        || lower.starts_with("elif ")
        || lower.starts_with("elif(")
        || lower.starts_with("catch")
        || lower.starts_with("finally")
        || lower.starts_with("except")
        || lower.starts_with("} else")
        || lower.starts_with("} catch")
        || lower.starts_with("} finally")
        || lower.starts_with("} while")
}

fn is_block_closer(trimmed: &str) -> bool {
    if is_continuation_opener(trimmed) {
        return false;
    }
    trimmed.starts_with('}')
        || trimmed.starts_with(')')
        || trimmed.starts_with(']')
        || matches!(trimmed, "end" | "end;" | "fi" | "done" | "esac")
}

fn next_non_empty_row<'a>(
    content: &'a str,
    line_starts: &[usize],
    from_row: usize,
    to_row: usize,
) -> Option<(usize, usize, &'a str)> {
    for row in from_row..=to_row {
        let text = get_line_info(content, line_starts, row).text;
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            let cols = measure_indent_cols(get_leading_whitespace(text), 4);
            return Some((row, cols, trimmed));
        }
    }
    None
}

fn compute_anchor_scope(
    content: &str,
    line_starts: &[usize],
    anchor_row: usize,
    outer_end_row: usize,
) -> AnchorScope {
    let anchor_text = get_line_info(content, line_starts, anchor_row).text;
    let anchor_trimmed = anchor_text.trim();
    let anchor_cols = measure_indent_cols(get_leading_whitespace(anchor_text), 4);

    if is_ini_section_header(anchor_trimmed) {
        let mut end_row = outer_end_row;
        for row in (anchor_row + 1)..=outer_end_row {
            let text = get_line_info(content, line_starts, row).text;
            let trimmed = text.trim();
            if !trimmed.is_empty()
                && measure_indent_cols(get_leading_whitespace(text), 4) <= anchor_cols
                && is_ini_section_header(trimmed)
            {
                end_row = row - 1;
                break;
            }
        }
        return AnchorScope {
            start_row: anchor_row,
            end_row,
            is_bounded: true,
        };
    }

    if let Some(level) = markdown_heading_level(anchor_trimmed) {
        let mut end_row = outer_end_row;
        for row in (anchor_row + 1)..=outer_end_row {
            let trimmed = get_line_info(content, line_starts, row).text.trim();
            if let Some(next_level) = markdown_heading_level(trimmed)
                && next_level <= level
            {
                end_row = row - 1;
                break;
            }
        }
        return AnchorScope {
            start_row: anchor_row,
            end_row,
            is_bounded: true,
        };
    }

    let first_body = next_non_empty_row(content, line_starts, anchor_row + 1, outer_end_row);
    let scan_from = match first_body {
        Some((row, cols, _)) if cols > anchor_cols => Some(row + 1),
        // Support Allman-style opening brace on the line directly below the header.
        Some((row, cols, "{")) if cols == anchor_cols => {
            next_non_empty_row(content, line_starts, row + 1, outer_end_row)
                .filter(|&(_, inner_cols, _)| inner_cols > anchor_cols)
                .map(|(inner_row, _, _)| inner_row + 1)
        }
        _ => None,
    };

    if let Some(start_scan) = scan_from {
        let mut end_row = outer_end_row;
        for row in start_scan..=outer_end_row {
            let text = get_line_info(content, line_starts, row).text;
            let trimmed = text.trim();
            if trimmed.is_empty() {
                continue;
            }
            let cols = measure_indent_cols(get_leading_whitespace(text), 4);
            if cols < anchor_cols {
                end_row = row - 1;
                break;
            }
            if cols == anchor_cols {
                if is_continuation_opener(trimmed) {
                    continue;
                }
                if is_block_closer(trimmed) {
                    if let Some((_, next_cols, next_trimmed)) =
                        next_non_empty_row(content, line_starts, row + 1, outer_end_row)
                        && next_cols == anchor_cols
                        && is_continuation_opener(next_trimmed)
                    {
                        continue;
                    }
                    end_row = row;
                } else {
                    end_row = row - 1;
                }
                break;
            }
        }
        return AnchorScope {
            start_row: anchor_row,
            end_row,
            is_bounded: true,
        };
    }

    AnchorScope {
        start_row: anchor_row,
        end_row: outer_end_row,
        is_bounded: false,
    }
}

fn find_anchor_rows_in_range(
    content: &str,
    line_starts: &[usize],
    from_row: usize,
    to_row: usize,
    anchor: &str,
) -> Vec<usize> {
    if from_row > to_row {
        return Vec::new();
    }
    let mut exact = Vec::new();
    let mut prefix = Vec::new();
    for row in from_row..=to_row {
        let trimmed = get_line_info(content, line_starts, row).text.trim();
        if trimmed == anchor {
            exact.push(row);
        } else if exact.is_empty() && is_anchor_prefix_match(trimmed, anchor) {
            prefix.push(row);
        }
    }
    if exact.is_empty() { prefix } else { exact }
}

fn resolve_anchor_scopes<'a>(
    content: &str,
    line_starts: &[usize],
    line_count: usize,
    anchors: &'a [String],
) -> Result<Vec<AnchorScope>, &'a str> {
    if line_count == 0 {
        return Err(anchors.first().map_or("", String::as_str));
    }
    let mut scopes = vec![AnchorScope {
        start_row: 1,
        end_row: line_count,
        is_bounded: false,
    }];
    for (depth, anchor) in anchors.iter().enumerate() {
        let mut next_scopes = Vec::new();
        for scope in &scopes {
            let search_from = if depth == 0 {
                scope.start_row
            } else {
                scope.start_row.saturating_add(1)
            };
            for row in
                find_anchor_rows_in_range(content, line_starts, search_from, scope.end_row, anchor)
            {
                let child = compute_anchor_scope(content, line_starts, row, scope.end_row);
                if !next_scopes.contains(&child) {
                    next_scopes.push(child);
                }
            }
        }
        if next_scopes.is_empty() {
            return Err(anchor.as_str());
        }
        scopes = next_scopes;
    }
    Ok(scopes)
}

fn select_patch_candidate(
    candidates: Vec<PatchCandidate>,
    scopes: Option<&[AnchorScope]>,
    anchor: &PatchAnchor,
    stale: bool,
) -> SelectOutcome {
    if candidates.is_empty() {
        return SelectOutcome::NotFound;
    }
    if let Some(scopes) = scopes {
        let in_scope: Vec<PatchCandidate> = candidates
            .iter()
            .copied()
            .filter(|c| {
                scopes
                    .iter()
                    .any(|sc| c.start_row >= sc.start_row && c.end_row <= sc.end_row)
            })
            .collect();
        if in_scope.len() == 1 {
            return SelectOutcome::Unique(in_scope[0]);
        }
        if in_scope.len() > 1 {
            if scopes.iter().all(|sc| !sc.is_bounded) {
                let nearby: Vec<PatchCandidate> = in_scope
                    .iter()
                    .copied()
                    .filter(|c| {
                        scopes.iter().any(|sc| {
                            c.start_row >= sc.start_row
                                && c.start_row
                                    <= sc.start_row.saturating_add(ANCHOR_FLAT_DISAMBIG_RADIUS)
                        })
                    })
                    .collect();
                if nearby.len() == 1 {
                    return SelectOutcome::Unique(nearby[0]);
                }
            }
            return SelectOutcome::Ambiguous(in_scope);
        }
        if anchor.anchors_required {
            return SelectOutcome::NotFoundInAnchor;
        }
        // Soft `@@ @@ <note>` header falls back when the hunk body itself is globally unique.
    }

    if candidates.len() == 1 {
        return SelectOutcome::Unique(candidates[0]);
    }
    if !stale && let Some(hint) = anchor.old_start {
        let nearby: Vec<PatchCandidate> = candidates
            .iter()
            .copied()
            .filter(|c| c.start_row.abs_diff(hint) <= ANCHOR_FLAT_DISAMBIG_RADIUS)
            .collect();
        if nearby.len() == 1 {
            return SelectOutcome::Unique(nearby[0]);
        }
    }
    SelectOutcome::Ambiguous(candidates)
}

fn collect_exact_patch_candidates(ctx: &HunkMatchContext<'_>) -> Vec<PatchCandidate> {
    let content = ctx.normalized_content;
    let target = ctx.norm_target;
    let mut out = Vec::new();
    let mut pos = ctx.window_start;
    while let Some(rel) = content[pos..ctx.window_end].find(target) {
        let start = pos + rel;
        let end = start + target.len();
        if (start == 0 || content.as_bytes()[start - 1] == b'\n')
            && (target.ends_with('\n') || end == content.len())
        {
            let start_row = offset_to_line(ctx.line_starts, start);
            let end_row = offset_to_line(ctx.line_starts, end.saturating_sub(1).max(start));
            out.push(PatchCandidate {
                start,
                end,
                start_row,
                end_row,
            });
        }
        let step = content[start..ctx.window_end]
            .find('\n')
            .map_or(ctx.window_end - start, |i| i + 1);
        pos = start + step;
    }
    out
}

fn collect_line_normalized_patch_candidates(
    ctx: &HunkMatchContext<'_>,
    target_lines: &[&str],
    target_has_trailing_nl: bool,
    line_count: usize,
    ignore_leading: bool,
) -> Vec<PatchCandidate> {
    if target_lines.is_empty() || line_count < target_lines.len() {
        return Vec::new();
    }
    let norm_line: fn(&str) -> &str = if ignore_leading {
        str::trim
    } else {
        |line| line.trim_end_matches([' ', '\t'])
    };
    let expected: Vec<&str> = target_lines.iter().map(|l| norm_line(l)).collect();
    let mut out = Vec::new();
    for start_row in 1..=(line_count - target_lines.len() + 1) {
        let mut ok = true;
        for (k, &exp) in expected.iter().enumerate() {
            let file_line =
                get_line_info(ctx.normalized_content, ctx.line_starts, start_row + k).text;
            if norm_line(file_line) != exp {
                ok = false;
                break;
            }
        }
        if !ok {
            continue;
        }
        let end_row = start_row + target_lines.len() - 1;
        let first_info = get_line_info(ctx.normalized_content, ctx.line_starts, start_row);
        let last_info = get_line_info(ctx.normalized_content, ctx.line_starts, end_row);
        let last_has_nl = last_info.full_end > last_info.text_end;
        if target_has_trailing_nl != last_has_nl {
            continue;
        }
        if !target_has_trailing_nl && last_info.full_end != ctx.normalized_content.len() {
            continue;
        }
        if first_info.start < ctx.window_start || last_info.full_end > ctx.window_end {
            continue;
        }
        out.push(PatchCandidate {
            start: first_info.start,
            end: last_info.full_end,
            start_row,
            end_row,
        });
    }
    out
}

fn pick_change_base_line_idx(
    target_lines: &[&str],
    old_lines: &std::ops::Range<usize>,
    new_chunk: &str,
) -> usize {
    if let Some(rel) = old_lines
        .clone()
        .find(|&i| target_lines.get(i).is_some_and(|l| !l.trim().is_empty()))
    {
        return rel;
    }
    let new_first_cols = new_chunk
        .split('\n')
        .find(|l| !l.trim().is_empty())
        .map(|l| measure_indent_cols(get_leading_whitespace(l), 4));
    let prev_ctx = (0..old_lines.start)
        .rev()
        .find(|&i| !target_lines[i].trim().is_empty());
    let next_ctx =
        (old_lines.end..target_lines.len()).find(|&i| !target_lines[i].trim().is_empty());
    match (prev_ctx, next_ctx, new_first_cols) {
        (Some(p), Some(n), Some(target_cols)) => {
            let p_cols = measure_indent_cols(get_leading_whitespace(target_lines[p]), 4);
            let n_cols = measure_indent_cols(get_leading_whitespace(target_lines[n]), 4);
            if n_cols.abs_diff(target_cols) < p_cols.abs_diff(target_cols) {
                n
            } else {
                p
            }
        }
        (Some(p), _, _) => p,
        (None, Some(n), _) => n,
        (None, None, _) => target_lines
            .iter()
            .position(|l| !l.trim().is_empty())
            .unwrap_or(0),
    }
}

fn build_exact_patch_changes(
    anchor: &PatchAnchor,
    hit: PatchCandidate,
    replacement: &str,
    hunk_index: usize,
) -> Vec<MatchSpan> {
    anchor
        .changes
        .iter()
        .map(|change| MatchSpan {
            start: hit.start + change.old_bytes.start,
            end: hit.start + change.old_bytes.end,
            replacement: replacement[change.new_bytes.clone()].to_string(),
            hunk_index,
        })
        .collect()
}

fn build_line_mapped_patch_changes(
    ctx: &HunkMatchContext<'_>,
    anchor: &PatchAnchor,
    hit: PatchCandidate,
    target_lines: &[&str],
    reindent: bool,
) -> (Vec<MatchSpan>, bool) {
    let mut out = Vec::with_capacity(anchor.changes.len());
    let mut adjusted = false;
    for change in &anchor.changes {
        let start = if change.old_lines.start < target_lines.len() {
            get_line_info(
                ctx.normalized_content,
                ctx.line_starts,
                hit.start_row + change.old_lines.start,
            )
            .start
        } else {
            hit.end
        };
        let end = if change.old_lines.is_empty() {
            start
        } else {
            get_line_info(
                ctx.normalized_content,
                ctx.line_starts,
                hit.start_row + change.old_lines.end - 1,
            )
            .full_end
        };
        let raw_new = &ctx.norm_replacement[change.new_bytes.clone()];
        let replacement = if !reindent || raw_new.is_empty() {
            raw_new.to_string()
        } else {
            let base_idx = pick_change_base_line_idx(target_lines, &change.old_lines, raw_new);
            let target_base_indent = get_leading_whitespace(target_lines[base_idx]);
            let file_base_line = get_line_info(
                ctx.normalized_content,
                ctx.line_starts,
                hit.start_row + base_idx,
            )
            .text;
            let file_base_indent = get_leading_whitespace(file_base_line);
            let file_style = detect_file_indent_step(ctx.normalized_content, file_base_indent);
            let reindented =
                reindent_replacement(raw_new, target_base_indent, file_base_indent, file_style);
            adjusted |= reindented != raw_new || file_base_indent != target_base_indent;
            reindented
        };
        out.push(MatchSpan {
            start,
            end,
            replacement,
            hunk_index: ctx.idx,
        });
    }
    (out, adjusted)
}

fn format_patch_ambiguous_error(
    ctx: &HunkMatchContext<'_>,
    prefix: &str,
    hits: &[PatchCandidate],
) -> String {
    let match_lines: Vec<usize> = hits.iter().map(|c| c.start_row).collect();
    let snippets = format_ambiguous_match_snippets(
        ctx.display_path,
        ctx.normalized_content,
        ctx.line_starts,
        &match_lines,
    );
    format!(
        "{prefix}: exact target is ambiguous; add surrounding context or @@ <anchor> header.{snippets}"
    )
}

fn validate_patch_eof_marker(
    ctx: &HunkMatchContext<'_>,
    prefix: &str,
    hit: PatchCandidate,
) -> Result<(), String> {
    if !ctx.norm_replacement.is_empty()
        && !ctx.norm_replacement.ends_with('\n')
        && hit.end != ctx.normalized_content.len()
    {
        return Err(format!(
            "{prefix}: patch new-side EOF marker does not match file end"
        ));
    }
    Ok(())
}

pub(crate) fn match_patch(ctx: &HunkMatchContext<'_>, stale: bool) -> PatchMatchOutcome {
    let prefix = format!("{} hunk #{}", ctx.display_path, ctx.idx + 1);
    if stale && ctx.hunk.ignore_indentation {
        return PatchMatchOutcome::Error(format!(
            "{prefix}: ignore_indentation cannot automatically rebase a stale expected_rev; read the current file before retrying"
        ));
    }
    let anchor = ctx
        .hunk
        .patch_anchor
        .as_ref()
        .expect("match_patch called without patch_anchor");
    let line_count = get_content_line_count(ctx.normalized_content, ctx.line_starts);

    let scopes = if !stale && !anchor.context_anchors.is_empty() {
        match resolve_anchor_scopes(
            ctx.normalized_content,
            ctx.line_starts,
            line_count,
            &anchor.context_anchors,
        ) {
            Ok(resolved) => Some(resolved),
            Err(missing) if anchor.anchors_required => {
                let snippet =
                    find_closest_region_snippet(ctx.normalized_content, missing, None, None);
                return PatchMatchOutcome::Error(format!(
                    "{prefix}: patch anchor '{missing}' not found.{snippet}"
                ));
            }
            Err(_) => None,
        }
    } else {
        None
    };

    let exact_candidates = collect_exact_patch_candidates(ctx);
    let exact_outcome = select_patch_candidate(exact_candidates, scopes.as_deref(), anchor, stale);
    match exact_outcome {
        SelectOutcome::Unique(hit) => {
            if let Err(err) = validate_patch_eof_marker(ctx, &prefix, hit) {
                return PatchMatchOutcome::Error(err);
            }
            let change_spans =
                build_exact_patch_changes(anchor, hit, ctx.norm_replacement, ctx.idx);
            return PatchMatchOutcome::Matched {
                full_span: MatchSpan {
                    start: hit.start,
                    end: hit.end,
                    replacement: ctx.norm_replacement.to_string(),
                    hunk_index: ctx.idx,
                },
                change_spans,
                notes: Vec::new(),
            };
        }
        SelectOutcome::Ambiguous(hits) => {
            return PatchMatchOutcome::Error(format_patch_ambiguous_error(ctx, &prefix, &hits));
        }
        SelectOutcome::NotFound | SelectOutcome::NotFoundInAnchor => {}
    }

    if !stale && ctx.hunk.ignore_indentation {
        let target_has_trailing_nl = ctx.norm_target.ends_with('\n');
        let body = ctx
            .norm_target
            .strip_suffix('\n')
            .unwrap_or(ctx.norm_target);
        let target_lines: Vec<&str> = body.split('\n').collect();

        let tw_candidates = collect_line_normalized_patch_candidates(
            ctx,
            &target_lines,
            target_has_trailing_nl,
            line_count,
            false,
        );
        match select_patch_candidate(tw_candidates, scopes.as_deref(), anchor, false) {
            SelectOutcome::Unique(hit) => {
                if let Err(err) = validate_patch_eof_marker(ctx, &prefix, hit) {
                    return PatchMatchOutcome::Error(err);
                }
                let (change_spans, _) =
                    build_line_mapped_patch_changes(ctx, anchor, hit, &target_lines, false);
                return PatchMatchOutcome::Matched {
                    full_span: MatchSpan {
                        start: hit.start,
                        end: hit.end,
                        replacement: ctx.norm_replacement.to_string(),
                        hunk_index: ctx.idx,
                    },
                    change_spans,
                    notes: vec!["trailing-ws normalized".to_string()],
                };
            }
            SelectOutcome::Ambiguous(hits) => {
                return PatchMatchOutcome::Error(format_patch_ambiguous_error(ctx, &prefix, &hits));
            }
            SelectOutcome::NotFound | SelectOutcome::NotFoundInAnchor => {}
        }

        let indent_candidates = collect_line_normalized_patch_candidates(
            ctx,
            &target_lines,
            target_has_trailing_nl,
            line_count,
            true,
        );
        match select_patch_candidate(indent_candidates, scopes.as_deref(), anchor, false) {
            SelectOutcome::Unique(hit) => {
                if let Err(err) = validate_patch_eof_marker(ctx, &prefix, hit) {
                    return PatchMatchOutcome::Error(err);
                }
                let (change_spans, adjusted) =
                    build_line_mapped_patch_changes(ctx, anchor, hit, &target_lines, true);
                let note = if adjusted {
                    "indent-adjusted"
                } else {
                    "trailing-ws normalized"
                };
                return PatchMatchOutcome::Matched {
                    full_span: MatchSpan {
                        start: hit.start,
                        end: hit.end,
                        replacement: ctx.norm_replacement.to_string(),
                        hunk_index: ctx.idx,
                    },
                    change_spans,
                    notes: vec![note.to_string()],
                };
            }
            SelectOutcome::Ambiguous(hits) => {
                return PatchMatchOutcome::Error(format_patch_ambiguous_error(ctx, &prefix, &hits));
            }
            SelectOutcome::NotFoundInAnchor => {
                return PatchMatchOutcome::Error(format!(
                    "{prefix}: exact target text not found within patch anchor '{}'",
                    anchor.context_anchors.join(" > ")
                ));
            }
            SelectOutcome::NotFound => {}
        }
    }

    if matches!(exact_outcome, SelectOutcome::NotFoundInAnchor) {
        PatchMatchOutcome::Error(format!(
            "{prefix}: exact target text not found within patch anchor '{}'",
            anchor.context_anchors.join(" > ")
        ))
    } else {
        PatchMatchOutcome::Error(format!("{prefix}: exact target text not found"))
    }
}

pub(crate) fn match_exact(ctx: &HunkMatchContext<'_>, stale: bool) -> SingleHunkOutcome {
    let prefix = format!("{} hunk #{}", ctx.display_path, ctx.idx + 1);
    if ctx.hunk.replace_all {
        return SingleHunkOutcome::Error(format!(
            "{prefix}: replace_all cannot automatically rebase a stale expected_rev; read the current file before retrying"
        ));
    }
    if ctx.hunk.ignore_indentation {
        return SingleHunkOutcome::Error(format!(
            "{prefix}: ignore_indentation cannot automatically rebase a stale expected_rev; read the current file before retrying"
        ));
    }
    if ctx.hunk.regex || ctx.hunk.end_target.is_some() {
        return SingleHunkOutcome::Error(format!(
            "{prefix}: changed revision requires a unique literal target covering the edited text"
        ));
    }
    let content = ctx.normalized_content;
    let target = ctx.norm_target;
    let (mut first, mut hits) = (0, 0);
    let mut pos = ctx.window_start;
    while let Some(rel) = content[pos..ctx.window_end].find(target) {
        let start = pos + rel;
        hits += 1;
        if hits == 1 {
            first = start;
        }
        if hits > 1 {
            break;
        }
        let step = target.chars().next().map_or(1, char::len_utf8);
        pos = start + step;
    }

    let start = match hits {
        0 => {
            return SingleHunkOutcome::Error(format!("{prefix}: exact target text not found"));
        }
        1 => first,
        _ => {
            return SingleHunkOutcome::Error(format!(
                "{prefix}: exact target is ambiguous; add surrounding context"
            ));
        }
    };
    let end = start + target.len();
    if stale && ctx.hunk.symbol.is_some() {
        let (scope_start, scope_end) = match super::diagnostics::get_line_window_offsets(
            content,
            ctx.line_starts,
            ctx.hunk.start_line,
            ctx.hunk.end_line,
        ) {
            Ok(range) => range,
            Err(err) => return SingleHunkOutcome::Error(format!("{prefix}: {err}")),
        };
        if start < scope_start || end > scope_end {
            return SingleHunkOutcome::Error(format!(
                "{prefix}: unique target is outside requested symbol at current revision"
            ));
        }
    }
    SingleHunkOutcome::Matched {
        spans: vec![MatchSpan {
            start,
            end,
            replacement: ctx.norm_replacement.to_string(),
            hunk_index: ctx.idx,
        }],
        notes: Vec::new(),
    }
}
