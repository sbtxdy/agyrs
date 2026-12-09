//! Trigram-pruned in-memory `text`, `regex`, and `glob` search backed by `WorkspaceEngine`.
//!
//! Strictly conservative: any query using options outside the default workspace snapshot
//! (`include_ignored`, hidden/unignored-dir globs, non-UTF-8 explicit encodings, symlinked
//! repos, or repos exceeding the 512 MiB default content ceiling (overridable via
//! `AGYRS_MAX_ENGINE_BYTES`, `content_partial`) / 100_000-file engine cap (`catalog_truncated`))
//! returns `None` and transparently falls back to the parallel disk scanner with zero
//! behavioral change.

use super::discover::{TargetFile, TextFileMatch, classify_text_file, map_walked_display_path};
use super::engine::{
    CONTENT_OMITTED_PROBE_MAX_FILES, CONTENT_OMITTED_PROBE_TIMEOUT_MS, FileScanOutcome,
    MatchedFileOutcome, QueryAccumulator, SCAN_BATCH_SIZE, ScanContext,
    scan_decoded_content_with_seed, with_pooled_searcher,
};
use super::glob::{GlobFinalizeParams, finalize_glob_walk_output, glob_scan_limit};
use super::glob_filter::{
    ParsedGlobFilter, build_bare_dir_glob_hint, build_glob_path_mismatch_hint, parse_glob_filter,
    parse_glob_filter_for_kind, resolve_unignored_dirs,
};
use super::matcher::{FileTypeMatcher, compile_matcher};
use super::walk::{WalkResult, explicit_path_penetrates_ignored};
use crate::ast::ast_filter::{AstBatchFilter, AstCaches, AstPostprocessStats};
use crate::parse::types::{
    GlobKind, OutputMode, QueryBudget, SearchQuery, SearchQueryType, SkipTracker, SortBy,
    TextSearchResult, abs_posix_display, relative_prefix,
};
use agyrs_core::AstAnalyzer;
use agyrs_core::encoding::RequestedEncoding;
use agyrs_core::paths::{
    DEFAULT_IGNORE_DIRS, canonicalize_best_effort, find_git_root, normalize_lexical,
    rel_posix_under, strip_windows_verbatim,
};
use agyrs_core::workspace::{
    FileFingerprint, IndexedDecodeKind, RepoHandle, RepoState, TrigramQueryResult, WorkspaceEngine,
    cmp_dfs_posix,
};
use grep_matcher::Matcher;
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Computes the repo-relative POSIX prefix of `search_root` inside `repo_root` (`""` if identical).
/// Returns `None` if `search_root` lies outside `repo_root` or traverses any hidden (`.foo`) or
/// `DEFAULT_IGNORE_DIRS` segment excluded from `WorkspaceEngine`'s catalog.
pub(crate) fn eligible_repo_sub_prefix(repo_root: &Path, search_root: &Path) -> Option<String> {
    eligible_repo_sub_prefix_opt_canon(repo_root, search_root, false)
}

pub(crate) fn eligible_repo_sub_prefix_fast(
    repo_root: &Path,
    search_root: &Path,
    no_symlinks: bool,
) -> Option<String> {
    eligible_repo_sub_prefix_opt_canon(repo_root, search_root, no_symlinks)
}

fn eligible_repo_sub_prefix_opt_canon(
    repo_root: &Path,
    search_root: &Path,
    no_symlinks: bool,
) -> Option<String> {
    let sub_prefix = if no_symlinks {
        let lex = normalize_lexical(&strip_windows_verbatim(search_root.to_path_buf()));
        rel_posix_under(repo_root, &lex)
            .or_else(|| rel_posix_under(repo_root, &canonicalize_best_effort(search_root)))?
    } else {
        let canon_search = canonicalize_best_effort(search_root);
        rel_posix_under(repo_root, &canon_search)?
    };
    let clean = sub_prefix.trim_matches('/');
    if clean
        .split('/')
        .filter(|seg| !seg.is_empty())
        .any(|seg| seg.starts_with('.') || DEFAULT_IGNORE_DIRS.contains(&seg))
    {
        return None;
    }
    Some(clean.to_string())
}

fn filter_requires_cold_scan(filter: Option<&ParsedGlobFilter>) -> bool {
    filter.is_some_and(|gf| gf.targets_hidden)
        || !resolve_unignored_dirs(false, &[filter]).is_empty()
}

/// Fast CPU-only preflight check deciding whether a directory query is guaranteed to bypass
/// `WorkspaceEngine` and fall back to the cold disk scanner, so batches that only contain
/// cold-bound queries avoid constructing an unused repository index.
pub(crate) fn query_requires_cold_scan(query: &SearchQuery) -> bool {
    if query.include_ignored {
        return true;
    }
    match query.query_type {
        SearchQueryType::Git => true,
        SearchQueryType::Text | SearchQueryType::Regex => {
            if !matches!(
                query.encoding,
                RequestedEncoding::Auto | RequestedEncoding::Utf8
            ) {
                return true;
            }
            match parse_glob_filter(query.glob.as_deref(), false) {
                Ok(glob_filter) => filter_requires_cold_scan(glob_filter.as_ref()),
                Err(_) => true,
            }
        }
        SearchQueryType::Glob => {
            let trimmed = query.pattern.trim();
            let pattern = if trimmed.is_empty() { "**/*" } else { trimmed };
            let Ok(pattern_filter) =
                parse_glob_filter_for_kind(Some(pattern), query.case_sensitive, query.kind)
            else {
                return true;
            };
            let Ok(extra_filter) =
                parse_glob_filter_for_kind(query.glob.as_deref(), query.case_sensitive, query.kind)
            else {
                return true;
            };
            filter_requires_cold_scan(pattern_filter.as_ref())
                || filter_requires_cold_scan(extra_filter.as_ref())
        }
    }
}

