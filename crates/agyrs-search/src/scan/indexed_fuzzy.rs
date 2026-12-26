//! In-memory `type: "fuzzy"` file path ranking backed by `WorkspaceEngine`.

use super::fuzzy::{
    FuzzyCandidates, PARALLEL_SCORE_THRESHOLD, finish_fuzzy_matches, parse_fuzzy_terms,
};
use super::glob_filter::parse_glob_filter;
use super::indexed_glob::{
    align_indexed_sub_prefix, has_blind_spot_scope_mismatch, resolve_indexed_repo,
    strip_sub_prefix, within_max_depth,
};
use super::matcher::FileTypeMatcher;
use super::walk::WalkResult;
use crate::parse::types::{
    QueryBudget, SearchBody, SearchQuery, abs_posix_display, relative_prefix_with_index,
};
use agyrs_core::workspace::{RepoHandle, WorkspaceEngine};
use rayon::prelude::*;
use std::path::Path;
use std::sync::Arc;

/// Attempts to execute a directory `type: "fuzzy"` query from `WorkspaceEngine`'s catalog.
/// Returns `None` whenever the index is uninitialized, truncated, symlinked, outside
/// the tracked repository, or requires cold ignore/hidden traversal.
pub(crate) fn try_run_indexed_fuzzy(
    query: &SearchQuery,
    search_root: &Path,
    base_cwd: &Path,
    budget: &QueryBudget,
    engine: &WorkspaceEngine,
    pre_synced_repo: Option<&Arc<RepoHandle>>,
    pre_sub_prefix: Option<&str>,
) -> Option<Result<SearchBody, String>> {
    if query.include_ignored {
        return None;
    }
    let terms = match parse_fuzzy_terms(&query.pattern) {
        Ok(t) => t,
        Err(err) => return Some(Err(err)),
    };
    let type_matcher = match FileTypeMatcher::build(query.file_type.as_deref()) {
        Ok(m) => m,
        Err(err) => return Some(Err(err)),
    };
    let glob_filter = match parse_glob_filter(query.glob.as_deref(), false) {
        Ok(gf) => gf,
        Err(err) => return Some(Err(err)),
    };
    let (repo, sub_prefix) = resolve_indexed_repo(
        query,
        search_root,
        base_cwd,
        &[glob_filter.as_ref()],
        engine,
        pre_synced_repo.map(|r| (r, pre_sub_prefix)),
        false,
    )?;

    let state = repo.read_state();
    let sub_prefix = align_indexed_sub_prefix(&state, &sub_prefix)?;
    if has_blind_spot_scope_mismatch(&state, &sub_prefix, query, &[glob_filter.as_ref()]) {
        return None;
    }

    let rel_prefix = relative_prefix_with_index(base_cwd, search_root, Some(&sub_prefix));
    let display_prefix = rel_prefix.as_deref().filter(|s| !s.is_empty());
    let limit = query.max_results.saturating_add(1);
    let mut top = FuzzyCandidates::default();
    // Keep filtering and traversal evidence on the same catalog generation.
    // Own the selected paths so Rayon never runs under the repository read lock.
    let mut pending = (state.files.len() >= PARALLEL_SCORE_THRESHOLD).then(Vec::new);

    for (idx, file) in state.files.iter().enumerate() {
        if (idx & 255) == 0 && budget.is_cancelled() {
            return Some(Err("Search cancelled.".to_string()));
        }
        let Some(rel_from_search) = strip_sub_prefix(&file.rel_posix, &sub_prefix) else {
            continue;
        };
        if !within_max_depth(rel_from_search, query.max_depth) {
            continue;
        }
        if !type_matcher.matches(rel_from_search) {
            continue;
        }
        let display_rel = if query.exclude_tests || glob_filter.is_some() {
            display_prefix.map(|p| format!("{p}/{rel_from_search}"))
        } else {
            None
        };
        if query.exclude_tests
            && agyrs_core::lang::is_test_path(Path::new(
                display_rel.as_deref().unwrap_or(rel_from_search),
            ))
        {
            continue;
        }
        if let Some(gf) = glob_filter.as_ref()
            && !gf.matches_paths(rel_from_search, display_rel.as_deref(), false)
        {
            continue;
        }
        let display = match &rel_prefix {
            Some(p) if p.is_empty() => rel_from_search.to_string(),
            Some(p) => format!("{p}/{rel_from_search}"),
            None => abs_posix_display(&file.abs_path),
        };
        if let Some(rows) = &mut pending {
            // Root-anchored terms use the path relative to the search directory.
            let relative = (rel_prefix.as_deref() != Some("")).then(|| rel_from_search.to_owned());
            rows.push((display, relative));
        } else {
            top.push(display, rel_from_search, &terms, limit);
        }
    }

    let walked = WalkResult {
        unreachable_dirs: state.unreachable_dirs,
        unreachable_dir_samples: state.unreachable_dir_samples.clone(),
        skipped_errors: state.skipped_errors,
        skipped_samples: state.skipped_samples.clone(),
        ..WalkResult::default()
    };
    drop(state);

    if let Some(mut rows) = pending {
        // Poll before every bounded chunk, even when shards run out of order.
        let scored = rows
            .par_chunks_mut(128)
            .map(|chunk| {
                if budget.is_cancelled() {
                    return None;
                }
                let mut local = FuzzyCandidates::default();
                for (display, relative) in chunk {
                    local.push_display(std::mem::take(display), relative.as_deref(), &terms, limit);
                }
                Some(local)
            })
            .try_reduce(FuzzyCandidates::default, |a, b| Some(a.merge(b, limit)));
        let Some(scored) = scored else {
            return Some(Err("Search cancelled.".to_string()));
        };
        top = scored;
    }
    if budget.is_cancelled() {
        return Some(Err("Search cancelled.".to_string()));
    }
    Some(Ok(finish_fuzzy_matches(
        top,
        &terms,
        query.max_results,
        query.max_line_chars,
        &walked,
    )))
}
