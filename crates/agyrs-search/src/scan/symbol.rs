use super::discover::{
    DIR_DISCOVERY_MAX_FILES, DiscoveryParams, SingleFileDiscovery, TargetFile, TextFileMatch,
    classify_text_file, discover_target_files, map_walked_display_path, prepare_single_file_target,
};
use super::engine::TextSearchParams;
use super::fuzzy::{clamp_fuzzy_line, is_subsequence, starts_word};
use super::glob_filter::parse_glob_filter;
use super::indexed::IndexedTextSearchParams;
use super::indexed_glob::{
    align_indexed_sub_prefix, has_blind_spot_scope_mismatch, is_indexed_subdir_tracked,
    resolve_indexed_repo, strip_sub_prefix, within_max_depth,
};
use super::matcher::FileTypeMatcher;
use crate::ast::enclosing::{IndexedOutlineSymbol, flatten_outline_symbols};
use crate::parse::types::{
    DIR_SEARCH_MAX_FILE_BYTES, ExecutedQuerySection, QueryBudget, SINGLE_FILE_SEARCH_MAX_BYTES,
    SearchQuery, abs_posix_display, relative_prefix_with_index,
};
use agyrs_core::budget::slice_safe_chars;
use agyrs_core::encoding::{
    BoundedTextReadWithMeta, RequestedEncoding, normalize_crlf_cow,
    read_text_file_bounded_auto_gb_with_meta,
};
use agyrs_core::workspace::{FileAstCache, FileFingerprint, SymbolSearchIndex, SymbolSearchRow};
use agyrs_core::{AstAnalyzer, AstBundleRequest, OutlineSymbol};
use rayon::prelude::*;
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::sync::Arc;

fn words(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut previous = ' ';
    let mut chars = text.chars().peekable();
    while let Some(current) = chars.next() {
        if starts_word(previous, current, chars.peek().copied()) && !out.is_empty() {
            out.push(' ');
        }
        if current.is_alphanumeric() {
            out.extend(current.to_lowercase());
        }
        previous = current;
    }
    out
}

fn first_doc<'a>(lines: &[&'a str], symbol: &IndexedOutlineSymbol, python: bool) -> &'a str {
    let declaration = symbol.decl_line.saturating_sub(1).min(lines.len());
    if python {
        let end = symbol.end_line.min(lines.len()).min(declaration + 32);
        if let Some(header) = lines.get(declaration..end)
            && let Some(index) = header
                .iter()
                .position(|line| line.trim_end().ends_with(':'))
        {
            let mut body = header[index + 1..]
                .iter()
                .map(|line| line.trim())
                .filter(|line| !line.is_empty());
            if let Some(line) = body.next() {
                let literal = line.trim_start_matches(['r', 'R', 'u', 'U']);
                if let Some(doc) = literal
                    .strip_prefix("\"\"\"")
                    .or_else(|| literal.strip_prefix("'''"))
                {
                    return if doc.trim().is_empty() {
                        body.next().unwrap_or_default()
                    } else {
                        doc
                    };
                }
            }
        }
    }
    let mut first = "";
    let mut block = false;
    for line in lines[..declaration]
        .iter()
        .rev()
        .take(128)
        .map(|line| line.trim())
    {
        if !block && (line.starts_with("#[") || line.starts_with('@')) {
            if let Some(doc) = line
                .strip_prefix("#[doc")
                .and_then(|rest| rest.trim_start().strip_prefix('='))
            {
                first = doc;
            }
            continue;
        }
        if line.ends_with("*/") {
            block = true;
        }
        if block {
            let doc = line.trim_matches(['/', '*', '!', ' ']);
            if !doc.is_empty() {
                first = doc;
            }
            if line.starts_with("/*") {
                return first;
            }
        } else if line.starts_with("//") || (python && line.starts_with('#')) {
            let doc = line.trim_start_matches(['/', '#', '!', ' ']);
            if !doc.is_empty() {
                first = doc;
            }
        } else {
            break;
        }
    }
    if block { "" } else { first }
}