/// Checks whether a directory query can be served from `WorkspaceEngine` without changing semantics,
/// returning the validated repo-relative POSIX prefix (`""` for repo root) when eligible.
pub(crate) fn can_use_repo_index(
    query: &SearchQuery,
    search_root: &Path,
    base_cwd: &Path,
    repo_root: &Path,
    filters: &[Option<&ParsedGlobFilter>],
) -> Option<String> {
    if query.include_ignored {
        return None;
    }
    if filters
        .iter()
        .any(|f| f.is_some_and(|gf| gf.targets_hidden))
    {
        return None;
    }
    if !resolve_unignored_dirs(false, filters).is_empty() {
        return None;
    }
    if query.path.is_some() && explicit_path_penetrates_ignored(search_root, base_cwd) {
        return None;
    }
    eligible_repo_sub_prefix(repo_root, search_root)
}

fn can_use_pre_resolved_index(
    query: &SearchQuery,
    search_root: &Path,
    base_cwd: &Path,
    filters: &[Option<&ParsedGlobFilter>],
) -> bool {
    if query.include_ignored {
        return false;
    }
    if filters
        .iter()
        .any(|f| f.is_some_and(|gf| gf.targets_hidden))
    {
        return false;
    }
    if !resolve_unignored_dirs(false, filters).is_empty() {
        return false;
    }
    if query.path.is_some() && explicit_path_penetrates_ignored(search_root, base_cwd) {
        return false;
    }
    true
}

/// For non-Git workspaces when `search_root` is a strict subdirectory inside `base_cwd`,
/// roots `WorkspaceEngine` at `base_cwd` so root-level ignore files (`.ignore`, `.gitignore`,
/// `.antigravityignore`) are loaded consistently with `walk.rs`.
pub(crate) fn effective_repo_seed<'a>(search_root: &'a Path, base_cwd: &'a Path) -> &'a Path {
    if search_root != base_cwd
        && find_git_root(search_root).is_none()
        && let Some(rel) = rel_posix_under(
            &canonicalize_best_effort(base_cwd),
            &canonicalize_best_effort(search_root),
        )
        && !rel.is_empty()
    {
        base_cwd
    } else {
        search_root
    }
}

fn resolve_indexed_repo(
    query: &SearchQuery,
    search_root: &Path,
    base_cwd: &Path,
    filters: &[Option<&ParsedGlobFilter>],
    engine: &WorkspaceEngine,
    pre_resolved: Option<(&Arc<RepoHandle>, Option<&str>)>,
    want_content: bool,
) -> Option<(Arc<RepoHandle>, String)> {
    let (pre_synced_repo, pre_sub_prefix) = match pre_resolved {
        Some((r, sub)) => (Some(r), sub),
        None => (None, None),
    };
    if let (Some(repo), Some(sub)) = (pre_synced_repo, pre_sub_prefix) {
        if !can_use_pre_resolved_index(query, search_root, base_cwd, filters) {
            return None;
        }
        return Some((Arc::clone(repo), sub.to_string()));
    }
    let repo_seed = effective_repo_seed(search_root, base_cwd);
    let tracked_root = match pre_synced_repo {
        Some(r) => r.root().to_path_buf(),
        None => engine.resolve_tracked_root(repo_seed),
    };
    let sub_prefix = can_use_repo_index(query, search_root, base_cwd, &tracked_root, filters)?;
    let repo = match pre_synced_repo {
        Some(r) => Arc::clone(r),
        None => {
            let r = engine.get_or_create_repo(repo_seed);
            r.sync_if_needed(want_content);
            r
        }
    };
    let sub_prefix = if repo.root() == tracked_root.as_path() {
        sub_prefix
    } else {
        eligible_repo_sub_prefix(repo.root(), search_root)?
    };
    Some((repo, sub_prefix))
}

/// Checks whether a non-empty `sub_prefix` is tracked in `state.dirs` (sorted by `cmp_dfs_posix`).
/// Subdirectories omitted from `state.dirs` (e.g. ignored by root `.gitignore`) fall back to disk.
pub(crate) fn is_indexed_subdir_tracked(state: &RepoState, sub_prefix: &str) -> bool {
    sub_prefix.is_empty()
        || state
            .dirs
            .binary_search_by(|d| cmp_dfs_posix(&d.rel_posix, sub_prefix))
            .is_ok()
}

