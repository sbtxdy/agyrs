//! Exact matching for patches and for rebasing an edit onto a changed revision.

use crate::plan::diagnostics::offset_to_line;
use crate::plan::matcher::{HunkMatchContext, SingleHunkOutcome};
use crate::types::MatchSpan;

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
    let is_patch = ctx.hunk.patch_anchor.is_some();
    let hint = ctx
        .hunk
        .patch_anchor
        .as_ref()
        .filter(|_| !stale)
        .and_then(|anchor| anchor.old_start);
    let (mut first, mut hits, mut nearby, mut near_hits) = (0, 0, 0, 0);
    let mut pos = ctx.window_start;
    while let Some(rel) = content[pos..ctx.window_end].find(target) {
        let start = pos + rel;
        let end = start + target.len();
        if !is_patch
            || ((start == 0 || content.as_bytes()[start - 1] == b'\n')
                && (target.ends_with('\n') || end == content.len()))
        {
            hits += 1;
            if hits == 1 {
                first = start;
            }
            if hint.is_some_and(|line| offset_to_line(ctx.line_starts, start).abs_diff(line) <= 30)
            {
                nearby = start;
                near_hits += 1;
            }
            if hits > 1 && (hint.is_none() || near_hits > 1) {
                break;
            }
        }
        // Probe overlapping occurrences too. Patch anchors always start on line boundaries.
        let step = if is_patch {
            content[start..ctx.window_end]
                .find('\n')
                .map_or(ctx.window_end - start, |i| i + 1)
        } else {
            target.chars().next().map_or(1, char::len_utf8)
        };
        pos = start + step;
    }

    let start = match (hits, near_hits) {
        (0, _) => {
            return SingleHunkOutcome::Error(format!("{prefix}: exact target text not found"));
        }
        (1, _) => first,
        (_, 1) => nearby,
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
    if is_patch
        && !ctx.norm_replacement.is_empty()
        && !ctx.norm_replacement.ends_with('\n')
        && end != content.len()
    {
        return SingleHunkOutcome::Error(format!(
            "{prefix}: patch new-side EOF marker does not match file end"
        ));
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
