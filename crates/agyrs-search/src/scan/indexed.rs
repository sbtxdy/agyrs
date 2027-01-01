//! Trigram-pruned in-memory `text`, `regex`, and `glob` search backed by `WorkspaceEngine`.
//!
//! Strictly conservative: any query using options outside the default workspace snapshot
//! (`include_ignored`, hidden/unignored-dir globs, non-UTF-8 explicit encodings, symlinked
//! scopes, or repos exceeding the 512 MiB default content ceiling (overridable via
//! `AGYRS_MAX_ENGINE_BYTES`, `content_partial`) / 100_000-file engine cap (`catalog_truncated`))
//! returns `None` and transparently falls back to the parallel disk scanner with zero
//! behavioral change.

use super::accumulator::ScanStats;
use super::discover::{TargetFile, TextFileMatch, classify_text_file, map_walked_display_path};
use super::engine::{
    CONTENT_OMITTED_PROBE_MAX_FILES, CONTENT_OMITTED_PROBE_TIMEOUT_MS, FileScanOutcome,
    MatchedFileOutcome, QueryAccumulator, SCAN_BATCH_SIZE, ScanContext, scan_decoded_content,
    with_pooled_searcher,
};
use super::glob_filter::{
    build_bare_dir_glob_hint, build_glob_path_mismatch_hint, parse_glob_filter,
};
pub(crate) use super::indexed_fuzzy::try_run_indexed_fuzzy;
use super::indexed_glob::{
    align_indexed_sub_prefix, has_blind_spot_scope_mismatch, resolve_indexed_repo,
    strip_sub_prefix, within_max_depth,
};
pub(crate) use super::indexed_glob::{
    effective_repo_seed, eligible_repo_sub_prefix, eligible_repo_sub_prefix_fast,
    query_requires_cold_scan, try_run_indexed_glob,
};
use super::matcher::{FileTypeMatcher, compile_matcher};
use crate::ast::AstSourceVersion;
use crate::ast::ast_filter::{AstBatchFilter, AstCaches};
use crate::decode::SearchBom;
use crate::parse::types::{
    OutputMode, QueryBudget, SearchQuery, SearchQueryType, SkipTracker, SortBy, TextSearchResult,
    abs_posix_display, relative_prefix_with_index,
};
use agyrs_core::AstAnalyzer;
use agyrs_core::encoding::RequestedEncoding;
use agyrs_core::workspace::{
    FileChangeStamp, FileFingerprint, IndexedDecodeKind, RepoHandle, RepoState, TrigramQueryResult,
    WorkspaceEngine,
};
use grep_matcher::Matcher;
use parking_lot::Mutex;
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

type SharedRevEntry = (Arc<str>, Arc<OnceLock<String>>);

/// Shares normalized `source_rev` computations across concurrent paged queries
/// inside one indexed batch while keeping each referenced `Arc<str>` alive.
#[derive(Default)]
pub(crate) struct SharedIndexedRevs {
    entries: Mutex<HashMap<usize, SharedRevEntry>>,
}

impl SharedIndexedRevs {
    fn cell_for(&self, text: &Arc<str>) -> Arc<OnceLock<String>> {
        let key = Arc::as_ptr(text) as *const u8 as usize;
        let mut guard = self.entries.lock();
        if let Some((kept, cell)) = guard.get(&key)
            && Arc::ptr_eq(kept, text)
        {
            return Arc::clone(cell);
        }
        let cell = Arc::new(OnceLock::new());
        guard.insert(key, (Arc::clone(text), Arc::clone(&cell)));
        cell
    }
}

struct CandidateTarget {
    decode_kind: IndexedDecodeKind,
    fingerprint: FileFingerprint,
    stamp: FileChangeStamp,
    text: Option<Arc<str>>,
    rel_sub: String,
}

