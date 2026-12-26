//! Capture paths, postings and immutable text under one repository read guard.
//! Perform syntax validation, matching and rendering only after releasing it.
use super::{Scope, Sections, Snapshot, Target, run_group, take_groups};
use crate::ast::AstCaches;
use crate::parse::types::{
    IndexedCandidate, MAX_MAX_DEPTH, MAX_QUERIES_PER_CALL, QueryBudget, ResolvedSearchRoot,
    SearchQuery, SearchQueryType, abs_posix_display, relative_prefix_with_index,
};
use crate::scan::discover::{
    DIR_DISCOVERY_MAX_FILES, TargetFile, TextFileMatch, classify_text_file, map_walked_display_path,
};
use crate::scan::glob_filter::parse_glob_filter;
use crate::scan::indexed::{IndexedTextSearchParams, query_requires_cold_scan};
use crate::scan::indexed_glob::{
    align_indexed_sub_prefix, has_blind_spot_scope_mismatch, resolve_indexed_repo,
    strip_sub_prefix, within_max_depth,
};
use crate::scan::matcher::FileTypeMatcher;
use agyrs_core::AstAnalyzer;
use agyrs_core::encoding::RequestedEncoding;
use agyrs_core::lang::detect_file_lang;
use agyrs_core::structural::{MAX_PATTERN_BYTES, structural_language};
use agyrs_core::workspace::{IndexedDecodeKind, IndexedFile, TrigramQueryResult, WorkspaceEngine};
use rayon::prelude::*;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(crate) fn content_type(query: &SearchQuery) -> Option<&str> {
    let (_, kind) = structural_language(query.language.as_deref()?).ok()?;
    Some(query.file_type.as_deref().unwrap_or(kind))
}

pub(crate) fn requires_cold_scan(query: &SearchQuery) -> bool {
    if query.query_type != SearchQueryType::Ast {
        return query_requires_cold_scan(query);
    }
    if query.pattern.len() > MAX_PATTERN_BYTES
        || query.pattern.trim().is_empty()
        || query.pattern.contains('\0')
        || content_type(query).is_none()
    {
        return true;
    }
    // Reuse the text preflight for encoding, ignored directories and hidden globs.
    let mut preflight = query.clone();
    preflight.query_type = SearchQueryType::Text;
    query_requires_cold_scan(&preflight)
}

fn strict_snapshot(
    file: &IndexedFile,
    encoding: RequestedEncoding,
    candidates: u32,
) -> Option<Snapshot> {
    let text = file.text.as_ref()?;
    // The RAM loader can recover lossily, whereas AST queries require strict
    // decoding. Replay the original disk path for any ambiguous snapshot.
    match (file.decode_kind, encoding) {
        (IndexedDecodeKind::Utf8, RequestedEncoding::Auto | RequestedEncoding::Utf8)
        | (
            IndexedDecodeKind::Utf16Bom | IndexedDecodeKind::Utf16Bomless,
            RequestedEncoding::Auto,
        ) => {}
        (IndexedDecodeKind::NonUtf8Auto, RequestedEncoding::Auto)
            if !text.contains(char::REPLACEMENT_CHARACTER) => {}
        _ => return None,
    }
    Some(Snapshot {
        text: Arc::clone(text),
        fingerprint: file.fingerprint,
        stamp: file.stamp,
        stamp_stable_at_read: file.stamp_stable_at_read,
        candidates,
    })
}

