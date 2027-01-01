//! In-process Rust `text` / `regex` search orchestrator backed by `rayon` and `matcher`.

use super::accumulator::{DefinitionScan, ScanStats};
pub(crate) use super::accumulator::{FileScanOutcome, MatchedFileOutcome, QueryAccumulator};
use super::discover::{
    SingleFileDiscovery, TargetFile, binary_single_file, discover_targets, open_explicit_file,
    oversized_single_file,
};
use super::matcher::{
    CompiledMatcher, LineCollectSink, MultilineScanParams, build_searcher, compile_matcher,
    scan_multiline_content, trim_lines_to_matches,
};
use crate::ast::ast_filter::{
    AstBatchFilter, AstCaches, annotate_enclosing_postpass, count_defs_and_refs_in_lines,
};
use crate::ast::{AstFileEntry, AstSourceVersion};
use crate::decode::{
    DecodeSkip, SearchBom, decode_bytes_for_search, probe_text_reader, read_after_stat,
};
use crate::parse::types::{
    DIR_PER_FILE_CAP, DIR_SEARCH_MAX_FILE_BYTES, ExecutedQuerySection, OutputMode, QueryBudget,
    SINGLE_FILE_SEARCH_MAX_BYTES, SearchQuery, SkipTracker, TextCost, TextSearchResult,
};
use crate::render::format::format_text_or_regex_section;
use agyrs_core::AstAnalyzer;
use agyrs_core::workspace::{FileAstCache, FileChangeStamp, FileFingerprint};
use grep_matcher::Matcher;
use grep_searcher::Searcher;
use rayon::prelude::*;
use std::cell::{OnceCell, RefCell};
use std::fs::{File, Metadata};
use std::io::Read;
use std::path::Path;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

pub(crate) const SCAN_BATCH_SIZE: usize = 64;
pub(crate) const CONTENT_OMITTED_PROBE_MAX_FILES: usize = 2_000;
pub(crate) const CONTENT_OMITTED_PROBE_TIMEOUT_MS: u64 = 400;

thread_local! {
    static POOLED_SEARCHERS: RefCell<Vec<(usize, Searcher)>> = const { RefCell::new(Vec::new()) };
    #[cfg(test)]
    pub(crate) static SOURCE_REV_COMPUTATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) fn with_pooled_searcher<R>(
    context_lines: usize,
    output_mode: OutputMode,
    f: impl FnOnce(&mut Searcher) -> R,
) -> R {
    let ctx = if output_mode == OutputMode::Content {
        context_lines
    } else {
        0
    };
    POOLED_SEARCHERS.with(|cell| {
        let mut pool = cell.borrow_mut();
        if let Some(pos) = pool.iter().position(|(c, _)| *c == ctx) {
            f(&mut pool[pos].1)
        } else {
            pool.push((ctx, build_searcher(context_lines, output_mode)));
            let last = pool.len() - 1;
            f(&mut pool[last].1)
        }
    })
}

pub(crate) enum RawReadResult {
    Bytes(Vec<u8>, AstSourceVersion),
    NoMatch,
    Oversized(String),
    Unreadable(String),
}

pub(crate) struct ScanContext<'a> {
    pub(crate) query: &'a SearchQuery,
    pub(crate) compiled: &'a CompiledMatcher,
    pub(crate) max_file_bytes: usize,
    pub(crate) per_file_cap: usize,
    pub(crate) raw_multiline_limit: usize,
    pub(crate) collect_lines: bool,
    pub(crate) keep_summary_lines: bool,
    pub(crate) probe_files_only: bool,
    pub(crate) ast_analyzer: &'a dyn AstAnalyzer,
    pub(crate) ast_caches: &'a AstCaches,
    pub(crate) ast_filter: Option<&'a AstBatchFilter<'a>>,
    pub(crate) budget: &'a QueryBudget,
}