fn build_index(
    target: &TargetFile,
    source: &str,
    symbols: &[OutlineSymbol],
) -> Arc<SymbolSearchIndex> {
    let lines: Vec<_> = source.lines().collect();
    let python = target
        .abs
        .extension()
        .is_some_and(|extension| extension == "py" || extension == "pyi");
    let rows = flatten_outline_symbols(symbols)
        .into_iter()
        .map(|symbol| {
            let doc = first_doc(&lines, &symbol, python);
            SymbolSearchRow {
                words: words(&symbol.name),
                name: symbol.name,
                kind: symbol.kind,
                line: symbol.decl_line,
                doc_words: words(slice_safe_chars(doc, 512)),
            }
        })
        .collect();
    Arc::new(SymbolSearchIndex {
        relative_path: target.rel.clone(),
        source_rev: agyrs_core::rev::content_rev(&normalize_crlf_cow(source)),
        path_words: words(&target.rel),
        rows,
    })
}

fn file_index(
    target: &TargetFile,
    max_bytes: u64,
    analyzer: &dyn AstAnalyzer,
    cache: Option<&FileAstCache>,
) -> Option<Arc<SymbolSearchIndex>> {
    if let Some(cache) = cache {
        let fingerprint = FileFingerprint::from_path(&target.abs)?;
        if fingerprint.len > max_bytes {
            return None;
        }
        if let Some(index) = cache.get_symbol_index(&target.abs, fingerprint) {
            return Some(index);
        }
        if let Some(outline) = cache.get_outline(&target.abs, fingerprint) {
            let index = build_index(target, &outline.source_text, &outline.symbols);
            cache.put_symbol_index(&target.abs, fingerprint, Arc::clone(&index));
            return Some(index);
        }
    }
    let BoundedTextReadWithMeta::Ok(decoded, metadata) = read_text_file_bounded_auto_gb_with_meta(
        &target.abs,
        max_bytes,
        RequestedEncoding::Auto,
        false,
    )
    .ok()?
    else {
        return None;
    };
    let source = normalize_crlf_cow(&decoded.raw_content);
    let Some(cache) = cache else {
        let symbols = analyzer.extract_symbols_from_str(&target.abs, &source);
        return Some(build_index(target, &source, &symbols));
    };
    let fingerprint = FileFingerprint::from_metadata(&metadata);
    let bundle = cache.get_or_compute_bundle(
        &target.abs,
        fingerprint,
        &source,
        analyzer,
        AstBundleRequest {
            symbols: true,
            ..Default::default()
        },
    );
    let index = build_index(target, &source, bundle.symbols.as_deref()?);
    cache.put_symbol_index(&target.abs, fingerprint, Arc::clone(&index));
    Some(index)
}

fn score(row: &SymbolSearchRow, path_words: &str, pattern: &str, terms: &[&str]) -> Option<usize> {
    if row.words == pattern {
        return Some(1_000 * terms.len());
    }
    let mut total = 0;
    for &term in terms {
        total += if row.words.split_ascii_whitespace().any(|word| word == term) {
            100
        } else if row
            .words
            .split_ascii_whitespace()
            .any(|word| word.starts_with(term))
        {
            80
        } else if row.words.contains(term) {
            65
        } else if term.len() >= 2 && is_subsequence(term, &row.words) {
            40
        } else if path_words.contains(term) {
            20
        } else if row.doc_words.contains(term) {
            10
        } else {
            return None;
        };
    }
    Some(total)
}

#[derive(Eq, Ord, PartialEq, PartialOrd)]
struct Hit {
    score: Reverse<usize>,
    path: String,
    line: usize,
    name: String,
    kind: String,
    source_rev: String,
}

#[derive(Default)]
struct Ranked {
    hits: BinaryHeap<Hit>,
    count: usize,
    skipped: usize,
    timed_out: bool,
}

impl Ranked {
    fn insert(&mut self, hit: Hit, limit: usize) {
        self.hits.push(hit);
        if self.hits.len() > limit {
            self.hits.pop();
        }
    }