fn snapshot(params: &IndexedTextSearchParams<'_>, literals: &[Option<&str>]) -> Option<Scope> {
    let query = params.query;
    let (language, _) = structural_language(query.language.as_deref()?).ok()?;
    let type_matcher = FileTypeMatcher::build(query.file_type.as_deref()).ok()?;
    let glob = parse_glob_filter(query.glob.as_deref(), false).ok()?;
    let (repo, sub) = resolve_indexed_repo(
        query,
        params.search_root,
        params.base_cwd,
        &[glob.as_ref()],
        params.engine,
        params
            .pre_synced_repo
            .map(|repo| (repo, params.pre_sub_prefix)),
        true,
    )?;
    repo.recheck_catalog_membership();
    let state = repo.read_state();
    let sub = align_indexed_sub_prefix(&state, &sub)?;
    if state.content_partial
        || !state.covers_search_content(&sub, content_type(query))
        || state.dirs.len() > params.budget.walk_max_dirs
        || has_blind_spot_scope_mismatch(&state, &sub, query, &[glob.as_ref()])
    {
        return None;
    }
    let index = state.trigrams.as_ref()?;
    // Catalog depth is measured from the repository root, but the disk walker
    // counts from the query root. A directory at the cutoff can hide children.
    if !sub.is_empty() {
        let depth = sub.split('/').count();
        if depth >= MAX_MAX_DEPTH
            || (depth + query.max_depth.unwrap_or(MAX_MAX_DEPTH) > MAX_MAX_DEPTH
                && state.dirs.iter().any(|dir| {
                    strip_sub_prefix(&dir.rel_posix, &sub).is_some()
                        && dir.rel_posix.split('/').count() >= MAX_MAX_DEPTH
                }))
        {
            return None;
        }
    }
    // Postings cover raw decoded text. A normalized newline may straddle a
    // CRLF pair, so query only a mandatory single-line fragment.
    const {
        assert!(MAX_QUERIES_PER_CALL <= u32::BITS as usize);
    }
    if literals.len() > MAX_QUERIES_PER_CALL {
        return None;
    }
    let mut postings = Vec::with_capacity(literals.len());
    for &literal in literals {
        if params.budget.is_cancelled() || params.budget.is_expired() {
            return None;
        }
        postings.push(
            literal
                .and_then(|token| token.split('\n').max_by_key(|s| s.len()))
                .map_or(TrigramQueryResult::All, |s| index.query_literal(s, true)),
        );
    }
    let prefix = relative_prefix_with_index(params.base_cwd, params.search_root, Some(&sub));
    let display = prefix.as_deref().filter(|p| !p.is_empty());
    let mut partial = state.unreachable_dirs > 0 || state.skipped_errors > 0;
    let mut targets = Vec::new();
    let mut discovered = 0;
    for &idx in &state.lex_order_indices {
        if params.budget.is_cancelled() || params.budget.is_expired() {
            partial = true;
            break;
        }
        let file = &state.files[idx];
        let Some(relative) = strip_sub_prefix(&file.rel_posix, &sub) else {
            continue;
        };
        if !within_max_depth(relative, query.max_depth)
            || classify_text_file(
                query,
                &type_matcher,
                glob.as_ref(),
                display,
                relative,
                false,
            ) != TextFileMatch::Included
        {
            continue;
        }
        // The disk walker caps discovery before the AST extension check.
        discovered += 1;
        if discovered > DIR_DISCOVERY_MAX_FILES {
            return None;
        }
        if detect_file_lang(&file.abs_path) != Some(language) {
            continue;
        }
        let mut candidates = 0;
        for (slot, posting) in postings.iter().enumerate() {
            let include = match posting {
                TrigramQueryResult::All => true,
                TrigramQueryResult::Candidates(ids) => ids.binary_search(&file.id).is_ok(),
            };
            if include {
                candidates |= 1 << slot;
            }
        }
        let snapshot = strict_snapshot(file, query.encoding, candidates);
        let (rel, abs) = map_walked_display_path(params.search_root, prefix.as_deref(), relative);
        targets.push(Target {
            file: TargetFile { rel, abs },
            snapshot,
        });
    }
    drop(state);
    let external_base = prefix
        .is_none()
        .then(|| abs_posix_display(params.search_root));
    Some(Scope {
        targets,
        external_base,
        partial,
        single: false,
    })
}

fn try_indexed(
    params: &IndexedTextSearchParams<'_>,
    group: &[IndexedCandidate],
) -> Option<Sections> {
    run_group(group, params.ast_analyzer, params.budget, |_, literals| {
        snapshot(params, literals).map(Ok)
    })
}

/// Queries over the same targets share one live version probe, one strict
/// read on fallback and one parse. Each keeps its own cursor and output limits.
pub(crate) fn run_groups(
    candidates: &mut Vec<IndexedCandidate>,
    base_cwd: &Path,
    budget: &QueryBudget,
    ast_analyzer: &dyn AstAnalyzer,
    ast_caches: &AstCaches,
    engine: &WorkspaceEngine,
    roots: &HashMap<PathBuf, Option<ResolvedSearchRoot>>,
) -> Sections {
    let groups = take_groups(candidates, true);
    let results: Vec<_> = groups
        .par_iter()
        .map(|group| {
            let (_, _, query, search_root, _) = &group[0];
            let resolved = roots.get(search_root)?.as_ref()?;
            try_indexed(
                &IndexedTextSearchParams {
                    query,
                    search_root,
                    base_cwd,
                    budget,
                    ast_analyzer,
                    ast_caches,
                    engine,
                    pre_synced_repo: Some(&resolved.repo),
                    pre_sub_prefix: Some(&resolved.sub_prefix),
                    shared_revs: None,
                },
                group,
            )
        })
        .collect();
    let mut completed = Vec::new();
    for (group, result) in groups.into_iter().zip(results) {
        match result {
            Some(sections) => completed.extend(sections),
            None => candidates.extend(group),
        }
    }
    completed
}

#[cfg(test)]
#[path = "indexed_tests.rs"]
mod tests;