impl<'a> ScanContext<'a> {
    fn interruption(&self) -> Option<FileScanOutcome> {
        if self.budget.is_cancelled() {
            Some(FileScanOutcome::Cancelled)
        } else if self.budget.is_expired() {
            Some(FileScanOutcome::TimedOut)
        } else {
            None
        }
    }

    fn needs_ast(&self) -> bool {
        !self.probe_files_only && (self.ast_filter.is_some() || self.query.enclosing)
    }

    fn read_cache(&self) -> Option<&FileAstCache> {
        if self.needs_ast() {
            self.ast_caches.file_cache()
        } else {
            None
        }
    }

    pub(crate) fn for_query(
        query: &'a SearchQuery,
        compiled: &'a CompiledMatcher,
        is_file_target: bool,
        ast_analyzer: &'a dyn AstAnalyzer,
        ast_caches: &'a AstCaches,
        ast_filter: Option<&'a AstBatchFilter<'a>>,
        budget: &'a QueryBudget,
    ) -> (Self, usize) {
        let summary_like = query.output_mode.is_summary_like();
        let has_ast_filters = ast_filter.is_some();
        let needs_count_enclosing = query.output_mode == OutputMode::Count && query.enclosing;
        let needs_summary_enclosing = query.output_mode == OutputMode::Summary && query.enclosing;
        let collect_lines = query.output_mode == OutputMode::Content
            || has_ast_filters
            || needs_count_enclosing
            || needs_summary_enclosing;
        let max_file_bytes = if is_file_target {
            SINGLE_FILE_SEARCH_MAX_BYTES
        } else {
            DIR_SEARCH_MAX_FILE_BYTES
        };
        let post_per_file_cap = if summary_like {
            usize::MAX
        } else if is_file_target {
            query.max_results
        } else {
            query.max_results.min(DIR_PER_FILE_CAP)
        };
        let per_file_cap = if has_ast_filters || summary_like {
            usize::MAX
        } else {
            post_per_file_cap
        };
        let raw_multiline_limit = if query.output_mode == OutputMode::Content && !has_ast_filters {
            post_per_file_cap
        } else {
            usize::MAX
        };
        (
            Self {
                query,
                compiled,
                max_file_bytes,
                per_file_cap,
                raw_multiline_limit,
                collect_lines,
                keep_summary_lines: needs_count_enclosing,
                probe_files_only: false,
                ast_analyzer,
                ast_caches,
                ast_filter,
                budget,
            },
            post_per_file_cap,
        )
    }

    pub(crate) fn for_probe<'b>(&self, budget: &'b QueryBudget) -> ScanContext<'b>
    where
        'a: 'b,
    {
        ScanContext {
            query: self.query,
            compiled: self.compiled,
            max_file_bytes: self.max_file_bytes,
            per_file_cap: 1,
            raw_multiline_limit: 1,
            collect_lines: false,
            keep_summary_lines: false,
            probe_files_only: true,
            ast_analyzer: self.ast_analyzer,
            ast_caches: self.ast_caches,
            ast_filter: None,
            budget,
        }
    }
}

