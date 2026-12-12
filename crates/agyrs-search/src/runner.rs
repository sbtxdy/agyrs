//! Batch search orchestration across hot indexed repos, fused cold walks, and single queries.

use crate::ast::ast_filter::AstCaches;
use crate::parse::types::{ExecutedQuerySection, QueryBudget, TextCost};
use crate::parse::{
    EXAMPLE_BATCH_SEARCH, GlobKind, SearchQuery, SearchQueryType, format_query_header,
    parse_batch_queries, parse_single_query,
};
use crate::render::batch_budget::format_batch_search_output_with_status;
use crate::scan::engine::{
    TextSearchParams, finalize_text_or_regex_section, run_text_or_regex_search,
};
use crate::scan::fused::{
    BatchWalkCache, FusedGroupKey, FusedQueryItem, SharedWalkKey, run_fused_text_group,
    shared_walk_key_for_glob,
};
use crate::scan::fuzzy::{FuzzyFileSearch, FuzzyResolveOptions};
use crate::scan::git::run_git_query;
use crate::scan::glob::run_glob_query;
use crate::scan::glob_filter::parse_glob_filter_for_kind;
use crate::scan::indexed::{
    IndexedTextSearchParams, align_indexed_sub_prefix, effective_repo_seed,
    eligible_repo_sub_prefix, eligible_repo_sub_prefix_fast, query_requires_cold_scan,
    try_run_indexed_fuzzy, try_run_indexed_glob, try_run_indexed_text_or_regex,
};
use crate::scan::symbol::{run_symbol_search, try_run_indexed_symbol};
use crate::scan::walk::explicit_path_penetrates_ignored;
use agyrs_core::args::{
    HOST_TOP_LEVEL_EXTRA_KEYS, collect_unknown_key_errors, format_unknown_keys_error,
    parse_clamped_usize, parse_strict_optional_usize, with_validation_example,
};
use agyrs_core::ignore_rules::path_ignored_by_ancestor_gitignore;
use agyrs_core::paths::{resolve_checked_path, validate_existing_dir};
use agyrs_core::rayon_bridge::spawn_rayon;
use agyrs_core::workspace::{RepoHandle, SearchContentScope, WorkspaceEngine};
use agyrs_core::{AstAnalyzer, ToolOutput, ToolRuntimeConfig};
use rayon::prelude::*;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// Cancels a request-scoped child token when dropped so aborted search futures stop Rayon work.
struct CancelOnDrop(CancellationToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

pub const TOP_LEVEL_KEYS: &[&str] = &[
    "cwd",
    "queries",
    "max_chars",
    "result_offset",
    "expected_rev",
];

enum PreparedQuery {
    Ready { header: String, query: SearchQuery },
    Failed { header: String, error: String },
}

struct ResolvedQueryParams {
    header: String,
    query: SearchQuery,
    search_root: PathBuf,
    target_meta: std::fs::Metadata,
    base_cwd: PathBuf,
    budget: QueryBudget,
    ast_analyzer: Arc<dyn AstAnalyzer>,
    ast_caches: AstCaches,
    walk_cache: BatchWalkCache,
}

fn resolve_search_path(raw: &str, base_cwd: &Path) -> Result<PathBuf, String> {
    let resolved = resolve_checked_path(raw, base_cwd)?;
    if resolved.as_os_str().is_empty() {
        Ok(PathBuf::from("."))
    } else {
        Ok(resolved)
    }
}

fn format_metadata_error(
    query_path: Option<&str>,
    base_cwd: &Path,
    kind: std::io::ErrorKind,
    detail: impl std::fmt::Display,
) -> String {
    let display_target = query_path
        .map(str::to_string)
        .unwrap_or_else(|| base_cwd.display().to_string());
    if kind == std::io::ErrorKind::NotFound {
        format!("Path does not exist: {display_target}")
    } else {
        format!("Cannot access path {display_target}: {detail}")
    }
}

fn push_fused_or_deferred(
    cand: IndexedCandidate,
    fused_groups: &mut HashMap<FusedGroupKey, Vec<FusedQueryItem>>,
    deferred_non_fused: &mut Vec<IndexedCandidate>,
) {
    let (idx, header, query, search_root, target_meta) = cand;
    if matches!(
        query.query_type,
        SearchQueryType::Text | SearchQueryType::Regex
    ) && target_meta.is_dir()
    {
        let key = FusedGroupKey {
            search_root,
            explicit_path: query.path.is_some(),
            include_ignored: query.include_ignored,
            max_depth: query.max_depth,
            sort_by: query.sort_by,
            encoding: query.encoding,
        };
        fused_groups.entry(key).or_default().push(FusedQueryItem {
            slot_idx: idx,
            header,
            query,
            target_meta,
        });
    } else {
        deferred_non_fused.push((idx, header, query, search_root, target_meta));
    }
}

async fn execute_parsed_query(
    header: String,
    query: SearchQuery,
    base_cwd: PathBuf,
    budget: QueryBudget,
    ast_analyzer: Arc<dyn AstAnalyzer>,
    ast_caches: AstCaches,
    walk_cache: BatchWalkCache,
) -> ExecutedQuerySection {
    let search_root = match query.path.as_deref() {
        Some(p) => match resolve_search_path(p, &base_cwd) {
            Ok(path) => path,
            Err(msg) => return ExecutedQuerySection::err(header, &msg),
        },
        None => base_cwd.clone(),
    };

    let target_meta = match tokio::fs::metadata(&search_root).await {
        Ok(meta) => meta,
        Err(err) => {
            let message = format_metadata_error(query.path.as_deref(), &base_cwd, err.kind(), err);
            return ExecutedQuerySection::err(header, &message);
        }
    };

    execute_resolved_query(ResolvedQueryParams {
        header,
        query,
        search_root,
        target_meta,
        base_cwd,
        budget,
        ast_analyzer,
        ast_caches,
        walk_cache,
    })
    .await
}

async fn execute_resolved_query(p: ResolvedQueryParams) -> ExecutedQuerySection {
    let ResolvedQueryParams {
        header,
        query,
        search_root,
        target_meta,
        base_cwd,
        budget,
        ast_analyzer,
        ast_caches,
        walk_cache,
    } = p;
    match query.query_type {
        SearchQueryType::Git => {
            if !target_meta.is_dir() {
                let target_display = query
                    .path
                    .as_deref()
                    .unwrap_or_else(|| search_root.to_str().unwrap_or("<file>"));
                return ExecutedQuerySection::err(
                    header,
                    &format!(
                        "type: \"git\" requires 'path' to be a directory (got file '{target_display}'); pass a directory or omit 'path', and put '-- <file>' inside 'pattern' (e.g. \"log -n 5 -- {target_display}\")"
                    ),
                );
            }
            match run_git_query(&query, &search_root, &budget).await {
                Ok(out) => ExecutedQuerySection::ok(header, &out),
                Err(msg) => ExecutedQuerySection::err(header, &msg),
            }
        }
        SearchQueryType::Glob => {
            let is_file = target_meta.is_file();
            match tokio::task::spawn_blocking(move || {
                run_glob_query(
                    &query,
                    &search_root,
                    &base_cwd,
                    is_file,
                    &budget,
                    Some(&walk_cache),
                )
            })
            .await
            {
                Ok(Ok(out)) => ExecutedQuerySection::ok(header, &out),
                Ok(Err(msg)) => ExecutedQuerySection::err(header, &msg),
                Err(err) => {
                    ExecutedQuerySection::err(header, &format!("search task failed: {err}"))
                }
            }
        }
        SearchQueryType::Fuzzy => {
            match tokio::task::spawn_blocking(move || {
                FuzzyFileSearch {
                    pattern: &query.pattern,
                    path: query.path.as_deref(),
                    include_ignored: query.include_ignored,
                    max_depth: query.max_depth,
                    max_results: query.max_results,
                }
                .run_with_resolved(&FuzzyResolveOptions {
                    base_cwd: &base_cwd,
                    root: &search_root,
                    meta: &target_meta,
                    glob: query.glob.as_deref(),
                    file_type: query.file_type.as_deref(),
                    exclude_tests: query.exclude_tests,
                    max_line_chars: query.max_line_chars,
                    budget: &budget,
                })
            })
            .await
            {
                Ok(Ok(out)) => ExecutedQuerySection::ok(header, &out),
                Ok(Err(msg)) => ExecutedQuerySection::err(header, &msg),
                Err(err) => {
                    ExecutedQuerySection::err(header, &format!("search task failed: {err}"))
                }
            }
        }
        SearchQueryType::Text
        | SearchQueryType::Regex
        | SearchQueryType::Symbol
        | SearchQueryType::Ast => {
            let err_header = header.clone();
            match tokio::task::spawn_blocking(move || {
                let params = TextSearchParams {
                    query: &query,
                    search_root: &search_root,
                    base_cwd: &base_cwd,
                    target_meta: &target_meta,
                    budget: &budget,
                    ast_analyzer: ast_analyzer.as_ref(),
                    ast_caches: &ast_caches,
                };
                if query.query_type == SearchQueryType::Symbol {
                    return run_symbol_search(&params).map(|body| body.into_section(header));
                }
                if query.query_type == SearchQueryType::Ast {
                    return crate::scan::structural::search(&params, header);
                }
                let (res, ast_stats) = run_text_or_regex_search(&params)?;
                Ok::<ExecutedQuerySection, String>(finalize_text_or_regex_section(
                    &query,
                    header,
                    res,
                    ast_stats,
                    ast_analyzer.as_ref(),
                    &ast_caches,
                    budget.preview_budget,
                ))
            })
            .await
            {
                Ok(Ok(section)) => section,
                Ok(Err(msg)) => ExecutedQuerySection::err(err_header, &msg),
                Err(err) => {
                    ExecutedQuerySection::err(err_header, &format!("search task failed: {err}"))
                }
            }
        }
    }
}

type IndexedCandidate = (usize, String, SearchQuery, PathBuf, std::fs::Metadata);

fn execute_indexed_batch(
    candidates: Vec<IndexedCandidate>,
    base_cwd: &Path,
    budget: &QueryBudget,
    ast_analyzer: &dyn AstAnalyzer,
    ast_caches: &AstCaches,
    engine: &WorkspaceEngine,
) -> (Vec<(usize, ExecutedQuerySection)>, Vec<IndexedCandidate>) {
    // Resolve & pre-sync each unique `search_root` ONCE (eliminating 4-5x redundant
    // `canonicalize` syscalls per query in multi-query batches).
    struct ResolvedSearchRoot {
        repo: Arc<RepoHandle>,
        sub_prefix: String,
    }
    let mut repo_plan: HashMap<PathBuf, (Arc<RepoHandle>, Vec<SearchContentScope>)> =
        HashMap::new();
    let mut search_root_map: HashMap<PathBuf, Option<ResolvedSearchRoot>> = HashMap::new();

    for (_, _, query, search_root, _) in &candidates {
        if query_requires_cold_scan(query) {
            continue;
        }
        if search_root_map.contains_key(search_root) {
            continue;
        }
        let penetrates_ignored = if search_root != base_cwd {
            explicit_path_penetrates_ignored(search_root, base_cwd)
        } else {
            path_ignored_by_ancestor_gitignore(search_root, base_cwd)
        };
        if penetrates_ignored {
            search_root_map.insert(search_root.clone(), None);
            continue;
        }
        let repo_seed = effective_repo_seed(search_root, base_cwd);
        let tracked = engine.get_tracked_repo(repo_seed);
        let root_key = tracked.as_ref().map_or_else(
            || engine.resolve_tracked_root(repo_seed),
            |repo| repo.root().to_path_buf(),
        );
        let existing_no_symlinks = tracked.as_ref().is_some_and(|r| {
            let st = r.read_state();
            st.initialized && !st.has_symlinks
        });
        let Some(sub_prefix) =
            eligible_repo_sub_prefix_fast(&root_key, search_root, existing_no_symlinks)
        else {
            search_root_map.insert(search_root.clone(), None);
            continue;
        };
        let sub_prefix = if cfg!(windows) && existing_no_symlinks && !sub_prefix.is_empty() {
            let aligned = tracked.as_ref().and_then(|r| {
                let st = r.read_state();
                if st.initialized && !st.has_symlinks {
                    align_indexed_sub_prefix(&st, &sub_prefix)
                } else {
                    None
                }
            });
            match aligned {
                Some(exact) => exact,
                None => match eligible_repo_sub_prefix(&root_key, search_root) {
                    Some(canon) => canon,
                    None => {
                        search_root_map.insert(search_root.clone(), None);
                        continue;
                    }
                },
            }
        } else {
            sub_prefix
        };
        let repo = tracked.unwrap_or_else(|| engine.get_or_create_repo(repo_seed));
        // A concurrently changed repository boundary invalidates the prefix.
        let resolved = (repo.root() == root_key).then_some(ResolvedSearchRoot { repo, sub_prefix });
        search_root_map.insert(search_root.clone(), resolved);
    }

    // Directory and file type are conservative filters for every indexed text mode.
    // Glob/regex options still run through the normal scanner after content selection.
    for (_, _, query, search_root, _) in &candidates {
        let Some(Some(resolved)) = search_root_map.get(search_root) else {
            continue;
        };
        let (_, scopes) = repo_plan
            .entry(resolved.repo.root().to_path_buf())
            .or_insert_with(|| (Arc::clone(&resolved.repo), Vec::new()));
        if !matches!(
            query.query_type,
            SearchQueryType::Text | SearchQueryType::Regex
        ) {
            continue;
        }
        if scopes
            .iter()
            .any(|s| s.covers(&resolved.sub_prefix, query.file_type.as_deref()))
        {
            continue;
        }
        if let Ok(scope) = SearchContentScope::new(&resolved.sub_prefix, query.file_type.as_deref())
        {
            scopes.push(scope);
        } // Invalid types retain the query's original validation error.
    }
    if repo_plan.is_empty() {
        return (Vec::new(), candidates);
    }
    for (repo, scopes) in repo_plan.values() {
        if budget.is_cancelled() {
            let cancelled = candidates
                .into_iter()
                .map(|(idx, header, _, _, _)| {
                    (idx, ExecutedQuerySection::err(header, "Search cancelled."))
                })
                .collect();
            return (cancelled, Vec::new());
        }
        repo.sync_search_scopes(scopes);
    }

    let mut completed: Vec<(usize, ExecutedQuerySection)> = Vec::new();
    let mut fallbacks: Vec<IndexedCandidate> = Vec::new();
    let remaining_candidates = candidates;

    enum IndexedOutcome {
        Done(usize, Box<ExecutedQuerySection>),
        Fallback(Box<IndexedCandidate>),
    }

    let run_one =
        |(idx, header, query, search_root, target_meta): IndexedCandidate| -> IndexedOutcome {
            if budget.is_cancelled() {
                return IndexedOutcome::Done(
                    idx,
                    Box::new(ExecutedQuerySection::err(header, "Search cancelled.")),
                );
            }
            let resolved = (!query_requires_cold_scan(&query))
                .then(|| search_root_map.get(&search_root).and_then(|o| o.as_ref()))
                .flatten();
            let Some(resolved) = resolved else {
                return IndexedOutcome::Fallback(Box::new((
                    idx,
                    header,
                    query,
                    search_root,
                    target_meta,
                )));
            };
            let pre_repo = Some(&resolved.repo);
            let pre_sub = Some(resolved.sub_prefix.as_str());
            let done = match query.query_type {
                SearchQueryType::Glob => try_run_indexed_glob(
                    &query,
                    &search_root,
                    base_cwd,
                    budget,
                    engine,
                    pre_repo,
                    pre_sub,
                )
                .map(|res| match res {
                    Ok(out) => ExecutedQuerySection::ok(header.clone(), &out),
                    Err(msg) => ExecutedQuerySection::err(header.clone(), &msg),
                }),
                SearchQueryType::Fuzzy => try_run_indexed_fuzzy(
                    &query,
                    &search_root,
                    base_cwd,
                    budget,
                    engine,
                    pre_repo,
                    pre_sub,
                )
                .map(|res| match res {
                    Ok(out) => ExecutedQuerySection::ok(header.clone(), &out),
                    Err(msg) => ExecutedQuerySection::err(header.clone(), &msg),
                }),
                SearchQueryType::Text | SearchQueryType::Regex | SearchQueryType::Symbol => {
                    let params = IndexedTextSearchParams {
                        query: &query,
                        search_root: &search_root,
                        base_cwd,
                        budget,
                        ast_analyzer,
                        ast_caches,
                        engine,
                        pre_synced_repo: pre_repo,
                        pre_sub_prefix: pre_sub,
                    };
                    if query.query_type == SearchQueryType::Symbol {
                        try_run_indexed_symbol(&params).map(|result| match result {
                            Ok(body) => body.into_section(header.clone()),
                            Err(message) => ExecutedQuerySection::err(header.clone(), &message),
                        })
                    } else {
                        try_run_indexed_text_or_regex(&params).map(|res| match res {
                            Ok((search_res, ast_stats)) => finalize_text_or_regex_section(
                                &query,
                                header.clone(),
                                search_res,
                                ast_stats,
                                ast_analyzer,
                                ast_caches,
                                budget.preview_budget,
                            ),
                            Err(msg) => ExecutedQuerySection::err(header.clone(), &msg),
                        })
                    }
                }
                SearchQueryType::Git | SearchQueryType::Ast => None,
            };
            match done {
                Some(sec) => IndexedOutcome::Done(idx, Box::new(sec)),
                None => IndexedOutcome::Fallback(Box::new((
                    idx,
                    header,
                    query,
                    search_root,
                    target_meta,
                ))),
            }
        };

    let results: Vec<IndexedOutcome> = if remaining_candidates.len() >= 2 {
        remaining_candidates.into_par_iter().map(run_one).collect()
    } else {
        remaining_candidates.into_iter().map(run_one).collect()
    };

    for r in results {
        match r {
            IndexedOutcome::Done(idx, sec) => completed.push((idx, *sec)),
            IndexedOutcome::Fallback(fb) => fallbacks.push(*fb),
        }
    }
    (completed, fallbacks)
}

async fn run_prepared_queries(
    prepared: Vec<PreparedQuery>,
    base_cwd: &Path,
    max_chars: usize,
    config: ToolRuntimeConfig,
    ast_analyzer: Arc<dyn AstAnalyzer>,
    cancel: Option<CancellationToken>,
) -> ToolOutput {
    let work_token = match cancel {
        Some(parent) => parent.child_token(),
        None => CancellationToken::new(),
    };
    let _cancel_guard = CancelOnDrop(work_token.clone());
    if work_token.is_cancelled() {
        return ToolOutput::err("Search cancelled.");
    }
    let checked_cwd = match base_cwd.to_str() {
        Some(raw_cwd) => match resolve_search_path(raw_cwd, Path::new(".")) {
            Ok(path) => path,
            Err(err) => return ToolOutput::err(err),
        },
        None => base_cwd.to_path_buf(),
    };
    let validated_cwd = match validate_existing_dir(&checked_cwd, "cwd") {
        Ok(dir) => dir,
        Err(err) => return ToolOutput::err(err),
    };
    let inline_max_bytes = config.inline_max_bytes.max(1);
    let mut budget = QueryBudget::from_timeout_secs(config.call_timeout_secs)
        .with_cancel(Some(work_token.clone()));
    budget.preview_budget = TextCost {
        chars: max_chars,
        bytes: inline_max_bytes,
    };
    let workspace_engine = config.workspace_engine;
    let ast_caches = AstCaches::with_workspace_engine(workspace_engine);
    let walk_cache = BatchWalkCache::new();
    let total_slots = prepared.len();

    let mut executed: Vec<Option<ExecutedQuerySection>> = vec![None; total_slots];
    let mut single_tasks: Vec<(usize, tokio::task::JoinHandle<ExecutedQuerySection>)> = Vec::new();
    let mut fused_groups: HashMap<FusedGroupKey, Vec<FusedQueryItem>> = HashMap::new();
    let mut deferred_non_fused: Vec<IndexedCandidate> = Vec::new();
    let mut indexed_candidates: Vec<IndexedCandidate> = Vec::new();
    let mut meta_cache: HashMap<PathBuf, Result<std::fs::Metadata, (std::io::ErrorKind, String)>> =
        HashMap::new();

    for (idx, item) in prepared.into_iter().enumerate() {
        match item {
            PreparedQuery::Failed { header, error } => {
                executed[idx] = Some(ExecutedQuerySection::err(header, &error));
            }
            PreparedQuery::Ready { mut header, query } => {
                if matches!(
                    query.query_type,
                    SearchQueryType::Symbol | SearchQueryType::Ast
                ) {
                    header.push_str(" [static]");
                } else if !matches!(
                    query.query_type,
                    SearchQueryType::Text | SearchQueryType::Regex
                ) {
                    header.push_str(" [lexical]");
                }
                let search_root = match query.path.as_deref() {
                    Some(p) => match resolve_search_path(p, &validated_cwd) {
                        Ok(path) => path,
                        Err(msg) => {
                            executed[idx] = Some(ExecutedQuerySection::err(header, &msg));
                            continue;
                        }
                    },
                    None => validated_cwd.clone(),
                };
                if total_slots == 1 && workspace_engine.is_none() {
                    single_tasks.push((
                        idx,
                        tokio::spawn(execute_parsed_query(
                            header,
                            query,
                            validated_cwd.clone(),
                            budget.clone(),
                            Arc::clone(&ast_analyzer),
                            ast_caches.clone(),
                            walk_cache.clone(),
                        )),
                    ));
                    continue;
                }

                let meta_res = match meta_cache.get(&search_root) {
                    Some(Ok(m)) => Ok(m.clone()),
                    Some(Err((kind, detail))) => Err((*kind, detail.clone())),
                    None => match tokio::fs::metadata(&search_root).await {
                        Ok(m) => {
                            meta_cache.insert(search_root.clone(), Ok(m.clone()));
                            Ok(m)
                        }
                        Err(err) => {
                            let err_info = (err.kind(), err.to_string());
                            meta_cache.insert(search_root.clone(), Err(err_info.clone()));
                            Err(err_info)
                        }
                    },
                };

                let target_meta = match meta_res {
                    Ok(meta) => meta,
                    Err((kind, detail)) => {
                        let message = format_metadata_error(
                            query.path.as_deref(),
                            &validated_cwd,
                            kind,
                            &detail,
                        );
                        executed[idx] = Some(ExecutedQuerySection::err(header, &message));
                        continue;
                    }
                };

                let maybe_indexed = workspace_engine.is_some()
                    && target_meta.is_dir()
                    && !query_requires_cold_scan(&query);

                let cand = (idx, header, query, search_root, target_meta);
                if maybe_indexed {
                    indexed_candidates.push(cand);
                } else {
                    push_fused_or_deferred(cand, &mut fused_groups, &mut deferred_non_fused);
                }
            }
        }
    }

    if !indexed_candidates.is_empty()
        && let Some(engine) = workspace_engine
    {
        let base_cwd_owned = validated_cwd.clone();
        let ast_owned = Arc::clone(&ast_analyzer);
        let caches_owned = ast_caches.clone();
        let budget_owned = budget.clone();
        let (done_list, fallbacks) = spawn_rayon(move || {
            execute_indexed_batch(
                indexed_candidates,
                &base_cwd_owned,
                &budget_owned,
                ast_owned.as_ref(),
                &caches_owned,
                engine,
            )
        })
        .await
        .unwrap_or_default();
        if work_token.is_cancelled() {
            return ToolOutput::err("Search cancelled.");
        }

        for (idx, section) in done_list {
            executed[idx] = Some(section);
        }
        for cand in fallbacks {
            push_fused_or_deferred(cand, &mut fused_groups, &mut deferred_non_fused);
        }
    }

    let spawn_single = |cand: IndexedCandidate| {
        let (idx, header, query, search_root, target_meta) = cand;
        (
            idx,
            tokio::spawn(execute_resolved_query(ResolvedQueryParams {
                header,
                query,
                search_root,
                target_meta,
                base_cwd: validated_cwd.clone(),
                budget: budget.clone(),
                ast_analyzer: Arc::clone(&ast_analyzer),
                ast_caches: ast_caches.clone(),
                walk_cache: walk_cache.clone(),
            })),
        )
    };

    let mut fused_tasks: Vec<tokio::task::JoinHandle<Vec<(usize, ExecutedQuerySection)>>> =
        Vec::new();
    for (group_key, mut group_items) in fused_groups {
        if group_items.len() >= 2 {
            walk_cache.pre_register(SharedWalkKey {
                search_root: group_key.search_root.clone(),
                base_cwd: validated_cwd.clone(),
                explicit_path: group_key.explicit_path,
                include_ignored: group_key.include_ignored,
                include_hidden: group_key.include_ignored,
                max_depth: group_key.max_depth,
                kind: GlobKind::File,
            });
            let base_cwd_owned = validated_cwd.clone();
            let ast_owned = Arc::clone(&ast_analyzer);
            let caches_owned = ast_caches.clone();
            let walk_owned = walk_cache.clone();
            let budget_owned = budget.clone();
            fused_tasks.push(tokio::task::spawn_blocking(move || {
                run_fused_text_group(
                    group_key,
                    group_items,
                    &base_cwd_owned,
                    &budget_owned,
                    ast_owned.as_ref(),
                    &caches_owned,
                    &walk_owned,
                )
            }));
        } else if let Some(item) = group_items.pop() {
            single_tasks.push(spawn_single((
                item.slot_idx,
                item.header,
                item.query,
                group_key.search_root,
                item.target_meta,
            )));
        }
    }

    // Pre-register shared disk walks when `>= 2` cold directory `glob` queries share the same
    // walk parameters so they perform ONE directory traversal instead of Q full walks.
    let mut glob_walk_counts: HashMap<SharedWalkKey, usize> = HashMap::new();
    for (_, _, query, search_root, target_meta) in &deferred_non_fused {
        if query.query_type == SearchQueryType::Glob && target_meta.is_dir() {
            let trimmed = query.pattern.trim();
            let pattern = if trimmed.is_empty() { "**/*" } else { trimmed };
            if let Ok(Some(pf)) =
                parse_glob_filter_for_kind(Some(pattern), query.case_sensitive, query.kind)
                && let Ok(ef) = parse_glob_filter_for_kind(
                    query.glob.as_deref(),
                    query.case_sensitive,
                    query.kind,
                )
                && let Some(key) = shared_walk_key_for_glob(
                    query,
                    search_root,
                    &validated_cwd,
                    &[Some(&pf), ef.as_ref()],
                )
            {
                *glob_walk_counts.entry(key).or_insert(0) += 1;
            }
        }
    }
    for (key, count) in glob_walk_counts {
        if count >= 2 {
            walk_cache.pre_register(key);
        }
    }

    for cand in deferred_non_fused {
        single_tasks.push(spawn_single(cand));
    }

    if work_token.is_cancelled() {
        for task in &fused_tasks {
            task.abort();
        }
        for (_, handle) in &single_tasks {
            handle.abort();
        }
        return ToolOutput::err("Search cancelled.");
    }

    for task in fused_tasks {
        if let Ok(sections) = task.await {
            for (idx, section) in sections {
                executed[idx] = Some(section);
            }
        }
    }

    for (idx, handle) in single_tasks {
        match handle.await {
            Ok(section) => executed[idx] = Some(section),
            Err(err) => {
                executed[idx] = Some(ExecutedQuerySection::err(
                    format!("## Query {} [unknown]", idx + 1),
                    &format!("query task panicked: {err}"),
                ));
            }
        }
    }

    if work_token.is_cancelled() {
        return ToolOutput::err("Search cancelled.");
    }

    let final_executed: Vec<ExecutedQuerySection> = executed
        .into_iter()
        .enumerate()
        .map(|(idx, opt)| {
            opt.unwrap_or_else(|| {
                ExecutedQuerySection::err(
                    format!("## Query {} [unknown]", idx + 1),
                    "query task panicked",
                )
            })
        })
        .collect();

    let result_page = final_executed
        .first()
        .and_then(|section| section.result_page.clone());
    let (text, all_failed, was_truncated) =
        format_batch_search_output_with_status(&final_executed, max_chars, inline_max_bytes);
    let metadata = result_page.unwrap_or_else(|| {
        agyrs_core::continuation::end(
            !was_truncated
                && !final_executed
                    .iter()
                    .any(|section| section.is_error || section.header.ends_with(" [partial]")),
        )
    });
    let wire_overflow = config.spill_enabled
        && agyrs_core::spill::exceeds_wire_budget(
            &text,
            inline_max_bytes.saturating_sub(agyrs_core::continuation::overhead(&metadata)),
        );
    if !all_failed && config.spill_enabled && (was_truncated || wire_overflow) {
        let spill_chars = config.spill_max_chars.max(1);
        let spill_bytes = spill_chars.saturating_mul(4).max(inline_max_bytes);
        let (full_text, _, _) =
            format_batch_search_output_with_status(&final_executed, spill_chars, spill_bytes);
        if (full_text != text || wire_overflow)
            && let Some(spilled) =
                agyrs_core::spill::spill_large_output("batch_search", &validated_cwd, &full_text)
        {
            let next_results =
                metadata["cursor"].is_object() && full_text.starts_with(&final_executed[0].text);
            let limit = if next_results {
                inline_max_bytes.saturating_sub(agyrs_core::continuation::overhead(&metadata))
            } else {
                inline_max_bytes
            };
            let mut output = spilled.paged_output(&full_text, limit, |limit| {
                agyrs_core::spill::pack_spilled_output(
                    max_chars,
                    limit,
                    &spilled,
                    |chars, bytes| {
                        format_batch_search_output_with_status(&final_executed, chars, bytes).0
                    },
                )
            });
            if next_results && let Some(page) = &mut output.structured_content {
                page["next_results"] = metadata;
            }
            return output;
        }
    }
    if all_failed {
        ToolOutput::err(text)
    } else {
        let clipped = metadata["cursor"].is_object() && !text.starts_with(&final_executed[0].text);
        ToolOutput {
            text,
            is_error: false,
            structured_content: Some(if wire_overflow || clipped {
                agyrs_core::continuation::end(false)
            } else {
                metadata
            }),
        }
    }
}

fn resolve_search_max_chars(
    inline_max_bytes: usize,
    explicit: Option<usize>,
    raw_value: Option<&Value>,
) -> usize {
    let cap = inline_max_bytes.max(1);
    let (min_max_chars, default_max_chars) = agyrs_core::limits::compute_default_max_chars(
        cap,
        agyrs_core::limits::DEFAULT_SEARCH_MIN_MAX_CHARS,
    );
    match explicit {
        Some(v) => v.clamp(min_max_chars, cap),
        None => parse_clamped_usize(raw_value, min_max_chars, cap, default_max_chars),
    }
}

#[cfg(test)]
pub(crate) async fn run_batch_search_request(
    request: crate::parse::BatchSearchRequest,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    ast_analyzer: Arc<dyn AstAnalyzer>,
) -> ToolOutput {
    if request.queries.is_empty() {
        return ToolOutput::err(with_validation_example(
            "Error: 'queries' must be a non-empty array of search queries.",
            EXAMPLE_BATCH_SEARCH,
        ));
    }
    if request.queries.len() > crate::parse::MAX_QUERIES_PER_CALL {
        return ToolOutput::err(format!(
            "Error: 'queries' supports at most {} queries per call.",
            crate::parse::MAX_QUERIES_PER_CALL
        ));
    }
    let max_chars = resolve_search_max_chars(config.inline_max_bytes, request.max_chars, None);
    let prepared: Vec<PreparedQuery> = request
        .queries
        .into_iter()
        .enumerate()
        .map(|(idx, query)| {
            let header = crate::parse::format_parsed_query_header(idx, &query);
            match crate::parse::validate_and_normalize_query(query) {
                Ok(valid) => PreparedQuery::Ready {
                    header,
                    query: valid,
                },
                Err(error) => PreparedQuery::Failed { header, error },
            }
        })
        .collect();
    run_prepared_queries(prepared, base_cwd, max_chars, config, ast_analyzer, None).await
}

pub async fn run_batch_search(
    args: Value,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    ast_analyzer: Arc<dyn AstAnalyzer>,
) -> ToolOutput {
    run_batch_search_with_cancel(args, base_cwd, config, ast_analyzer, None).await
}

pub async fn run_batch_search_with_cancel(
    args: Value,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    ast_analyzer: Arc<dyn AstAnalyzer>,
    cancel: Option<CancellationToken>,
) -> ToolOutput {
    let Value::Object(args_obj) = args else {
        return ToolOutput::err(with_validation_example(
            "Error: 'queries' must be a non-empty array of search queries.",
            EXAMPLE_BATCH_SEARCH,
        ));
    };
    let unknown = collect_unknown_key_errors(
        &args_obj,
        TOP_LEVEL_KEYS,
        HOST_TOP_LEVEL_EXTRA_KEYS,
        &[],
        "",
    );
    if !unknown.is_empty() {
        return ToolOutput::err(format_unknown_keys_error("batch_search", &unknown));
    }
    if let Err(msg) = parse_strict_optional_usize(args_obj.get("max_chars"), "max_chars") {
        return ToolOutput::err(msg);
    }
    let raw_queries = match parse_batch_queries(args_obj.get("queries")) {
        Ok(q) => q,
        Err(msg) => return ToolOutput::err(msg),
    };
    let max_chars =
        resolve_search_max_chars(config.inline_max_bytes, None, args_obj.get("max_chars"));
    let single = raw_queries.len() == 1;
    if !single
        && ["result_offset", "expected_rev"]
            .iter()
            .any(|key| args_obj.get(*key).is_some_and(|value| !value.is_null()))
    {
        return ToolOutput::err("Error: search continuation requires exactly one query.");
    }
    let prepared: Vec<PreparedQuery> = raw_queries
        .into_iter()
        .enumerate()
        .map(|(idx, raw)| {
            let header = format_query_header(idx, &raw);
            let parsed = parse_single_query(&raw).and_then(|mut query| {
                if single {
                    crate::parse::paging::ResultPage::prepare(
                        &mut query,
                        raw,
                        &args_obj,
                        base_cwd,
                        config.inline_max_bytes,
                    )?;
                }
                Ok(query)
            });
            match parsed {
                Ok(query) => PreparedQuery::Ready { header, query },
                Err(error) => PreparedQuery::Failed { header, error },
            }
        })
        .collect();
    run_prepared_queries(prepared, base_cwd, max_chars, config, ast_analyzer, cancel).await
}