/// On Windows, aligns a non-empty `sub_prefix` to the exact directory casing stored in
/// `state.dirs` (sorted by `cmp_dfs_posix`), returning `None` if no directory matches.
pub(crate) fn align_indexed_sub_prefix(state: &RepoState, sub_prefix: &str) -> Option<String> {
    if sub_prefix.is_empty() {
        return Some(String::new());
    }
    if is_indexed_subdir_tracked(state, sub_prefix) {
        return Some(sub_prefix.to_string());
    }
    if !cfg!(windows) {
        return None;
    }
    if let Some(found) = state
        .dirs
        .iter()
        .find(|d| d.rel_posix.eq_ignore_ascii_case(sub_prefix))
    {
        return Some(found.rel_posix.clone());
    }
    let lower = sub_prefix.to_lowercase();
    state
        .dirs
        .iter()
        .find(|d| d.rel_posix.to_lowercase() == lower)
        .map(|d| d.rel_posix.clone())
}

/// Strips `sub_prefix` from a repo-relative POSIX path, returning `None` if outside `search_root`.
#[inline]
pub(crate) fn strip_sub_prefix<'a>(rel_posix: &'a str, sub_prefix: &str) -> Option<&'a str> {
    if sub_prefix.is_empty() {
        Some(rel_posix)
    } else {
        rel_posix
            .strip_prefix(sub_prefix)
            .and_then(|rest| rest.strip_prefix('/'))
    }
}

#[inline]
pub(crate) fn within_max_depth(rel_from_search: &str, max_depth: Option<usize>) -> bool {
    let Some(max_d) = max_depth else {
        return true;
    };
    let trimmed = rel_from_search.trim_end_matches('/');
    let depth = trimmed.bytes().filter(|&b| b == b'/').count() + 1;
    depth <= max_d
}

fn has_blind_spot_scope_mismatch(
    state: &agyrs_core::workspace::RepoState,
    sub_prefix: &str,
    query: &SearchQuery,
    filters: &[Option<&ParsedGlobFilter>],
) -> bool {
    (state.unreachable_dirs > 0 || state.skipped_errors > 0)
        && (!sub_prefix.is_empty()
            || query.max_depth.is_some()
            || filters.iter().flatten().any(|f| !f.negatives.is_empty()))
}

/// Attempts to execute a directory `type: "glob"` query entirely from the live in-memory catalog.
pub(crate) fn try_run_indexed_glob(
    query: &SearchQuery,
    search_root: &Path,
    base_cwd: &Path,
    budget: &QueryBudget,
    engine: &WorkspaceEngine,
    pre_synced_repo: Option<&Arc<RepoHandle>>,
    pre_sub_prefix: Option<&str>,
) -> Option<Result<String, String>> {
    if budget.is_cancelled() {
        return Some(Err("Search cancelled.".to_string()));
    }
    let trimmed_pattern = query.pattern.trim();
    let pattern = if trimmed_pattern.is_empty() {
        "**/*"
    } else {
        trimmed_pattern
    };
    let type_matcher = match FileTypeMatcher::build(query.file_type.as_deref()) {
        Ok(m) => m,
        Err(e) => return Some(Err(e)),
    };
    let pattern_filter =
        match parse_glob_filter_for_kind(Some(pattern), query.case_sensitive, query.kind) {
            Ok(Some(f)) => f,
            Ok(None) => return Some(Err(format!("Invalid glob pattern '{pattern}'"))),
            Err(e) => return Some(Err(e)),
        };
    let extra_glob_filter =
        match parse_glob_filter_for_kind(query.glob.as_deref(), query.case_sensitive, query.kind) {
            Ok(f) => f,
            Err(e) => return Some(Err(e)),
        };

    let (repo, sub_prefix) = resolve_indexed_repo(
        query,
        search_root,
        base_cwd,
        &[Some(&pattern_filter), extra_glob_filter.as_ref()],
        engine,
        pre_synced_repo.map(|r| (r, pre_sub_prefix)),
        false,
    )?;
    let state = repo.read_state();
    let sub_prefix =
        if cfg!(windows) && !sub_prefix.is_empty() && state.initialized && !state.has_symlinks {
            align_indexed_sub_prefix(&state, &sub_prefix).unwrap_or(sub_prefix)
        } else {
            sub_prefix
        };
    if !state.initialized
        || state.has_symlinks
        || state.catalog_truncated
        || has_blind_spot_scope_mismatch(
            &state,
            &sub_prefix,
            query,
            &[Some(&pattern_filter), extra_glob_filter.as_ref()],
        )
        || !is_indexed_subdir_tracked(&state, &sub_prefix)
    {
        return None;
    }

    let rel_prefix = relative_prefix(base_cwd, search_root).filter(|p| !p.is_empty());
    let scan_limit = glob_scan_limit(query);
    let track_mtimes = query.sort_by == SortBy::Mtime;
    // The warm catalog already holds every file's `mtime_ns` in RAM, so `sort_by: "mtime"`
    // inspects all matching entries rather than pre-truncating at 2,000 in DFS/lexical order.
    let unbounded_mtime_scan = track_mtimes
        && matches!(
            query.output_mode,
            OutputMode::Content | OutputMode::FilesWithMatches
        );

    let matches_entry = |rel_from_search: &str, is_dir: bool| -> bool {
        if !within_max_depth(rel_from_search, query.max_depth) {
            return false;
        }
        let display_rel = rel_prefix
            .as_deref()
            .map(|prefix| format!("{prefix}/{rel_from_search}"));
        (is_dir
            || (type_matcher.matches(rel_from_search)
                && query.includes_test_path(search_root, rel_from_search)))
            && pattern_filter.matches_paths(rel_from_search, display_rel.as_deref(), is_dir)
            && extra_glob_filter.as_ref().is_none_or(|extra| {
                extra.matches_paths(rel_from_search, display_rel.as_deref(), is_dir)
            })
    };

    let mut matched: Vec<String> = Vec::new();
    let mut pre_mtimes: Option<HashMap<String, i128>> = track_mtimes.then(HashMap::new);
    let mut truncated = false;
    let include_files = matches!(query.kind, GlobKind::File | GlobKind::All);
    let include_dirs = matches!(query.kind, GlobKind::Directory | GlobKind::All);
    let mut fi = if include_files { 0 } else { state.files.len() };
    let mut di = if include_dirs { 0 } else { state.dirs.len() };

    // Two-pointer DFS merge keeps directories interleaved with files (matching `WalkBuilder`)
    // so `kind: "all"` never skips alphabetically earlier directories when files reach `scan_limit`.
    while fi < state.files.len() || di < state.dirs.len() {
        if ((fi + di) & 255) == 0 && budget.is_cancelled() {
            return Some(Err("Search cancelled.".to_string()));
        }
        let take_dir = match (state.files.get(fi), state.dirs.get(di)) {
            (Some(f), Some(d)) => {
                cmp_dfs_posix(&d.rel_posix, &f.rel_posix) != std::cmp::Ordering::Greater
            }
            (None, Some(_)) => true,
            (Some(_), None) => false,
            (None, None) => break,
        };
        let (raw_rel, is_dir, mtime_ns) = if take_dir {
            let d = &state.dirs[di];
            di += 1;
            (d.rel_posix.as_str(), true, d.mtime_ns)
        } else {
            let f = &state.files[fi];
            fi += 1;
            (f.rel_posix.as_str(), false, f.fingerprint.mtime_ns)
        };
        let Some(rel_sub) = strip_sub_prefix(raw_rel, &sub_prefix) else {
            continue;
        };
        if matches_entry(rel_sub, is_dir) {
            if !unbounded_mtime_scan && matched.len() >= scan_limit {
                truncated = true;
                break;
            }
            let entry_str = if is_dir {
                format!("{rel_sub}/")
            } else {
                rel_sub.to_string()
            };
            if let Some(ref mut map) = pre_mtimes {
                map.insert(entry_str.clone(), mtime_ns);
            }
            matched.push(entry_str);
        }
    }

    let unreachable_dirs = state.unreachable_dirs;
    let unreachable_dir_samples = state.unreachable_dir_samples.clone();
    let skipped_errors = state.skipped_errors;
    let skipped_samples = state.skipped_samples.clone();
    drop(state);

    let walked = WalkResult {
        files: matched,
        truncated,
        timed_out: false,
        cancelled: false,
        dirs_truncated: false,
        unreachable_dirs,
        unreachable_dir_samples,
        skipped_errors,
        skipped_samples,
    };

    Some(Ok(finalize_glob_walk_output(
        &walked,
        &GlobFinalizeParams {
            query,
            pattern,
            pattern_filter: &pattern_filter,
            extra_glob_filter: extra_glob_filter.as_ref(),
            search_root,
            base_cwd,
            rel_prefix: rel_prefix.as_deref(),
            budget,
            pre_mtimes: pre_mtimes.as_ref(),
        },
    )))
}