pub(crate) fn finalize_text_or_regex_section(
    query: &SearchQuery,
    header: String,
    mut res: TextSearchResult,
    stats: ScanStats,
    ast_analyzer: &dyn AstAnalyzer,
    ast_caches: &AstCaches,
    preview_budget: TextCost,
) -> ExecutedQuerySection {
    // max_results includes the replayed prefix. Count against that same
    // prefix before slice_content removes earlier hits from the display.
    let mut ast_stats = stats.ast;
    let mut capped = !query.output_mode.is_aggregate()
        && res.truncated
        && (res.total_matches >= query.max_results || !res.omitted_files.is_empty());
    let mut result_page = None;
    if let Some(page) = stats.definition_page {
        capped = page.capped;
        result_page = match page.cursor {
            Ok(cursor) => cursor,
            Err(message) => return ExecutedQuerySection::err(header, message),
        };
    } else if let Some(page) = &query.result_page {
        result_page = match page.slice_content(query, &mut res) {
            Ok(cursor) => cursor,
            Err(message) => return ExecutedQuerySection::err(header, message),
        };
        if page.offset > 0 && ast_stats.has_enclosing {
            (ast_stats.total_defs, ast_stats.total_refs) =
                crate::ast::ast_filter::count_defs_and_refs(&res.files);
        }
    }
    if !query.has_ast_filters() && !query.definition_body {
        ast_stats = annotate_enclosing_postpass(query, &mut res, ast_analyzer, ast_caches);
    }
    let suffix = ast_stats.format_header_suffix();
    let mut coverage = agyrs_core::continuation::Coverage::default();
    let evidence = if ast_stats.unfiltered_noise_files > 0 {
        // Retain lexical hits so unsupported files stay searchable. The
        // requested exclusion cannot be assumed for this set of results.
        coverage.scan_gap("noise_filter_unavailable");
        "[lexical]"
    } else if ast_stats.has_enclosing || query.has_ast_filters() {
        let supported = res
            .files
            .iter()
            .filter(|file| ast_analyzer.is_supported_path(&file.abs_path))
            .count();
        if supported == 0 {
            "[lexical]"
        } else if supported < res.files.len() {
            coverage.scan_gap("mixed_evidence");
            "[static] [lexical]"
        } else {
            "[static]"
        }
    } else {
        "[lexical]"
    };
    let mut missing = stats.missing_grammars;
    if query.enclosing {
        missing.extend(
            res.files
                .iter()
                .filter_map(|file| agyrs_core::lang::missing_grammar(ast_analyzer, &file.abs_path)),
        );
    }
    if res.files.is_empty() && !missing.is_empty() {
        let message = missing
            .into_iter()
            .map(agyrs_core::lang::grammar_unavailable)
            .collect::<Vec<_>>()
            .join("\n");
        return ExecutedQuerySection::err(header, &message);
    }
    if !missing.is_empty() {
        coverage.scan_gap("missing_grammar");
    }
    if res.budget_exceeded {
        coverage.scan_gap("scan_budget");
    }
    if res.discovery_truncated || res.total_matched_files_lower_bound {
        coverage.scan_gap("discovery_limit");
    }
    if !res.skip_notes.is_empty() || res.single_file_skip_note.is_some() {
        coverage.scan_gap("skipped_files");
    }
    if !res.per_file_cap_files.is_empty() {
        coverage.omit("per_file_limit");
    }
    if capped {
        coverage.omit("max_results");
    } else if res.truncated && coverage.complete() {
        coverage.omit("match_limit");
    }
    // Content already prints its exact filename or common directory. Keep
    // the original scope for empty, partial, external and differently rooted hits.
    let mut header = header;
    if coverage.complete()
        && result_page.is_none()
        && query.output_mode == OutputMode::Content
        && let Some(path) = query.path.as_deref()
        && !path.is_empty()
        && res.external_base.is_none()
    {
        let repeated = match res.files.as_slice() {
            [only] => only.file == path,
            [] => false,
            files => {
                let paths: Vec<_> = files.iter().map(|file| file.file.as_str()).collect();
                agyrs_core::paths::extract_common_base_dir(&paths)
                    .is_some_and(|(base, _)| base == path)
            }
        };
        if repeated && let Some(short) = header.strip_suffix(&format!(" (in {path})")) {
            header.truncate(short.len());
        }
    }
    let mut section_header = format!("{header}{suffix} {evidence}");
    if ast_stats.unfiltered_noise_files > 0 {
        section_header.push_str(&format!(
            " [partial: comment/string filter unavailable in {} matching file(s)]",
            ast_stats.unfiltered_noise_files
        ));
    }
    for name in missing {
        section_header.push_str(&format!(
            " [partial: {}]",
            agyrs_core::lang::grammar_unavailable(name)
        ));
    }
    if query.definition_body
        || (coverage.complete() && query.wants_short_definitions(ast_stats.total_defs))
    {
        crate::ast::enclosing::attach_definition_previews(
            query,
            &mut res,
            ast_caches,
            &section_header,
            preview_budget,
        );
    } else if coverage.complete()
        && result_page.is_none()
        && (2..=4).contains(&ast_stats.total_defs)
        && ast_stats.total_refs > 0
    {
        crate::ast::method_scope::attach(query, &mut res, ast_caches);
    }
    let mut section = format_text_or_regex_section(query, section_header, res);
    section.result_page = result_page;
    section.with_coverage(coverage)
}