fn use_parallel_text_scan(
    total_targets: usize,
    chunk: &[CandidateTarget],
    query: &SearchQuery,
) -> bool {
    if total_targets >= 16 {
        return true;
    }
    // File listings can stop at the first match in each file, regardless of its size.
    if total_targets < 2 || query.output_mode == OutputMode::FilesWithMatches {
        return false;
    }

    // Below 16 all targets fit in this chunk. Cap each file at half the threshold:
    // one large file plus tiny siblings has too little work to share across workers.
    const MIN_PAR_BYTES: usize = 8 * 1024 * 1024;
    chunk
        .iter()
        .filter(|c| {
            query.encoding != RequestedEncoding::Utf8
                || !matches!(
                    c.decode_kind,
                    IndexedDecodeKind::NonUtf8Auto | IndexedDecodeKind::Utf16Bomless
                )
        })
        .filter_map(|c| c.text.as_deref())
        .map(|text| text.len().min(MIN_PAR_BYTES / 2))
        .sum::<usize>()
        >= MIN_PAR_BYTES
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
    pub(crate) shared_revs: Option<&'a SharedIndexedRevs>,
}

type IndexedTextResult = (TextSearchResult, ScanStats, AstCaches);

enum IndexedFailure {
    Fallback,
    Changed,
    Error(String),
}

/// Attempts to execute a directory `text` / `regex` query from the live trigram-indexed RAM store.
pub(crate) fn try_run_indexed_text_or_regex(
    p: &IndexedTextSearchParams<'_>,
) -> Option<Result<IndexedTextResult, String>> {
    // Retry only a torn snapshot, once, using the original deadline and cancellation token.
    let mut result = search_indexed_snapshot(p, false);
    if matches!(result, Err(IndexedFailure::Changed)) && !p.budget.is_expired() {
        result = search_indexed_snapshot(p, true);
    }
    match result {
        Ok(result) => Some(Ok(result)),
        Err(IndexedFailure::Error(message)) => Some(Err(message)),
        Err(IndexedFailure::Changed | IndexedFailure::Fallback) => None,
    }
}