    fn merge(mut self, other: Self, limit: usize) -> Self {
        for hit in other.hits {
            self.insert(hit, limit);
        }
        self.count += other.count;
        self.skipped += other.skipped;
        self.timed_out |= other.timed_out;
        self
    }
}

struct Scope {
    files: Vec<TargetFile>,
    partial: bool,
    external: Option<String>,
    max_bytes: usize,
}

pub(crate) struct SymbolResult {
    body: String,
    page: Option<serde_json::Value>,
}

impl SymbolResult {
    pub fn into_section(self, header: String) -> ExecutedQuerySection {
        let mut section = ExecutedQuerySection::ok(header, &self.body);
        section.result_page = self.page;
        section
    }
}

fn rank(
    scope: Scope,
    query: &SearchQuery,
    budget: &QueryBudget,
    analyzer: &dyn AstAnalyzer,
    cache: Option<&FileAstCache>,
) -> Result<SymbolResult, String> {
    let pattern = words(&query.pattern);
    let terms: Vec<_> = pattern.split_ascii_whitespace().collect();
    if terms.is_empty() || terms.len() > 32 || pattern.chars().count() > 512 {
        return Err(
            "symbol pattern requires 1..=32 words and at most 512 normalized characters".into(),
        );
    }
    let limit = query.max_results;
    let ranked = scope
        .files
        .par_iter()
        .fold(Ranked::default, |mut ranked, target| {
            if budget.is_cancelled() || !analyzer.is_supported_path(&target.abs) {
                return ranked;
            }
            if budget.is_expired() {
                ranked.timed_out = true;
                return ranked;
            }
            let Some(index) = file_index(target, scope.max_bytes as u64, analyzer, cache) else {
                ranked.skipped += 1;
                return ranked;
            };
            let alternate;
            let path_words = if index.relative_path == target.rel {
                &index.path_words
            } else {
                alternate = words(&target.rel);
                &alternate
            };
            for row in &index.rows {
                if budget.is_cancelled() || budget.is_expired() {
                    ranked.timed_out = true;
                    break;
                }
                if let Some(score) = score(row, path_words, &pattern, &terms) {
                    ranked.count += 1;
                    ranked.insert(
                        Hit {
                            score: Reverse(score),
                            path: target.rel.clone(),
                            line: row.line,
                            name: row.name.clone(),
                            kind: row.kind.clone(),
                            source_rev: index.source_rev.clone(),
                        },
                        limit,
                    );
                }
            }
            ranked
        })
        .reduce(Ranked::default, |left, right| left.merge(right, limit));
    if budget.is_cancelled() {
        return Err("Search cancelled.".into());
    }
    let mut lines = Vec::new();
    let partial = scope.partial || ranked.timed_out || ranked.skipped != 0;
    if partial {
        lines.push(format!(
            "[incomplete scan: discovery_partial={}, timed_out={}, skipped={}]",
            scope.partial, ranked.timed_out, ranked.skipped
        ));
    }
    if let Some(root) = scope.external {
        lines.push(format!("Base: {root}"));
    }
    if ranked.hits.is_empty() {
        lines.push("(no symbols matched)".into());
    }
    let hits = ranked.hits.into_sorted_vec();
    let (offset, page) = if let Some(window) = &query.result_page {
        let keys = hits
            .iter()
            .map(|hit| (hit.path.as_str(), hit.source_rev.as_str(), hit.line))
            .collect::<Vec<_>>();
        let remaining = ranked.count - hits.len();
        (
            window.offset,
            window.cursor(&keys, partial, remaining > 0, Some(remaining))?,
        )
    } else {
        (0, None)
    };
    for hit in hits.into_iter().skip(offset) {
        let line = format!("{}:{}: {} {}", hit.path, hit.line, hit.kind, hit.name);
        lines.push(clamp_fuzzy_line(&line, query.max_line_chars));
    }
    if ranked.count > limit {
        lines.push(format!(
            "... [truncated: showing {} of {} symbols]",
            limit - offset,
            ranked.count
        ));
    }
    Ok(SymbolResult {
        body: lines.join("\n"),
        page,
    })
}