fn classify_raw_io_error(rel: &str, err: &std::io::Error) -> RawReadResult {
    match err.kind() {
        std::io::ErrorKind::NotFound => RawReadResult::NoMatch,
        std::io::ErrorKind::PermissionDenied => {
            RawReadResult::Unreadable(format!("{rel} (EACCES)"))
        }
        kind => RawReadResult::Unreadable(format!("{rel} ({kind})")),
    }
}

pub(crate) fn read_file_bytes_bounded(
    abs: &Path,
    rel: &str,
    max_file_bytes: usize,
    cache: Option<&FileAstCache>,
) -> RawReadResult {
    let token = cache.map(FileAstCache::read_token);
    let file = match File::open(abs) {
        Ok(f) => f,
        Err(e) => {
            if e.kind() == std::io::ErrorKind::PermissionDenied
                && std::fs::metadata(abs).is_ok_and(|m| !m.is_file())
            {
                return RawReadResult::NoMatch;
            }
            return classify_raw_io_error(rel, &e);
        }
    };
    let version = match read_version(&file, rel, max_file_bytes, token) {
        Ok(version) => version,
        Err(skip) => return skip,
    };
    read_versioned(file, rel, max_file_bytes, version)
}

fn read_version(
    file: &File,
    rel: &str,
    max_file_bytes: usize,
    token: Option<u64>,
) -> Result<AstSourceVersion, RawReadResult> {
    let meta = file
        .metadata()
        .map_err(|e| classify_raw_io_error(rel, &e))?;
    if !meta.is_file() {
        return Err(RawReadResult::NoMatch);
    }
    if meta.len() > max_file_bytes as u64 {
        return Err(RawReadResult::Oversized(rel.to_string()));
    }
    Ok(AstSourceVersion {
        bom: SearchBom::None,
        fingerprint: FileFingerprint::from_metadata(&meta),
        token: token.unwrap_or_default(),
        stamp: token
            .map(|_| FileChangeStamp::capture(file))
            .unwrap_or_default(),
    })
}

fn read_versioned(
    reader: impl Read,
    rel: &str,
    max_file_bytes: usize,
    version: AstSourceVersion,
) -> RawReadResult {
    match read_after_stat(reader, version.fingerprint.len as usize, max_file_bytes) {
        Ok(Some(bytes)) => {
            let bom = SearchBom::detect(&bytes);
            RawReadResult::Bytes(bytes, AstSourceVersion { bom, ..version })
        }
        Ok(None) => RawReadResult::Oversized(rel.to_string()),
        Err(e) => classify_raw_io_error(rel, &e),
    }
}