fn search_indexed_snapshot(
    p: &IndexedTextSearchParams<'_>,
    retry: bool,
) -> Result<IndexedTextResult, IndexedFailure> {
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
        shared_revs,
    } = *p;
    if budget.is_cancelled() {
        return Err(IndexedFailure::Error("Search cancelled.".into()));
    }
    if !matches!(
        query.encoding,
        RequestedEncoding::Auto | RequestedEncoding::Utf8
    ) {
        return Err(IndexedFailure::Fallback);
    }

    let type_matcher =
        FileTypeMatcher::build(query.file_type.as_deref()).map_err(IndexedFailure::Error)?;
    let glob_filter =
        parse_glob_filter(query.glob.as_deref(), false).map_err(IndexedFailure::Error)?;
    let compiled = compile_matcher(query).map_err(IndexedFailure::Error)?;
    let (repo, sub_prefix) = resolve_indexed_repo(
        query,
        search_root,
        base_cwd,
        &[glob_filter.as_ref()],
        engine,
        pre_synced_repo.map(|r| (r, pre_sub_prefix)),
        true,
    )
    .ok_or(IndexedFailure::Fallback)?;
    let read_token = engine.ast_cache().read_token();
    let state = repo.read_state();
    let sub_prefix =
        align_indexed_sub_prefix(&state, &sub_prefix).ok_or(IndexedFailure::Fallback)?;
    if !state.covers_search_content(&sub_prefix, query.file_type.as_deref())
        || state.content_partial
        || has_blind_spot_scope_mismatch(&state, &sub_prefix, query, &[glob_filter.as_ref()])
    {
        return Err(IndexedFailure::Fallback);
    }
    let trigrams = state.trigrams.as_ref().ok_or(IndexedFailure::Fallback)?;

    let rel_prefix = relative_prefix_with_index(base_cwd, search_root, Some(&sub_prefix));
    let external_base = rel_prefix.is_none().then(|| abs_posix_display(search_root));
    let rel_prefix_non_empty = rel_prefix.as_deref().filter(|p| !p.is_empty());

    let tri_res = match query.query_type {
        SearchQueryType::Text => trigrams.query_literal(&query.pattern, query.case_sensitive),
        SearchQueryType::Regex => trigrams.query_regex(&query.pattern, query.case_sensitive),
        _ => return Err(IndexedFailure::Fallback),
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
        return Ok((
            TextSearchResult {
                external_base,
                empty_hint,
                skip_notes: skips.to_info(),
                skipped_default_noise,
                ..TextSearchResult::default()
            },
            ScanStats::default(),
            ast_caches.isolated(),
        ));
    }

    let materialize_into =
        |state_guard: &RepoState, idxs: &[usize], out: &mut Vec<CandidateTarget>| {
            out.clear();
            out.reserve(idxs.len());
            for &idx in idxs {
                let f = &state_guard.files[idx];
                let Some(rel_sub) = strip_sub_prefix(&f.rel_posix, &sub_prefix) else {
                    continue;
                };
                out.push(CandidateTarget {
                    decode_kind: f.decode_kind,
                    fingerprint: f.fingerprint,
                    stamp: f.stamp,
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

    let materialize_batch = |indices: &[usize], out: &mut Vec<CandidateTarget>| {
        let state = repo.read_state();
        if state.catalog_generation != expected_generation
            || state.content_generation != expected_content_gen
            || !state.covers_search_content(&sub_prefix, query.file_type.as_deref())
            || state.content_partial
            || state.has_symlinks_in_scope(&sub_prefix)
            || state.catalog_truncated
        {
            return false;
        }
        materialize_into(&state, indices, out);
        true
    };

    let has_ast_filters = query.has_ast_filters() || query.definition_body;
    // A retry can cross the eager threshold. Keep it independent of both the
    // discarded lazy attempt and sibling queries that saw the previous generation.
    let ast_caches = if retry || (!eager_all && (has_ast_filters || query.enclosing)) {
        ast_caches.isolated()
    } else {
        ast_caches.clone()
    };
    let ast_filter = AstBatchFilter::for_scan(query, ast_analyzer, &ast_caches);
    let (ctx, post_per_file_cap) = ScanContext::for_query(
        query,
        &compiled,
        false,
        ast_analyzer,
        &ast_caches,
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
                                source_rev: String::new(),
                                filtered_noise: 0,
                                noise_unavailable: false,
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
                let version = AstSourceVersion {
                    fingerprint: cand.fingerprint,
                    token: read_token,
                    stamp: cand.stamp,
                    bom: SearchBom::indexed(cand.decode_kind),
                };
                let shared_rev = (!scan_ctx.probe_files_only
                    && scan_ctx.query.result_page.is_some())
                .then(|| shared_revs.map(|revs| revs.cell_for(text)))
                .flatten();
                with_pooled_searcher(query.context_lines, query.output_mode, |searcher| {
                    scan_decoded_content(
                        &target,
                        text,
                        Some((version, text)),
                        shared_rev.as_deref(),
                        &std::cell::OnceCell::new(),
                        scan_ctx,
                        searcher,
                    )
                })
            }
        }
    };

    let mut acc = QueryAccumulator::new(
        query,
        &ast_caches,
        budget,
        false,
        post_per_file_cap,
        run_enclosing,
        skips,
    );
    acc.next_unscanned_offset = total_targets;

    let mut cursor = 0usize;
    let mut lazy_batch_buf: Vec<CandidateTarget> = Vec::new();
    while cursor < total_targets {
        if budget.is_cancelled() || acc.cancelled {
            return Err(IndexedFailure::Error("Search cancelled.".into()));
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
            if !materialize_batch(&filtered_indices[cursor..end], &mut lazy_batch_buf) {
                return Err(IndexedFailure::Changed);
            }
            &lazy_batch_buf
        };
        let use_par = if has_ast_filters {
            chunk.len() >= 4
        } else {
            use_parallel_text_scan(total_targets, chunk, query)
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
            return Err(IndexedFailure::Error("Search cancelled.".into()));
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
                let range = acc.next_unscanned_offset..acc.next_unscanned_offset + probe_end;
                let probe_slice: &[CandidateTarget] = if eager_all {
                    &eager_targets[range]
                } else if materialize_batch(&filtered_indices[range], &mut lazy_batch_buf) {
                    &lazy_batch_buf
                } else {
                    acc.probe_incomplete = true;
                    &[]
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
                            return Err(IndexedFailure::Error("Search cancelled.".into()));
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

    let (result, stats) = acc.finish(
        total_targets,
        false,
        false,
        external_base,
        empty_hint,
        skipped_default_noise,
    );
    Ok((result, stats, ast_caches))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse::types::{GlobKind, SearchQuery, SearchQueryType};
    use agyrs_core::OutlineSymbol;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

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
    fn parallel_text_scan_counts_only_shareable_bytes_below_sixteen_targets() {
        let target = |text: Option<Arc<str>>| CandidateTarget {
            decode_kind: IndexedDecodeKind::Utf8,
            fingerprint: FileFingerprint {
                len: 0,
                mtime_ns: 0,
            },
            stamp: FileChangeStamp::default(),
            text,
            rel_sub: String::new(),
        };
        let query = base_text_query("x");
        let auto = |items: &[CandidateTarget]| use_parallel_text_scan(items.len(), items, &query);
        let mut strict = base_text_query("x");
        strict.encoding = RequestedEncoding::Utf8;
        let mib = 1024 * 1024;
        let mut items = vec![target(Some(Arc::from("x".repeat(8 * mib))))];
        assert!(!auto(&items));
        items.push(target(None));
        assert!(!auto(&items));
        items[1].text = Some(Arc::from("x".repeat(4 * mib - 1)));
        assert!(!auto(&items));
        items.push(target(Some(Arc::from("x"))));
        assert!(auto(&items));
        for kind in [
            IndexedDecodeKind::NonUtf8Auto,
            IndexedDecodeKind::Utf16Bomless,
        ] {
            items[0].decode_kind = kind;
            assert!(auto(&items));
            assert!(!use_parallel_text_scan(3, &items, &strict));
        }

        let small: Vec<_> = (0..16).map(|_| target(Some(Arc::from("x")))).collect();
        assert!(!auto(&small[..15]));
        assert!(auto(&small));
        assert!(use_parallel_text_scan(65, &small[..1], &query));

        let mut listing = base_text_query("x");
        listing.output_mode = OutputMode::FilesWithMatches;
        items.resize_with(16, || target(None));
        assert!(auto(&items[..15]));
        assert!(!use_parallel_text_scan(15, &items[..15], &listing));
        assert!(use_parallel_text_scan(16, &items, &listing));
    }

    // Enclosing annotation checks support after the match but before the next lazy
    // batch. Synchronize a real writer at that point without production test hooks.
    struct ChangeAfterMatch<'a> {
        engine: &'a WorkspaceEngine,
        repo: &'a RepoHandle,
        changes: usize,
        attempts: AtomicUsize,
    }

    fn write_first_target(path: &Path, revision: usize) {
        fs::write(path, format!("fn needle_{revision}() {{}}\n")).unwrap();
        // Guarantee the same first candidate under both sorts, independent of clock resolution.
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(std::time::SystemTime::now() + Duration::from_secs(60))
            .unwrap();
    }

    impl AstAnalyzer for ChangeAfterMatch<'_> {
        fn is_supported_path(&self, path: &Path) -> bool {
            if path.ends_with("000.rs") {
                let attempt = self.attempts.fetch_add(1, Ordering::SeqCst);
                if attempt < self.changes {
                    std::thread::scope(|scope| {
                        scope.spawn(|| {
                            let (catalog, content) = {
                                let state = self.repo.read_state();
                                (state.catalog_generation, state.content_generation)
                            };
                            write_first_target(path, attempt + 1);
                            self.engine.invalidate_paths(&[path.to_path_buf()]);
                            let state = self.repo.read_state();
                            assert_eq!(state.catalog_generation, catalog);
                            assert_ne!(state.content_generation, content);
                        });
                    });
                }
            }
            true
        }

        fn extract_symbols(&self, path: &Path, lines: &[&str]) -> Vec<OutlineSymbol> {
            crate::tests::MockAstAnalyzer::new().extract_symbols(path, lines)
        }

        fn extract_noise_spans(&self, path: &Path, source: &str) -> Vec<agyrs_core::NoiseSpan> {
            crate::tests::MockAstAnalyzer::new().extract_noise_spans(path, source)
        }
    }

    fn search_while_changing(
        sort: SortBy,
        max_results: usize,
        changes: usize,
    ) -> (Option<TextSearchResult>, usize) {
        let ws = crate::tests::TempWorkspace::new("lazy-generation");
        for i in 1..=256 {
            ws.write_file(&format!("f{i:03}.rs"), "fn needle_stable() {}\n");
        }
        write_first_target(&ws.root.join("000.rs"), 0);
        let engine = WorkspaceEngine::new_default();
        let repo = engine.get_or_create_repo(&ws.root);
        repo.sync_if_needed(true);
        let analyzer = ChangeAfterMatch {
            engine: &engine,
            repo: &repo,
            changes,
            attempts: AtomicUsize::new(0),
        };
        let mut query = base_text_query("needle");
        query.enclosing = true;
        query.sort_by = sort;
        query.max_results = max_results;
        let result = try_run_indexed_text_or_regex(&IndexedTextSearchParams {
            query: &query,
            search_root: &ws.root,
            base_cwd: &ws.root,
            budget: &QueryBudget::from_timeout_secs(30),
            ast_analyzer: &analyzer,
            ast_caches: &AstCaches::default(),
            engine: &engine,
            pre_synced_repo: Some(&repo),
            pre_sub_prefix: Some(""),
            shared_revs: None,
        });
        let result = result.map(|result| {
            let (result, _, caches) = result.expect("indexed scan");
            let first = &result.files[0];
            let symbols = caches
                .entry(&first.abs_path, query.encoding)
                .symbols(
                    &first.abs_path,
                    query.encoding,
                    &crate::tests::MockAstAnalyzer::new(),
                )
                .unwrap();
            assert!(
                first.lines[0].text.contains(&symbols[0].name),
                "AST came from a discarded attempt"
            );
            result
        });
        (result, analyzer.attempts.load(Ordering::SeqCst))
    }

    #[test]
    fn lazy_generation_restart_rebuilds_matches_and_ast_for_both_sorts() {
        for sort in [SortBy::Path, SortBy::Mtime] {
            let (result, attempts) = search_while_changing(sort, 300, 1);
            let result = result.expect("one content change should recover in RAM");
            assert_eq!(attempts, 2);
            assert_eq!(result.files.len(), 257);
            assert!(result.files[0].lines[0].text.contains("needle_1"));
            assert!(!result.truncated);
        }
    }

    #[test]
    fn lazy_retry_crossing_to_256_keeps_noise_and_enclosing_separate_from_siblings() {
        let ws = crate::tests::TempWorkspace::new("lazy-to-eager");
        write_first_target(&ws.root.join("000.rs"), 0);
        let changed = ws.write_file(
            "001.rs",
            "fn warm_old() {\n//needle_0();\n  needle_0();\n}\n",
        );
        let stable = ws.write_file("002.rs", "fn warm_peer() {\n  needle_0();\n}\n");
        for i in 3..=256 {
            ws.write_file(&format!("{i:03}.rs"), "fn needle_0() {}\n");
        }
        let engine = WorkspaceEngine::new_default();
        let repo = engine.get_or_create_repo(&ws.root);
        repo.sync_if_needed(true);
        let analyzer = ChangeAfterMatch {
            engine: &engine,
            repo: &repo,
            changes: 1,
            attempts: AtomicUsize::new(0),
        };
        let batch = AstCaches::default();
        let mut query = base_text_query("warm");
        query.exclude_comments = true;
        query.enclosing = true;
        query.max_results = 300;
        let params = IndexedTextSearchParams {
            query: &query,
            search_root: &ws.root,
            base_cwd: &ws.root,
            budget: &QueryBudget::from_timeout_secs(30),
            ast_analyzer: &analyzer,
            ast_caches: &batch,
            engine: &engine,
            pre_synced_repo: Some(&repo),
            pre_sub_prefix: Some(""),
            shared_revs: None,
        };
        let (warm, _, sibling) = try_run_indexed_text_or_regex(&params).unwrap().unwrap();
        assert_eq!(warm.files.len(), 2);
        assert_eq!(analyzer.attempts.load(Ordering::SeqCst), 0);

        // The sibling saw the old comment and function. The first lazy pass sees
        // 257 candidates until the writer changes 000.rs from needle_0 to needle_1.
        fs::write(
            &changed,
            "fn warm_new() {\n  needle_0();\n//needle_0();\n}\n",
        )
        .unwrap();
        engine.invalidate_paths(std::slice::from_ref(&changed));
        let mut next = query.clone();
        next.pattern = "needle_0".into();
        let (result, stats, retry) = try_run_indexed_text_or_regex(&IndexedTextSearchParams {
            query: &next,
            ..params
        })
        .expect("retry should succeed in memory")
        .unwrap();
        assert_eq!(analyzer.attempts.load(Ordering::SeqCst), 1);
        assert_eq!(result.files.len(), 256);
        assert_eq!(stats.ast.filtered_noise, 1);
        let first = &result.files[0];
        assert_eq!(first.file, "001.rs");
        assert_eq!(first.lines.len(), 1);
        assert_eq!(first.lines[0].line_number, 2);
        assert!(matches!(
            &first.lines[0].annotation,
            Some(crate::parse::types::EnclosingTag::RefIn { name, .. }) if name == "warm_new"
        ));
        // An unchanged file also gets a fresh per-attempt entry, even at exactly 256.
        assert!(!Arc::ptr_eq(
            &sibling.entry(&stable, query.encoding),
            &retry.entry(&stable, query.encoding),
        ));
    }

    #[test]
    fn lazy_generation_repeated_changes_fall_back_after_one_retry() {
        let (result, attempts) = search_while_changing(SortBy::Path, 300, 3);
        assert_eq!(attempts, 2);
        assert!(result.is_none(), "the caller must fall back to disk");
    }

    #[test]
    fn lazy_generation_probe_reports_a_lower_bound_for_both_sorts() {
        for sort in [SortBy::Path, SortBy::Mtime] {
            let (result, attempts) = search_while_changing(sort, 1, 1);
            let result = result.expect("the first batch is a valid snapshot");
            assert_eq!(attempts, 1);
            assert!(result.files[0].lines[0].text.contains("needle_0"));
            assert!(result.total_matched_files_lower_bound);
            assert_eq!(result.total_matched_files, Some(SCAN_BATCH_SIZE));
            assert_eq!(result.omitted_files.len(), SCAN_BATCH_SIZE - 1);
        }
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
        let (res_glob, _, _) = try_run_indexed_text_or_regex(&IndexedTextSearchParams {
            query: &q_glob,
            search_root: &root,
            base_cwd: &root,
            budget: &budget,
            ast_analyzer: &analyzer,
            ast_caches: &caches,
            engine: &engine,
            pre_synced_repo: None,
            pre_sub_prefix: None,
            shared_revs: None,
        })
        .expect("indexed hit")
        .expect("ok");
        let files: Vec<&str> = res_glob.files.iter().map(|f| f.file.as_str()).collect();
        // 4) `sort_by: "path"` must put `foo-bar.rs` BEFORE `foo/bar.rs` (`rel.cmp` order).
        assert_eq!(files, vec!["foo-bar.rs", "foo/bar.rs"]);

        // 2) UTF-16 BOM file must still match under `encoding: "utf8"` (matching `decode.rs`).
        let mut q_utf16 = base_text_query("utf16_needle_token");
        q_utf16.encoding = RequestedEncoding::Utf8;
        let (res_utf16, _, _) = try_run_indexed_text_or_regex(&IndexedTextSearchParams {
            query: &q_utf16,
            search_root: &root,
            base_cwd: &root,
            budget: &budget,
            ast_analyzer: &analyzer,
            ast_caches: &caches,
            engine: &engine,
            pre_synced_repo: None,
            pre_sub_prefix: None,
            shared_revs: None,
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
            .expect("ok")
            .text;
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
                    shared_revs: None,
                });
                assert!(res.is_some());
            }
        });

        let _ = fs::remove_dir_all(&root);
    }
}
