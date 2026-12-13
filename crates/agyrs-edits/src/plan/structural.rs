use crate::plan::planner::HunkOptions;
use crate::types::{MAX_EDIT_FILE_BYTES, MatchSpan, MergedEditEntry};
use agyrs_core::encoding::normalize_crlf_cow;
use agyrs_core::structural::match_id;
use std::path::Path;

const MAX_AST_REWRITES: usize = 1_000;

pub(super) fn resolve_ast_spans(
    path: &Path,
    source: &str,
    item: &MergedEditEntry,
    options: HunkOptions<'_>,
) -> Result<Vec<MatchSpan>, String> {
    if item.ast_ops.is_empty() {
        return Ok(Vec::new());
    }
    let analyzer = options.analyzer.ok_or("AST provider unavailable")?;
    let revision = item
        .expected_rev
        .as_deref()
        .ok_or("AST rewrite requires expected_rev")?;
    let cancel = options.cancel.cloned().unwrap_or_default();
    let mut spans = Vec::new();
    let mut remaining_bytes = MAX_EDIT_FILE_BYTES as usize;
    let limit = || format!("AST rewrite exceeds {MAX_AST_REWRITES} matches per file");
    for (index, edit) in item.ast_ops.iter().enumerate() {
        if cancel.is_cancelled() {
            return Err("AST rewrite cancelled".into());
        }
        let remaining = MAX_AST_REWRITES - spans.len();
        let pattern = analyzer.compile_ast(&edit.language, &normalize_crlf_cow(&edit.pattern))?;
        let template = pattern.template(&normalize_crlf_cow(&edit.replacement))?;
        let scan_limit = if edit.match_id.is_some() {
            MAX_AST_REWRITES
        } else {
            remaining.max(1)
        };
        let mut result = pattern.find(path, source, scan_limit, &cancel)?;
        if result.truncated || result.matches.len() > scan_limit {
            return Err(limit());
        }
        if let Some(expected) = edit.expected_matches
            && expected != result.matches.len()
        {
            return Err(format!(
                "AST operation #{}: expected_matches={expected}, found {}. Repeat the AST search.",
                index + 1,
                result.matches.len()
            ));
        }
        if let Some(id) = &edit.match_id {
            result
                .matches
                .retain(|hit| match_id(revision, hit.range.clone()) == *id);
            if result.matches.len() != 1 {
                return Err(format!(
                    "AST operation #{}: match_id must select one current hit. Repeat the AST search.",
                    index + 1
                ));
            }
        }
        if result.matches.len() > remaining {
            return Err(limit());
        }
        if result.matches.is_empty() {
            return Err(format!("AST operation #{}: no matches", index + 1));
        }
        for hit in result.matches {
            if cancel.is_cancelled() {
                return Err("AST rewrite cancelled".into());
            }
            if hit.range.is_empty() || source.get(hit.range.clone()).is_none() {
                return Err("AST provider returned an invalid source range".into());
            }
            let replacement = template.render(source, &hit, remaining_bytes)?;
            remaining_bytes -= replacement.len();
            spans.push(MatchSpan {
                start: hit.range.start,
                end: hit.range.end,
                replacement,
                hunk_index: item.hunks.len() + item.symbol_ops.len() + index,
            });
        }
    }
    Ok(spans)
}