pub(crate) fn scan_decoded_content(
    target: &TargetFile,
    content: &str,
    ram_seed: Option<(AstSourceVersion, &std::sync::Arc<str>)>,
    shared_rev: Option<&OnceLock<String>>,
    definition_entry: &OnceCell<(AstFileEntry, bool)>,
    ctx: &ScanContext<'_>,
    searcher: &mut Searcher,
) -> FileScanOutcome {
    if ctx.budget.is_cancelled() {
        return FileScanOutcome::Cancelled;
    }
    if content.is_empty() {
        return FileScanOutcome::NoMatch;
    }

    // A missing parser matters only if the lexical query hits this file.
    // Probe for one hit, as a warm trigram index may skip it entirely.
    let missing = ctx
        .ast_filter
        .and_then(|_| agyrs_core::lang::missing_grammar(ctx.ast_analyzer, &target.abs));
    let probe = ctx.probe_files_only || missing.is_some();
    let effective_output_mode = if probe {
        OutputMode::FilesWithMatches
    } else {
        ctx.query.output_mode
    };
    let effective_collect_lines = !probe && ctx.collect_lines;
    let source_revision = || {
        let compute = || {
            #[cfg(test)]
            SOURCE_REV_COMPUTATIONS.set(SOURCE_REV_COMPUTATIONS.get() + 1);
            agyrs_core::rev::content_rev(&agyrs_core::encoding::normalize_crlf_cow(content))
        };
        match shared_rev {
            Some(rev) => rev.get_or_init(compute).clone(),
            None => compute(),
        }
    };
    let definition_scan = || {
        ctx.ast_filter
            .filter(|_| !probe && ctx.query.definition_body)
            .map(|filter| {
                DefinitionScan::new(
                    target,
                    content,
                    ram_seed,
                    definition_entry,
                    filter,
                    ctx.query,
                    ctx.budget,
                )
            })
    };
    let finish_definitions = |scan: DefinitionScan<'_>| {
        if ctx.budget.is_cancelled() {
            return FileScanOutcome::Cancelled;
        }
        if ctx.budget.is_expired() {
            return FileScanOutcome::TimedOut;
        }
        FileScanOutcome::Definitions(Box::new(scan.finish(source_revision)))
    };

    let (mut lines, mut count, mut file_truncated) = match ctx.compiled {
        CompiledMatcher::SingleLine {
            matcher,
            word_scan_regex,
        } => {
            if let Ok(false) = matcher.is_match(content.as_bytes()) {
                return FileScanOutcome::NoMatch;
            }
            if ctx.probe_files_only {
                return FileScanOutcome::counted(target, 1);
            }
            let mut sink = LineCollectSink {
                matcher,
                word_scan_regex: word_scan_regex.as_ref(),
                output_mode: effective_output_mode,
                collect_lines: effective_collect_lines,
                // Matches after the cap may still be inside the final context window.
                per_file_cap: ctx.per_file_cap.saturating_add(ctx.query.context_lines),
                cancel: ctx.budget.cancel.as_ref(),
                lines: Vec::new(),
                match_count: 0,
                file_truncated: false,
                cancelled: false,
                checked_hits: 0,
                checked_bytes: 0,
            };
            if let Some(mut scan) = definition_scan() {
                return match scan.scan_lines(searcher, content, sink) {
                    Ok(true) => finish_definitions(scan),
                    Ok(false) => FileScanOutcome::NoMatch,
                    Err(err) => FileScanOutcome::Unreadable(format!("{} ({err})", target.rel)),
                };
            }
            if let Err(err) = searcher.search_slice(matcher, content.as_bytes(), &mut sink) {
                return FileScanOutcome::Unreadable(format!("{} ({err})", target.rel));
            }
            if sink.cancelled {
                return FileScanOutcome::Cancelled;
            }
            if sink.match_count == 0 {
                return FileScanOutcome::NoMatch;
            }
            let (lines, count) = if effective_output_mode == OutputMode::Content {
                trim_lines_to_matches(sink.lines, ctx.per_file_cap, ctx.query.context_lines)
            } else if effective_collect_lines {
                let count = sink.lines.len();
                (sink.lines, count)
            } else {
                (Vec::new(), sink.match_count)
            };
            (
                lines,
                count,
                sink.file_truncated || sink.match_count > ctx.per_file_cap,
            )
        }
        CompiledMatcher::MultiLine { regex } => {
            if let Some(mut scan) = definition_scan() {
                return if scan.scan_multiline(content, regex) {
                    finish_definitions(scan)
                } else {
                    FileScanOutcome::NoMatch
                };
            }
            let context_lines = if effective_output_mode == OutputMode::Content {
                ctx.query.context_lines
            } else {
                0
            };
            let ml = scan_multiline_content(
                content,
                regex,
                MultilineScanParams {
                    output_mode: effective_output_mode,
                    collect_lines: effective_collect_lines,
                    limit: ctx.raw_multiline_limit,
                    context_lines,
                    cancel: ctx.budget.cancel.as_ref(),
                },
            );
            if ml.cancelled {
                return FileScanOutcome::Cancelled;
            }
            if ml.count == 0 {
                return FileScanOutcome::NoMatch;
            }
            (ml.lines, ml.count, ml.file_truncated)
        }
    };

    if let Some(name) = missing {
        return FileScanOutcome::MissingGrammar(name);
    }

    let supported = ctx.needs_ast() && ctx.ast_analyzer.is_supported_path(&target.abs);
    if supported {
        if let Some((version, src_arc)) = ram_seed {
            ctx.ast_caches.seed_snapshot(
                &target.abs,
                ctx.query.encoding,
                version,
                std::sync::Arc::clone(src_arc),
            );
        } else {
            ctx.ast_caches
                .seed_source(&target.abs, ctx.query.encoding, content);
        }
    }

    let (mut filtered_noise, mut filtered_defs, mut filtered_refs) = (0, 0, 0);
    let (mut kept_defs, mut kept_refs) = (0, 0);
    if let Some(af) = ctx.ast_filter {
        if ctx.budget.is_cancelled() {
            return FileScanOutcome::Cancelled;
        }
        if ctx.budget.is_expired() {
            return FileScanOutcome::TimedOut;
        }
        let keep_as_context =
            ctx.query.output_mode == OutputMode::Content && ctx.query.context_lines > 0;
        (filtered_noise, filtered_defs, filtered_refs) =
            af.filter_file_lines(&target.abs, &mut lines, keep_as_context);
        count = lines.iter().filter(|l| l.is_match).count();
        file_truncated = false;
        if count == 0 {
            lines.clear();
        } else if ctx.query.output_mode.is_summary_like() {
            if af.run_enclosing() {
                (kept_defs, kept_refs) = count_defs_and_refs_in_lines(&lines);
            }
            if !ctx.keep_summary_lines {
                lines.clear();
            }
        }
    }

    FileScanOutcome::Matched(Box::new(MatchedFileOutcome {
        rel_file: target.rel.clone(),
        abs_path: target.abs.clone(),
        source_rev: if ctx.query.result_page.is_some() && count != 0 && !ctx.probe_files_only {
            source_revision()
        } else {
            String::new()
        },
        lines,
        count,
        file_truncated,
        filtered_noise,
        noise_unavailable: ctx
            .ast_filter
            .is_some_and(|filter| filter.noise_unavailable(&target.abs, content, supported)),
        filtered_defs,
        filtered_refs,
        kept_defs,
        kept_refs,
    }))
}