pub(crate) fn run_symbol_search(params: &TextSearchParams<'_>) -> Result<SymbolResult, String> {
    let query = params.query;
    let type_matcher = FileTypeMatcher::build(query.file_type.as_deref())?;
    let glob = parse_glob_filter(query.glob.as_deref(), false)?;
    let single = params.target_meta.is_file();
    let discovery = if single {
        match prepare_single_file_target(
            query,
            params.search_root,
            params.base_cwd,
            params.target_meta,
            &type_matcher,
            glob.as_ref(),
        )? {
            SingleFileDiscovery::Ready(result) => result,
            SingleFileDiscovery::EarlyReturn(result) => {
                if query
                    .result_page
                    .as_ref()
                    .is_some_and(|page| page.offset > 0)
                {
                    return Err(crate::parse::paging::STALE_PAGE.into());
                }
                let body = result.single_file_skip_note.map_or_else(
                    || "(no symbols matched)".into(),
                    |note| format!("[incomplete scan: {note}]"),
                );
                return Ok(SymbolResult { body, page: None });
            }
        }
    } else {
        discover_target_files(&DiscoveryParams {
            query,
            search_root: params.search_root,
            base_cwd: params.base_cwd,
            type_matcher: &type_matcher,
            glob_filter: glob.as_ref(),
            budget: params.budget,
        })
    };
    let scope = Scope {
        files: discovery.target_files,
        partial: discovery.truncated
            || discovery.budget_exceeded
            || discovery.unreachable_dirs > 0
            || discovery.skipped_errors > 0,
        external: discovery.external_base,
        max_bytes: if single {
            SINGLE_FILE_SEARCH_MAX_BYTES
        } else {
            DIR_SEARCH_MAX_FILE_BYTES
        },
    };
    rank(
        scope,
        query,
        params.budget,
        params.ast_analyzer,
        params.ast_caches.file_cache(),
    )
}

pub(crate) fn try_run_indexed_symbol(
    params: &IndexedTextSearchParams<'_>,
) -> Option<Result<SymbolResult, String>> {
    let query = params.query;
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
        false,
    )?;
    let state = repo.read_state();
    if !state.initialized || state.has_symlinks || state.catalog_truncated {
        return None;
    }
    let sub = if cfg!(windows) && !sub.is_empty() {
        align_indexed_sub_prefix(&state, &sub)?
    } else {
        sub
    };
    if !is_indexed_subdir_tracked(&state, &sub)
        || has_blind_spot_scope_mismatch(&state, &sub, query, &[glob.as_ref()])
    {
        return None;
    }
    let prefix = relative_prefix_with_index(params.base_cwd, params.search_root, Some(&sub));
    let display = prefix.as_deref().filter(|prefix| !prefix.is_empty());
    let mut files = Vec::new();
    let mut partial = state.unreachable_dirs > 0 || state.skipped_errors > 0;
    for &index in &state.lex_order_indices {
        if params.budget.is_cancelled() {
            return Some(Err("Search cancelled.".into()));
        }
        if params.budget.is_expired() {
            partial = true;
            break;
        }
        let file = &state.files[index];
        let Some(relative) = strip_sub_prefix(&file.rel_posix, &sub) else {
            continue;
        };
        if within_max_depth(relative, query.max_depth)
            && classify_text_file(
                query,
                &type_matcher,
                glob.as_ref(),
                display,
                relative,
                false,
            ) == TextFileMatch::Included
        {
            if files.len() >= DIR_DISCOVERY_MAX_FILES {
                return None;
            }
            let (rel, abs) =
                map_walked_display_path(params.search_root, prefix.as_deref(), relative);
            files.push(TargetFile { abs, rel });
        }
    }
    drop(state);
    let scope = Scope {
        files,
        partial,
        external: prefix
            .is_none()
            .then(|| abs_posix_display(params.search_root)),
        max_bytes: DIR_SEARCH_MAX_FILE_BYTES,
    };
    Some(rank(
        scope,
        query,
        params.budget,
        params.ast_analyzer,
        Some(params.engine.ast_cache()),
    ))
}
