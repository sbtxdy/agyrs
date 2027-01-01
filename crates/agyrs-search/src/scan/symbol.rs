use super::discover::{
    DIR_DISCOVERY_MAX_FILES, SingleFileDiscovery, TargetFile, TextFileMatch, classify_text_file,
    discover_static_targets, map_walked_display_path,
};
use super::engine::TextSearchParams;
use super::fuzzy::{is_subsequence, starts_word};
use super::glob_filter::parse_glob_filter;
use super::indexed::IndexedTextSearchParams;
use super::indexed_glob::{
    align_indexed_sub_prefix, has_blind_spot_scope_mismatch, resolve_indexed_repo,
    strip_sub_prefix, within_max_depth,
};
use super::matcher::FileTypeMatcher;
use crate::ast::AstSourceVersion;
use crate::ast::enclosing::{
    IndexedOutlineSymbol, flatten_outline_symbols, matches_qualified_path, normalized_symbol_path,
};
use crate::parse::types::{
    DIR_SEARCH_MAX_FILE_BYTES, QueryBudget, SINGLE_FILE_SEARCH_MAX_BYTES, SearchBody, SearchQuery,
    abs_posix_display, is_non_prod_path, relative_prefix_with_index,
};
use crate::render::format::symbol_label;
use agyrs_core::budget::slice_safe_chars;
use agyrs_core::encoding::normalize_crlf_cow;
use agyrs_core::workspace::{
    FileAstCache, FileChangeStamp, IndexedFile, SearchContentScope, SymbolSearchIndex,
    SymbolSearchRow, read_stamped_text_auto_gb,
};
use agyrs_core::{AstAnalyzer, AstBundleRequest, OutlineSymbol};
use rayon::prelude::*;
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::sync::Arc;

#[cfg(test)]
#[path = "../tests/symbol_ranking.rs"]
mod symbol_ranking;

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
    source_rev: String,
    symbols: &[OutlineSymbol],
) -> Arc<SymbolSearchIndex> {
    let symbols = flatten_outline_symbols(symbols, &target.abs, source);
    let lines: Vec<_> = source.lines().collect();
    let python = target
        .abs
        .extension()
        .is_some_and(|extension| extension == "py" || extension == "pyi");
    let rows = symbols
        .into_iter()
        .map(|symbol| {
            let doc = first_doc(&lines, &symbol, python);
            SymbolSearchRow {
                words: words(&symbol.name),
                name: symbol.name,
                owner: symbol.owner,
                qualified_name: symbol.qualified_name,
                bare_name: symbol.bare_name,
                exported: symbol.exported,
                inline_test: symbol.inline_test,
                kind: symbol.kind,
                line: symbol.decl_line,
                doc_words: words(slice_safe_chars(doc, 512)),
            }
        })
        .collect();
    Arc::new(SymbolSearchIndex {
        relative_path: target.rel.clone(),
        source_rev,
        path_words: words(&target.rel),
        rows,
    })
}

struct SymbolTarget {
    file: TargetFile,
    snapshot: Option<(AstSourceVersion, Arc<str>)>,
}

impl SymbolTarget {
    fn from_catalog(file: &IndexedFile, rel: String, token: u64) -> Self {
        let snapshot = file.text.as_ref().map(|text| {
            let version = AstSourceVersion {
                fingerprint: file.fingerprint,
                token,
                stamp: file.stamp,
                bom: crate::decode::SearchBom::indexed(file.decode_kind),
            };
            (version, Arc::clone(text))
        });
        Self {
            file: TargetFile {
                abs: file.abs_path.clone(),
                rel,
            },
            snapshot,
        }
    }

    // A restored mtime alone cannot identify a file replaced in place. Probe
    // after releasing the catalog lock and fall back to a verified read on doubt.
    fn live_snapshot(&self, max_bytes: u64) -> Option<&(AstSourceVersion, Arc<str>)> {
        self.snapshot.as_ref().filter(|(version, _)| {
            version.fingerprint.len <= max_bytes
                && version.stamp != FileChangeStamp::default()
                && FileChangeStamp::for_path(&self.file.abs, version.fingerprint)
                    == Some(version.stamp)
        })
    }
}