fn scan_directory_file(target: &TargetFile, ctx: &ScanContext<'_>) -> FileScanOutcome {
    if let Some(outcome) = ctx.interruption() {
        return outcome;
    }
    let raw = read_file_bytes_bounded(
        &target.abs,
        &target.rel,
        ctx.max_file_bytes,
        ctx.read_cache(),
    );
    scan_raw(target, ctx, raw)
}

/// Explicit paths report a binary header separately from a later decode skip.
fn scan_explicit_file(
    target: &TargetFile,
    ctx: &ScanContext<'_>,
) -> Result<Option<FileScanOutcome>, String> {
    let token = ctx.read_cache().map(FileAstCache::read_token);
    let file = open_explicit_file(&target.abs)?;
    let raw = match read_version(&file, &target.rel, ctx.max_file_bytes, token) {
        Err(skip) => skip,
        Ok(version) => {
            let reader =
                probe_text_reader(file, version.fingerprint.len as usize, ctx.query.encoding)
                    .map_err(|e| format!("Failed to read {}: {e}", target.abs.display()))?;
            let Some(reader) = reader else {
                return Ok(None);
            };
            if let Some(outcome) = ctx.interruption() {
                return Ok(Some(outcome));
            }
            read_versioned(reader, &target.rel, ctx.max_file_bytes, version)
        }
    };
    Ok(Some(scan_raw(target, ctx, raw)))
}