struct CandidateTarget {
    decode_kind: IndexedDecodeKind,
    fingerprint: FileFingerprint,
    text: Option<Arc<str>>,
    rel_sub: String,
}

pub(crate) struct IndexedTextSearchParams<'a> {
    pub(crate) query: &'a SearchQuery,
    pub(crate) search_root: &'a Path,
    pub(crate) base_cwd: &'a Path,
    pub(crate) budget: &'a QueryBudget,
    pub(crate) ast_analyzer: &'a dyn AstAnalyzer,
    pub(crate) ast_caches: &'a AstCaches,
    pub(crate) engine: &'a WorkspaceEngine,
    pub(crate) pre_synced_repo: Option<&'a Arc<RepoHandle>>,
    pub(crate) pre_sub_prefix: Option<&'a str>,
}

/// Attempts to execute a directory `text` / `regex` query from the live trigram-indexed RAM store.
pub(crate) fn try_run_indexed_text_or_regex(
    p: &IndexedTextSearchParams<'_>,
) -> Option<Result<(TextSearchResult, AstPostprocessStats), String>> {
    let IndexedTextSearchParams {
        query,
        search_root,
        base_cwd,
        budget,
        ast_analyzer,
        ast_caches,
        engine,
        pre_synced_repo,
        pre_sub_prefix,
    } = *p;
    if budget.is_cancelled() {
        return Some(Err("Search cancelled.".to_string()));
    }
    if !matches!(
        query.encoding,
        RequestedEncoding::Auto | RequestedEncoding::Utf8
    ) {
        return None;
    }

    let type_matcher = match FileTypeMatcher::build(query.file_type.as_deref()) {
        Ok(m) => m,
        Err(e) => return Some(Err(e)),
    };
    let glob_filter = match parse_glob_filter(query.glob.as_deref(), false) {
        Ok(f) => f,
        Err(e) => return Some(Err(e)),
    };

    let compiled = match compile_matcher(query) {
        Ok(c) => c,
        Err(e) => return Some(Err(e)),
    };
    let (repo, sub_prefix) = resolve_indexed_repo(
        query,
        search_root,
        base_cwd,
        &[glob_filter.as_ref()],
        engine,
        pre_synced_repo.map(|r| (r, pre_sub_prefix)),
        true,
    )?;
    let state = repo.read_state();
    let sub_prefix =
        if cfg!(windows) && !sub_prefix.is_empty() && state.initialized && !state.has_symlinks {
            align_indexed_sub_prefix(&state, &sub_prefix).unwrap_or(sub_prefix)
        } else {
            sub_prefix
        };
    if !state.initialized
        || state.has_symlinks
        || state.catalog_truncated
        || !state.covers_search_content(&sub_prefix, query.file_type.as_deref())
        || state.content_partial
        || has_blind_spot_scope_mismatch(&state, &sub_prefix, query, &[glob_filter.as_ref()])
        || !is_indexed_subdir_tracked(&state, &sub_prefix)
    {
        return None;
    }
    let trigrams = state.trigrams.as_ref()?;

    let rel_prefix = relative_prefix(base_cwd, search_root);
    let external_base = rel_prefix.is_none().then(|| abs_posix_display(search_root));
    let rel_prefix_non_empty = rel_prefix.as_deref().filter(|p| !p.is_empty());

    let tri_res = match query.query_type {
        SearchQueryType::Text => trigrams.query_literal(&query.pattern, query.case_sensitive),
        SearchQueryType::Regex => trigrams.query_regex(&query.pattern, query.case_sensitive),
        _ => return None,
    };

    let already_lex_sorted: bool;
    let candidate_indices: Vec<usize> = match tri_res {
        TrigramQueryResult::All => {
            already_lex_sorted = query.sort_by == SortBy::Path;
            if already_lex_sorted {
                // Directly stream pre-sorted `lex_order_indices` with zero sorting.
                state.lex_order_indices.clone()
            } else {
                (0..state.files.len()).collect()
            }
        }
        TrigramQueryResult::Candidates(ids) => {
            let mut idxs: Vec<usize> = ids
                .into_iter()
                .filter_map(|id| state.id_to_idx.get(&id).copied())
                .collect();
            // Include only precomputed non-standard files (oversized/unreadable, or non-UTF8
            // under strict UTF-8) in O(special_files) rather than scanning all `state.files`.
            let strict_utf8 = query.encoding == RequestedEncoding::Utf8;
            let has_special = !state.special_skip_indices.is_empty()
                || (strict_utf8 && !state.non_utf8_auto_indices.is_empty());
            if has_special {
                let mut extra_set: HashSet<usize> = idxs.iter().copied().collect();
                for &idx in &state.special_skip_indices {
                    if extra_set.insert(idx) {
                        idxs.push(idx);
                    }
                }
                if strict_utf8 {
                    for &idx in &state.non_utf8_auto_indices {
                        if extra_set.insert(idx) {
                            idxs.push(idx);
                        }
                    }
                }
            }
            if query.sort_by == SortBy::Path {
                // O(1) integer rank comparison matches `rel.cmp` order with zero string compares.
                idxs.sort_unstable_by_key(|&idx| state.lex_rank[idx]);
                already_lex_sorted = true;
            } else {
                idxs.sort_unstable_by(|&a, &b| {
                    state.files[b]
                        .fingerprint
                        .mtime_ns
                        .cmp(&state.files[a].fingerprint.mtime_ns)
                        .then_with(|| state.lex_rank[a].cmp(&state.lex_rank[b]))
                });
                already_lex_sorted = true;
            }
            idxs
        }
    };

    let mut ordered_indices = candidate_indices;
    if !already_lex_sorted && ordered_indices.len() > 1 {
        ordered_indices.sort_unstable_by(|&a, &b| {
            state.files[b]
                .fingerprint
                .mtime_ns
                .cmp(&state.files[a].fingerprint.mtime_ns)
                .then_with(|| state.lex_rank[a].cmp(&state.lex_rank[b]))
        });
    }

    // First collect filtered indices without cloning `rel_sub: String` or `Arc<str>`.
    // On `TrigramQueryResult::All` (e.g. short `<3B` queries hitting on the first 64 files),
    // lazy batch materialization avoids thousands of wasted heap clones.
    let mut skipped_default_noise = 0usize;
    let mut filtered_indices: Vec<usize> = Vec::with_capacity(ordered_indices.len().min(256));
    for idx in ordered_indices {
        let f = &state.files[idx];
        let Some(rel_sub) = strip_sub_prefix(&f.rel_posix, &sub_prefix) else {
            continue;
        };
        if !within_max_depth(rel_sub, query.max_depth) {
            continue;
        }
        match classify_text_file(
            query,
            &type_matcher,
            glob_filter.as_ref(),
            rel_prefix_non_empty,
            search_root,
            rel_sub,
            false,
        ) {
            TextFileMatch::Included => filtered_indices.push(idx),
            TextFileMatch::SkippedDefaultNoise => skipped_default_noise += 1,
            TextFileMatch::Excluded => {}
        }
    }

    let mut skips = SkipTracker::new(query.encoding_label.as_deref());
    skips.merge_unreachable_dirs(state.unreachable_dirs, &state.unreachable_dir_samples);
    skips.merge_unreadable(state.skipped_errors, &state.skipped_samples);

    let total_targets = filtered_indices.len();
    if total_targets == 0 {
        let empty_hint = if query.glob.is_some() {
            build_glob_path_mismatch_hint(
                base_cwd,
                search_root,
                rel_prefix_non_empty,
                query.glob.as_deref(),
                glob_filter.as_ref(),
            )
            .or_else(|| {
                build_bare_dir_glob_hint(
                    base_cwd,
                    search_root,
                    rel_prefix_non_empty,
                    glob_filter.as_ref(),
                )
            })
        } else {
            None
        };
        drop(state);
        return Some(Ok((
            TextSearchResult {
                external_base,
                empty_hint,
                skip_notes: skips.to_info(),
                skipped_default_noise,
                ..TextSearchResult::default()
            },
            AstPostprocessStats::default(),
        )));
    }

    let materialize_into = |state_guard: &agyrs_core::workspace::RepoState,
                            idxs: &[usize],
                            out: &mut Vec<CandidateTarget>| {
        out.clear();
        if out.capacity() < idxs.len() {
            out.reserve(idxs.len() - out.capacity());
        }
        for &idx in idxs {
            let f = &state_guard.files[idx];
            let Some(rel_sub) = strip_sub_prefix(&f.rel_posix, &sub_prefix) else {
                continue;
            };
            out.push(CandidateTarget {
                decode_kind: f.decode_kind,
                fingerprint: f.fingerprint,
                text: f.text.clone(),
                rel_sub: rel_sub.to_string(),
            });
        }
    };

    // For small/medium candidate sets (`<= 256`), materialize everything in one pass and never
    // re-lock `state`. For large sets (e.g. `All` on 4k+ files), materialize lazily per batch.
    let eager_all = total_targets <= 256;
    let mut eager_targets = Vec::new();
    if eager_all {
        materialize_into(&state, &filtered_indices, &mut eager_targets);
    }
    let expected_generation = state.catalog_generation;
    let expected_content_gen = state.content_generation;

    // Release the write-preferring `RwLockReadGuard` BEFORE any `rayon::par_iter()`
    // so work-stealing on the global Rayon pool can never deadlock with a waiting writer.
    drop(state);

    let has_ast_filters = query.has_ast_filters();
    let ast_filter = has_ast_filters.then(|| AstBatchFilter::new(query, ast_analyzer, ast_caches));
    let (ctx, post_per_file_cap) = ScanContext::for_query(
        query,
        &compiled,
        false,
        ast_analyzer,
        ast_caches,
        ast_filter.as_ref(),
        budget,
    );
    let run_enclosing = ast_filter
        .as_ref()
        .is_some_and(AstBatchFilter::run_enclosing);

    let rel_prefix_ref = rel_prefix.as_deref();
    let scan_one = |cand: &CandidateTarget, scan_ctx: &ScanContext<'_>| -> FileScanOutcome {
        if scan_ctx.budget.is_cancelled() {
            return FileScanOutcome::Cancelled;
        }
        if Instant::now() >= scan_ctx.budget.deadline {
            return FileScanOutcome::TimedOut;
        }
        let make_display = || map_walked_display_path(search_root, rel_prefix_ref, &cand.rel_sub).0;
        match cand.decode_kind {
            IndexedDecodeKind::TooLarge => FileScanOutcome::Oversized(make_display()),
            _ if cand.fingerprint.len > scan_ctx.max_file_bytes as u64 => {
                FileScanOutcome::Oversized(make_display())
            }
            IndexedDecodeKind::Binary => FileScanOutcome::BinarySkip,
            IndexedDecodeKind::Unreadable | IndexedDecodeKind::Unloaded => {
                FileScanOutcome::Unreadable(make_display())
            }
            IndexedDecodeKind::NonUtf8Auto if query.encoding == RequestedEncoding::Utf8 => {
                FileScanOutcome::EncodingSkip(make_display())
            }
            IndexedDecodeKind::Utf16Bomless if query.encoding == RequestedEncoding::Utf8 => {
                FileScanOutcome::BinarySkip
            }
            IndexedDecodeKind::Utf8
            | IndexedDecodeKind::Utf16Bom
            | IndexedDecodeKind::Utf16Bomless
            | IndexedDecodeKind::NonUtf8Auto => {
                let Some(ref text) = cand.text else {
                    return FileScanOutcome::NoMatch;
                };
                // Fast pre-check before allocating `TargetFile { rel, abs }` or touching `ast_caches`.
                if let super::matcher::CompiledMatcher::SingleLine { matcher, .. } =
                    scan_ctx.compiled
                {
                    match matcher.is_match(text.as_bytes()) {
                        Ok(false) => return FileScanOutcome::NoMatch,
                        Ok(true) if scan_ctx.probe_files_only => {
                            return FileScanOutcome::Matched(Box::new(MatchedFileOutcome {
                                rel_file: make_display(),
                                abs_path: std::path::PathBuf::new(),
                                lines: Vec::new(),
                                count: 1,
                                file_truncated: false,
                                filtered_noise: 0,
                                filtered_defs: 0,
                                filtered_refs: 0,
                                kept_defs: 0,
                                kept_refs: 0,
                            }));
                        }
                        _ => {}
                    }
                }
                let (rel, abs) =
                    map_walked_display_path(search_root, rel_prefix_ref, &cand.rel_sub);
                let target = TargetFile { rel, abs };
                with_pooled_searcher(query.context_lines, query.output_mode, |searcher| {
                    scan_decoded_content_with_seed(
                        &target,
                        text,
                        Some((cand.fingerprint, text)),
                        scan_ctx,
                        searcher,
                    )
                })
            }
        }
    };

    let mut acc = QueryAccumulator::new(query, false, post_per_file_cap, run_enclosing, skips);
    acc.next_unscanned_offset = total_targets;

    let mut cursor = 0usize;
    let mut lazy_batch_buf: Vec<CandidateTarget> = Vec::new();
    while cursor < total_targets {
        if budget.is_cancelled() || acc.cancelled {
            return Some(Err("Search cancelled.".to_string()));
        }
        if acc.truncated {
            acc.next_unscanned_offset = cursor;
            break;
        }
        if budget.is_expired() {
            acc.next_unscanned_offset = cursor;
            acc.scan_timed_out = true;
            acc.truncated = true;
            break;
        }
        let end = if total_targets >= 16 || has_ast_filters {
            (cursor + SCAN_BATCH_SIZE).min(total_targets)
        } else {
            total_targets
        };
        let chunk: &[CandidateTarget] = if eager_all {
            &eager_targets[cursor..end]
        } else {
            let state_guard = repo.read_state();
            if state_guard.catalog_generation != expected_generation
                || !state_guard.covers_search_content(&sub_prefix, query.file_type.as_deref())
                || state_guard.content_partial
                || state_guard.has_symlinks
                || state_guard.catalog_truncated
                || (query.sort_by == SortBy::Mtime
                    && state_guard.content_generation != expected_content_gen)
            {
                drop(state_guard);
                return None;
            }
            materialize_into(
                &state_guard,
                &filtered_indices[cursor..end],
                &mut lazy_batch_buf,
            );
            drop(state_guard);
            &lazy_batch_buf
        };
        let use_par = if has_ast_filters {
            chunk.len() >= 4
        } else {
            total_targets >= 16
        };
        let outcomes: Vec<FileScanOutcome> = if use_par {
            chunk.par_iter().map(|c| scan_one(c, &ctx)).collect()
        } else {
            chunk.iter().map(|c| scan_one(c, &ctx)).collect()
        };
        let mut broke_on_timeout = false;
        for outcome in outcomes {
            if acc.fold_outcome(outcome, end) {
                broke_on_timeout = true;
                break;
            }
        }
        cursor = end;
        if acc.cancelled || budget.is_cancelled() {
            return Some(Err("Search cancelled.".to_string()));
        }
        if broke_on_timeout {
            break;
        }
    }

    // Match `engine.rs` exactly: skip omitted-file probe when `has_ast_filters` is active
    // (avoiding Tree-sitter parsing on omitted files), otherwise probe remaining candidates in RAM.
    if !acc.summary_like && acc.truncated && !acc.scan_timed_out {
        let rem_len = total_targets.saturating_sub(acc.next_unscanned_offset);
        if rem_len > 0 {
            if acc.has_ast_filters {
                acc.probe_incomplete = true;
            } else {
                let probe_end = rem_len.min(CONTENT_OMITTED_PROBE_MAX_FILES);
                if probe_end < rem_len {
                    acc.probe_incomplete = true;
                }
                let probe_deadline = budget
                    .deadline
                    .min(Instant::now() + Duration::from_millis(CONTENT_OMITTED_PROBE_TIMEOUT_MS));
                let mut probe_budget = budget.clone();
                probe_budget.deadline = probe_deadline;
                let probe_ctx = ctx.for_probe(&probe_budget);
                let probe_slice: &[CandidateTarget] = if eager_all {
                    &eager_targets[acc.next_unscanned_offset..acc.next_unscanned_offset + probe_end]
                } else {
                    let state_guard = repo.read_state();
                    if state_guard.catalog_generation != expected_generation
                        || !state_guard
                            .covers_search_content(&sub_prefix, query.file_type.as_deref())
                        || state_guard.content_partial
                        || state_guard.has_symlinks
                        || state_guard.catalog_truncated
                        || (query.sort_by == SortBy::Mtime
                            && state_guard.content_generation != expected_content_gen)
                    {
                        drop(state_guard);
                        acc.probe_incomplete = true;
                        &[]
                    } else {
                        materialize_into(
                            &state_guard,
                            &filtered_indices
                                [acc.next_unscanned_offset..acc.next_unscanned_offset + probe_end],
                            &mut lazy_batch_buf,
                        );
                        drop(state_guard);
                        &lazy_batch_buf
                    }
                };
                if !probe_slice.is_empty() {
                    let probe_outcomes: Vec<FileScanOutcome> = if probe_slice.len() >= 16 {
                        probe_slice
                            .par_iter()
                            .map(|c| scan_one(c, &probe_ctx))
                            .collect()
                    } else {
                        probe_slice
                            .iter()
                            .map(|c| scan_one(c, &probe_ctx))
                            .collect()
                    };
                    for outcome in probe_outcomes {
                        acc.fold_probe_outcome(outcome);
                        if acc.cancelled {
                            return Some(Err("Search cancelled.".to_string()));
                        }
                    }
                }
            }
        }
    }
    drop(eager_targets);

    let empty_hint = if acc.files.is_empty() && !acc.truncated && query.glob.is_some() {
        build_bare_dir_glob_hint(
            base_cwd,
            search_root,
            rel_prefix_non_empty,
            glob_filter.as_ref(),
        )
    } else {
        None
    };

    Some(Ok(acc.finish(
        total_targets,
        false,
        false,
        external_base,
        empty_hint,
        skipped_default_noise,
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse::types::{SearchQuery, SearchQueryType};
    use agyrs_core::OutlineSymbol;
    use std::fs;
    use std::path::PathBuf;

    struct NoopAstAnalyzer;
    impl AstAnalyzer for NoopAstAnalyzer {
        fn is_supported_path(&self, _path: &Path) -> bool {
            false
        }
        fn extract_symbols(&self, _path: &Path, _lines: &[&str]) -> Vec<OutlineSymbol> {
            Vec::new()
        }
    }

    fn make_temp_search_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "agy-indexed-parity-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn base_text_query(pattern: &str) -> SearchQuery {
        SearchQuery::new(SearchQueryType::Text, pattern)
    }

    #[test]
    fn indexed_search_matches_disk_on_glob_case_utf16_path_sort_and_glob_all() {
        let root = make_temp_search_dir("parity");
        fs::create_dir_all(root.join("foo")).unwrap();
        fs::create_dir_all(root.join("aaa_dir")).unwrap();
        fs::write(root.join("foo-bar.rs"), "needle_order_token();\n").unwrap();
        fs::write(root.join("foo/bar.rs"), "needle_order_token();\n").unwrap();

        // UTF-16 LE BOM file containing `utf16_needle_token`.
        let mut utf16 = vec![0xFFu8, 0xFEu8];
        for cu in "utf16_needle_token\n".encode_utf16() {
            utf16.extend_from_slice(&cu.to_le_bytes());
        }
        fs::write(root.join("wide.txt"), &utf16).unwrap();

        let engine = WorkspaceEngine::new_default();
        let analyzer = NoopAstAnalyzer;
        let caches = AstCaches::default();
        let budget = QueryBudget::from_timeout_secs(10);

        // 1) Uppercase glob `*.RS` must match lowercase `.rs` files even when `case_sensitive: true`.
        let mut q_glob = base_text_query("needle_order_token");
        q_glob.glob = Some("*.RS".to_string());
        let (res_glob, _) = try_run_indexed_text_or_regex(&IndexedTextSearchParams {
            query: &q_glob,
            search_root: &root,
            base_cwd: &root,
            budget: &budget,
            ast_analyzer: &analyzer,
            ast_caches: &caches,
            engine: &engine,
            pre_synced_repo: None,
            pre_sub_prefix: None,
        })
        .expect("indexed hit")
        .expect("ok");
        let files: Vec<&str> = res_glob.files.iter().map(|f| f.file.as_str()).collect();
        // 4) `sort_by: "path"` must put `foo-bar.rs` BEFORE `foo/bar.rs` (`rel.cmp` order).
        assert_eq!(files, vec!["foo-bar.rs", "foo/bar.rs"]);

        // 2) UTF-16 BOM file must still match under `encoding: "utf8"` (matching `decode.rs`).
        let mut q_utf16 = base_text_query("utf16_needle_token");
        q_utf16.encoding = RequestedEncoding::Utf8;
        let (res_utf16, _) = try_run_indexed_text_or_regex(&IndexedTextSearchParams {
            query: &q_utf16,
            search_root: &root,
            base_cwd: &root,
            budget: &budget,
            ast_analyzer: &analyzer,
            ast_caches: &caches,
            engine: &engine,
            pre_synced_repo: None,
            pre_sub_prefix: None,
        })
        .expect("indexed hit")
        .expect("ok");
        assert_eq!(res_utf16.files.len(), 1);
        assert_eq!(res_utf16.files[0].file, "wide.txt");

        // 3) `kind: "all"` glob includes alphabetically early directory `aaa_dir/`.
        let mut q_all = base_text_query("**/*");
        q_all.query_type = SearchQueryType::Glob;
        q_all.kind = GlobKind::All;
        let glob_out = try_run_indexed_glob(&q_all, &root, &root, &budget, &engine, None, None)
            .expect("indexed glob hit")
            .expect("ok");
        assert!(glob_out.contains("aaa_dir/"), "got: {glob_out}");

        // Concurrent indexed queries on global Rayon pool never deadlock with write lock.
        let repo = engine.get_or_create_repo(&root);
        (0..16).into_par_iter().for_each(|i| {
            if i % 5 == 0 {
                let _w = repo.read_state();
            } else {
                let res = try_run_indexed_text_or_regex(&IndexedTextSearchParams {
                    query: &q_glob,
                    search_root: &root,
                    base_cwd: &root,
                    budget: &budget,
                    ast_analyzer: &analyzer,
                    ast_caches: &caches,
                    engine: &engine,
                    pre_synced_repo: Some(&repo),
                    pre_sub_prefix: None,
                });
                assert!(res.is_some());
            }
        });

        let _ = fs::remove_dir_all(&root);
    }
}