fn file_index(
    candidate: &SymbolTarget,
    max_bytes: u64,
    analyzer: &dyn AstAnalyzer,
    cache: Option<&FileAstCache>,
) -> Option<Arc<SymbolSearchIndex>> {
    let target = &candidate.file;
    if let Some(cache) = cache
        && let Some((version, text)) = candidate.live_snapshot(max_bytes)
    {
        let source = normalize_crlf_cow(text);
        return Some(cache.get_or_compute_catalog_symbol_index(
            &target.abs,
            version.fingerprint,
            &source,
            analyzer,
            (version.token, version.stamp),
            |rev, symbols| build_index(target, &source, rev, symbols),
        ));
    }
    let token = cache.map_or(0, FileAstCache::read_token);
    if let Some(cache) = cache
        && let Some(index) =
            cache.get_verified_symbol_index(&target.abs, max_bytes, token, |outline| {
                let source = normalize_crlf_cow(&outline.source_text);
                build_index(
                    target,
                    &source,
                    agyrs_core::rev::content_rev(&source),
                    &outline.symbols,
                )
            })
    {
        return Some(index);
    }
    let (text, fingerprint, stamp) = read_stamped_text_auto_gb(&target.abs, max_bytes)?;
    let source = normalize_crlf_cow(&text);
    let source_rev = agyrs_core::rev::content_rev(&source);
    let Some(cache) = cache else {
        let symbols = analyzer.extract_symbols_from_str(&target.abs, &source);
        return Some(build_index(target, &source, source_rev, &symbols));
    };
    let bundle = cache.get_or_compute_bundle_for_read(
        &target.abs,
        fingerprint,
        &source,
        analyzer,
        AstBundleRequest {
            symbols: true,
            ..Default::default()
        },
        (token, stamp),
    );
    let index = build_index(target, &source, source_rev, bundle.symbols.as_deref()?);
    cache.put_symbol_index_for_read(&target.abs, fingerprint, Arc::clone(&index), token);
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

struct QualifiedPattern {
    path: String,
    owner: String,
    member: String,
}

impl QualifiedPattern {
    fn parse(pattern: &str) -> Option<Self> {
        let path = normalized_symbol_path(pattern).to_lowercase();
        let (prefix, member) = path.rsplit_once("::")?;
        let owner = prefix.rsplit("::").next()?;
        if owner.is_empty() || member.is_empty() {
            return None;
        }
        Some(Self {
            owner: owner.to_owned(),
            member: member.to_owned(),
            path,
        })
    }

    fn matches(&self, row: &SymbolSearchRow) -> bool {
        let matches_folded = |text: &str, folded: &str| {
            if text.is_ascii() {
                text.eq_ignore_ascii_case(folded)
            } else {
                text.to_lowercase() == folded
            }
        };
        row.owner
            .as_deref()
            .is_some_and(|owner| matches_folded(owner, &self.owner))
            && matches_folded(&row.bare_name, &self.member)
            && matches_qualified_path(&row.qualified_name.to_lowercase(), &self.path)
    }
}

#[derive(Eq, Ord, PartialEq, PartialOrd)]
struct Hit {
    score: Reverse<usize>,
    non_prod: bool,
    indirect: bool,
    private: bool,
    path: String,
    line: usize,
    name: String,
    kind: String,
    source_rev: String,
}

#[derive(Default)]
struct Ranked {
    hits: BinaryHeap<Hit>,
    missing_grammars: std::collections::BTreeSet<&'static str>,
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
        self.missing_grammars.extend(other.missing_grammars);
        self.timed_out |= other.timed_out;
        self
    }
}

struct Scope {
    files: Vec<SymbolTarget>,
    partial: bool,
    external: Option<String>,
    max_bytes: usize,
}