fn scan_raw(target: &TargetFile, ctx: &ScanContext<'_>, raw: RawReadResult) -> FileScanOutcome {
    let (raw_bytes, version) = match raw {
        RawReadResult::Bytes(b, version) => (b, version),
        RawReadResult::NoMatch => return FileScanOutcome::NoMatch,
        RawReadResult::Oversized(rel) => return FileScanOutcome::Oversized(rel),
        RawReadResult::Unreadable(s) => return FileScanOutcome::Unreadable(s),
    };

    let content = match decode_bytes_for_search(&raw_bytes, &target.rel, ctx.query.encoding) {
        Ok(Some(text)) => text,
        Ok(None) => return FileScanOutcome::BinarySkip,
        Err(DecodeSkip::Encoding(s)) => return FileScanOutcome::EncodingSkip(s),
        Err(DecodeSkip::Unreadable(s)) => return FileScanOutcome::Unreadable(s),
    };

    let src_arc: Option<std::sync::Arc<str>> = (ctx.needs_ast()
        && ctx.ast_analyzer.is_supported_path(&target.abs))
    .then(|| std::sync::Arc::from(content.as_ref()));
    with_pooled_searcher(ctx.query.context_lines, ctx.query.output_mode, |searcher| {
        scan_decoded_content(
            target,
            &content,
            src_arc.as_ref().map(|arc| (version, arc)),
            None,
            &OnceCell::new(),
            ctx,
            searcher,
        )
    })
}

fn probe_omitted_content_files(
    remaining: &[TargetFile],
    base_ctx: &ScanContext<'_>,
    acc: &mut QueryAccumulator<'_>,
) {
    let probe_deadline = (Instant::now() + Duration::from_millis(CONTENT_OMITTED_PROBE_TIMEOUT_MS))
        .min(base_ctx.budget.deadline);
    let mut probe_budget = base_ctx.budget.clone();
    probe_budget.deadline = probe_deadline;
    let probe_ctx = base_ctx.for_probe(&probe_budget);
    let probe_limit = remaining.len().min(CONTENT_OMITTED_PROBE_MAX_FILES);
    if probe_limit < remaining.len() {
        acc.probe_incomplete = true;
    }
    for probe_chunk in remaining[..probe_limit].chunks(SCAN_BATCH_SIZE) {
        if base_ctx.budget.is_cancelled() {
            acc.cancelled = true;
            break;
        }
        if Instant::now() >= probe_deadline {
            acc.probe_incomplete = true;
            break;
        }
        let outcomes: Vec<FileScanOutcome> = probe_chunk
            .par_iter()
            .map(|target| scan_directory_file(target, &probe_ctx))
            .collect();
        for outcome in outcomes {
            acc.fold_probe_outcome(outcome);
            if acc.cancelled {
                return;
            }
        }
    }
}

pub struct TextSearchParams<'a> {
    pub query: &'a SearchQuery,
    pub search_root: &'a Path,
    pub base_cwd: &'a Path,
    pub target_meta: &'a Metadata,
    pub budget: &'a QueryBudget,
    pub ast_analyzer: &'a dyn AstAnalyzer,
    pub ast_caches: &'a AstCaches,
}

pub fn run_text_or_regex_search(
    params: &TextSearchParams<'_>,
) -> Result<(TextSearchResult, ScanStats), String> {
    let (query, budget) = (params.query, params.budget);

    if budget.is_cancelled() {
        return Err("Search cancelled.".to_string());
    }
    let compiled = compile_matcher(query)?;
    let is_file_target = params.target_meta.is_file();
    let discovery = match discover_targets(params)? {
        SingleFileDiscovery::Ready(outcome) => outcome,
        SingleFileDiscovery::EarlyReturn(res) => return Ok((res, ScanStats::default())),
    };

    if discovery.cancelled || budget.is_cancelled() {
        return Err("Search cancelled.".to_string());
    }
    let mut skips = SkipTracker::new(query.encoding_label.as_deref());
    skips.merge_unreachable_dirs(
        discovery.unreachable_dirs,
        &discovery.unreachable_dir_samples,
    );
    skips.merge_unreadable(discovery.skipped_errors, &discovery.skipped_samples);

    let ast_filter = AstBatchFilter::for_scan(query, params.ast_analyzer, params.ast_caches);
    let run_enclosing = ast_filter
        .as_ref()
        .is_some_and(AstBatchFilter::run_enclosing);
    let (scan_ctx, post_per_file_cap) = ScanContext::for_query(
        query,
        &compiled,
        is_file_target,
        params.ast_analyzer,
        params.ast_caches,
        ast_filter.as_ref(),
        budget,
    );

    let mut acc = QueryAccumulator::new(
        query,
        params.ast_caches,
        budget,
        is_file_target,
        post_per_file_cap,
        run_enclosing,
        skips,
    );
    acc.next_unscanned_offset = discovery.target_files.len();

    for (chunk_idx, chunk) in discovery.target_files.chunks(SCAN_BATCH_SIZE).enumerate() {
        if budget.is_cancelled() || acc.cancelled {
            return Err("Search cancelled.".to_string());
        }
        if acc.truncated {
            acc.next_unscanned_offset = chunk_idx * SCAN_BATCH_SIZE;
            break;
        }
        if budget.is_expired() {
            acc.next_unscanned_offset = chunk_idx * SCAN_BATCH_SIZE;
            acc.scan_timed_out = true;
            acc.truncated = true;
            break;
        }

        let outcomes: Vec<FileScanOutcome> = if is_file_target {
            match scan_explicit_file(&chunk[0], &scan_ctx)? {
                None => return Ok((binary_single_file(), ScanStats::default())),
                Some(FileScanOutcome::Oversized(_)) => {
                    return Ok((oversized_single_file(), ScanStats::default()));
                }
                Some(outcome) => vec![outcome],
            }
        } else {
            chunk
                .par_iter()
                .map(|target| scan_directory_file(target, &scan_ctx))
                .collect()
        };

        for outcome in outcomes {
            if acc.fold_outcome(outcome, (chunk_idx + 1) * SCAN_BATCH_SIZE) {
                break;
            }
        }
        if acc.cancelled || budget.is_cancelled() {
            return Err("Search cancelled.".to_string());
        }
    }

    if !acc.summary_like && acc.truncated && !acc.scan_timed_out {
        let remaining = discovery
            .target_files
            .get(acc.next_unscanned_offset..)
            .unwrap_or(&[]);
        if !remaining.is_empty() {
            if acc.has_ast_filters {
                acc.probe_incomplete = true;
            } else {
                probe_omitted_content_files(remaining, &scan_ctx, &mut acc);
                if acc.cancelled || budget.is_cancelled() {
                    return Err("Search cancelled.".to_string());
                }
            }
        }
    }

    Ok(acc.finish(
        discovery.target_files.len(),
        discovery.truncated,
        discovery.budget_exceeded,
        discovery.external_base,
        discovery.empty_hint,
        discovery.skipped_default_noise,
    ))
}