fn rank(
    scope: Scope,
    query: &SearchQuery,
    budget: &QueryBudget,
    analyzer: &dyn AstAnalyzer,
    cache: Option<&FileAstCache>,
) -> Result<SearchBody, String> {
    let pattern = words(&query.pattern);
    let terms: Vec<_> = pattern.split_ascii_whitespace().collect();
    if terms.is_empty() || terms.len() > 32 || pattern.chars().count() > 512 {
        return Err(
            "symbol pattern requires 1..=32 words and at most 512 normalized characters".into(),
        );
    }
    let qualified = QualifiedPattern::parse(&query.pattern);
    let limit = query.max_results;
    let ranked = scope
        .files
        .par_iter()
        .fold(Ranked::default, |mut ranked, candidate| {
            let target = &candidate.file;
            if budget.is_cancelled() {
                return ranked;
            }
            if !analyzer.is_supported_path(&target.abs) {
                if let Some(name) = agyrs_core::lang::missing_grammar(analyzer, &target.abs) {
                    ranked.missing_grammars.insert(name);
                    ranked.skipped += 1;
                }
                return ranked;
            }
            if budget.is_expired() {
                ranked.timed_out = true;
                return ranked;
            }
            let Some(index) = file_index(candidate, scope.max_bytes as u64, analyzer, cache) else {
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
            let non_prod = is_non_prod_path(&target.rel);
            for row in &index.rows {
                if budget.is_cancelled() || budget.is_expired() {
                    ranked.timed_out = true;
                    break;
                }
                let exact_owner = qualified.as_ref().is_some_and(|q| q.matches(row));
                let indirect = matches!(row.kind.as_str(), "reexport" | "mod" | "impl");
                let score = if exact_owner {
                    Some(if indirect { 1_500 } else { 2_000 } * terms.len())
                } else if qualified.is_none()
                    && !indirect
                    && row.bare_name.eq_ignore_ascii_case(query.pattern.trim())
                {
                    Some(1_200 * terms.len())
                } else {
                    score(row, path_words, &pattern, &terms)
                };
                if let Some(score) = score {
                    ranked.count += 1;
                    ranked.insert(
                        Hit {
                            score: Reverse(score),
                            non_prod: non_prod || row.inline_test,
                            indirect,
                            private: !row.exported,
                            path: target.rel.clone(),
                            line: row.line,
                            name: if exact_owner {
                                row.qualified_name.clone()
                            } else {
                                row.name.clone()
                            },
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
    let mut coverage = agyrs_core::continuation::Coverage::default();
    for name in &ranked.missing_grammars {
        coverage.scan_gap("missing_grammar");
        lines.push(agyrs_core::lang::grammar_unavailable(name));
    }
    if ranked.hits.is_empty() && !ranked.missing_grammars.is_empty() {
        return Err(lines.join("\n"));
    }
    if scope.partial {
        coverage.scan_gap("discovery_limit");
    }
    if ranked.timed_out {
        coverage.scan_gap("scan_budget");
    }
    if ranked.skipped != 0 {
        coverage.scan_gap("skipped_files");
    }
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
        lines.push(symbol_label(&line, query.max_line_chars));
    }
    if ranked.count > limit {
        coverage.omit("max_results");
        lines.push(format!(
            "... [truncated: showing {} of {} symbols]",
            limit - offset,
            ranked.count
        ));
    }
    Ok(SearchBody {
        text: lines.join("\n"),
        coverage,
        page,
    })
}

pub(crate) fn run_symbol_search(params: &TextSearchParams<'_>) -> Result<SearchBody, String> {
    let query = params.query;
    let single = params.target_meta.is_file();
    let _lease = if single {
        params.ast_caches.sync_tracked_path(params.search_root)
    } else {
        None
    };
    let discovery = match discover_static_targets(params)? {
        SingleFileDiscovery::Ready(result) => result,
        SingleFileDiscovery::EarlyReturn(result) => {
            if query
                .result_page
                .as_ref()
                .is_some_and(|page| page.offset > 0)
            {
                return Err(crate::parse::paging::STALE_PAGE.into());
            }
            let mut body = SearchBody::new("(no symbols matched)".into());
            if let Some(note) = result.single_file_skip_note {
                body.text = format!("[incomplete scan: {note}]");
                body.coverage.scan_gap("skipped_files");
            }
            return Ok(body);
        }
    };
    let scope = Scope {
        files: discovery
            .target_files
            .into_iter()
            .map(|file| SymbolTarget {
                file,
                snapshot: None,
            })
            .collect(),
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
) -> Option<Result<SearchBody, String>> {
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
        true,
    )?;
    if params.budget.is_cancelled() {
        return Some(Err("Search cancelled.".into()));
    }
    // A pre-resolved directory may only have catalog metadata, e.g. after a
    // path-only batch. Request content for this scope before taking the snapshot.
    let file_type = query.file_type.as_deref();
    if !params.budget.is_expired() && !repo.read_state().covers_search_content(&sub, file_type) {
        repo.sync_search_scopes(&[SearchContentScope::new(&sub, file_type).ok()?]);
    }
    let token = params.engine.ast_cache().read_token();
    let state = repo.read_state();
    let sub = align_indexed_sub_prefix(&state, &sub)?;
    if has_blind_spot_scope_mismatch(&state, &sub, query, &[glob.as_ref()]) {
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
            let (rel, _) = map_walked_display_path(params.search_root, prefix.as_deref(), relative);
            files.push(SymbolTarget::from_catalog(file, rel, token));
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
