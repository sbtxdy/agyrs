//! In-process Rust `text` / `regex` search orchestrator backed by `rayon` and `matcher`.

use super::discover::{
    DiscoveryParams, SingleFileDiscovery, TargetFile, discover_target_files,
    prepare_single_file_target,
};
use super::glob_filter::parse_glob_filter;
use super::matcher::{
    CompiledMatcher, FileTypeMatcher, LineCollectSink, MultilineScanParams, build_searcher,
    compile_matcher, scan_multiline_content, trim_lines_to_matches,
};
use crate::ast::ast_filter::{
    AstBatchFilter, AstCaches, AstPostprocessStats, annotate_enclosing_postpass,
    count_defs_and_refs, count_defs_and_refs_in_lines,
};
use crate::decode::{DecodeSkip, decode_bytes_for_search};
use crate::parse::types::{
    DIR_PER_FILE_CAP, DIR_SEARCH_MAX_FILE_BYTES, ExecutedQuerySection, FileMatches, OutputMode,
    QueryBudget, SINGLE_FILE_SEARCH_MAX_BYTES, SearchLine, SearchQuery, SkipTracker,
    TextSearchResult,
};
use crate::render::format::format_text_or_regex_section;
use agyrs_core::AstAnalyzer;
use agyrs_core::workspace::FileFingerprint;
use grep_matcher::Matcher;
use grep_searcher::Searcher;
use rayon::prelude::*;
use std::cell::RefCell;
use std::fs::{File, Metadata};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(crate) const SCAN_BATCH_SIZE: usize = 64;
pub(crate) const CONTENT_OMITTED_PROBE_MAX_FILES: usize = 2_000;
pub(crate) const CONTENT_OMITTED_PROBE_TIMEOUT_MS: u64 = 400;

thread_local! {
    static POOLED_SEARCHERS: RefCell<Vec<(usize, Searcher)>> = const { RefCell::new(Vec::new()) };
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

pub(crate) struct MatchedFileOutcome {
    pub(crate) rel_file: String,
    pub(crate) abs_path: PathBuf,
    pub(crate) lines: Vec<SearchLine>,
    pub(crate) count: usize,
    pub(crate) file_truncated: bool,
    pub(crate) filtered_noise: usize,
    pub(crate) filtered_defs: usize,
    pub(crate) filtered_refs: usize,
    pub(crate) kept_defs: usize,
    pub(crate) kept_refs: usize,
}

pub(crate) enum FileScanOutcome {
    Matched(Box<MatchedFileOutcome>),
    NoMatch,
    BinarySkip,
    Oversized(String),
    EncodingSkip(String),
    Unreadable(String),
    TimedOut,
    Cancelled,
}

impl FileScanOutcome {
    pub(super) fn counted(target: &TargetFile, count: usize) -> Self {
        Self::Matched(Box::new(MatchedFileOutcome {
            rel_file: target.rel.clone(),
            abs_path: target.abs.clone(),
            lines: Vec::new(),
            count,
            file_truncated: false,
            filtered_noise: 0,
            filtered_defs: 0,
            filtered_refs: 0,
            kept_defs: 0,
            kept_refs: 0,
        }))
    }
}

pub(crate) enum RawReadResult {
    Bytes(Vec<u8>, FileFingerprint),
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
        let has_ast_filters = query.has_ast_filters();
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
    mut ast_stats: AstPostprocessStats,
    ast_analyzer: &dyn AstAnalyzer,
    ast_caches: &AstCaches,
) -> ExecutedQuerySection {
    if !query.has_ast_filters() {
        ast_stats = annotate_enclosing_postpass(query, &mut res, ast_analyzer, ast_caches);
    }
    if query.definition_body {
        crate::ast::enclosing::attach_definition_previews(query, &mut res, ast_caches);
    }
    let suffix = ast_stats.format_header_suffix();
    let section_header = if suffix.is_empty() {
        header
    } else {
        format!("{header}{suffix}")
    };
    format_text_or_regex_section(query, section_header, res)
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
) -> RawReadResult {
    let mut file = match File::open(abs) {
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
    let meta = match file.metadata() {
        Ok(m) => m,
        Err(e) => return classify_raw_io_error(rel, &e),
    };
    if !meta.is_file() {
        return RawReadResult::NoMatch;
    }
    if meta.len() > max_file_bytes as u64 {
        return RawReadResult::Oversized(rel.to_string());
    }
    let fp = FileFingerprint::from_metadata(&meta);
    let mut raw_bytes = Vec::with_capacity((meta.len() as usize).saturating_add(1));
    if let Err(e) = file.read_to_end(&mut raw_bytes) {
        return classify_raw_io_error(rel, &e);
    }
    RawReadResult::Bytes(raw_bytes, fp)
}

pub(crate) fn scan_decoded_content(
    target: &TargetFile,
    content: &str,
    ctx: &ScanContext<'_>,
    searcher: &mut Searcher,
) -> FileScanOutcome {
    scan_decoded_content_with_seed(target, content, None, ctx, searcher)
}

pub(crate) fn scan_decoded_content_with_seed(
    target: &TargetFile,
    content: &str,
    ram_seed: Option<(agyrs_core::workspace::FileFingerprint, &std::sync::Arc<str>)>,
    ctx: &ScanContext<'_>,
    searcher: &mut Searcher,
) -> FileScanOutcome {
    if ctx.budget.is_cancelled() {
        return FileScanOutcome::Cancelled;
    }
    if content.is_empty() {
        return FileScanOutcome::NoMatch;
    }

    let effective_output_mode = if ctx.probe_files_only {
        OutputMode::FilesWithMatches
    } else {
        ctx.query.output_mode
    };
    let effective_collect_lines = !ctx.probe_files_only && ctx.collect_lines;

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
                per_file_cap: ctx.per_file_cap,
                cancel: ctx.budget.cancel.as_ref(),
                lines: Vec::new(),
                match_count: 0,
                file_truncated: false,
                cancelled: false,
                checked_hits: 0,
                checked_bytes: 0,
            };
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
            (lines, count, sink.file_truncated)
        }
        CompiledMatcher::MultiLine { regex } => {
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

    if !ctx.probe_files_only
        && (ctx.ast_filter.is_some() || ctx.query.enclosing)
        && ctx.ast_analyzer.is_supported_path(&target.abs)
    {
        if let Some((fp, src_arc)) = ram_seed {
            ctx.ast_caches.seed_arc_and_fingerprint(
                &target.abs,
                ctx.query.encoding,
                fp,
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
        lines,
        count,
        file_truncated,
        filtered_noise,
        filtered_defs,
        filtered_refs,
        kept_defs,
        kept_refs,
    }))
}

fn scan_single_file(target: &TargetFile, ctx: &ScanContext<'_>) -> FileScanOutcome {
    if ctx.budget.is_cancelled() {
        return FileScanOutcome::Cancelled;
    }
    if ctx.budget.is_expired() {
        return FileScanOutcome::TimedOut;
    }
    let (raw_bytes, fp) =
        match read_file_bytes_bounded(&target.abs, &target.rel, ctx.max_file_bytes) {
            RawReadResult::Bytes(b, fp) => (b, fp),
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

    let src_arc: Option<std::sync::Arc<str>> = (!ctx.probe_files_only
        && (ctx.ast_filter.is_some() || ctx.query.enclosing)
        && ctx.ast_analyzer.is_supported_path(&target.abs))
    .then(|| std::sync::Arc::from(content.as_ref()));
    with_pooled_searcher(ctx.query.context_lines, ctx.query.output_mode, |searcher| {
        scan_decoded_content_with_seed(
            target,
            &content,
            src_arc.as_ref().map(|arc| (fp, arc)),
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
            .map(|target| scan_single_file(target, &probe_ctx))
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
) -> Result<(TextSearchResult, AstPostprocessStats), String> {
    let (query, search_root, base_cwd, target_meta, budget) = (
        params.query,
        params.search_root,
        params.base_cwd,
        params.target_meta,
        params.budget,
    );

    if budget.is_cancelled() {
        return Err("Search cancelled.".to_string());
    }
    let compiled = compile_matcher(query)?;
    let type_matcher = FileTypeMatcher::build(query.file_type.as_deref())?;
    let glob_filter = parse_glob_filter(query.glob.as_deref(), false)?;
    let is_file_target = target_meta.is_file();

    let discovery = if is_file_target {
        match prepare_single_file_target(
            query,
            search_root,
            base_cwd,
            target_meta,
            &type_matcher,
            glob_filter.as_ref(),
        )? {
            SingleFileDiscovery::Ready(outcome) => outcome,
            SingleFileDiscovery::EarlyReturn(res) => {
                return Ok((res, AstPostprocessStats::default()));
            }
        }
    } else {
        discover_target_files(&DiscoveryParams {
            query,
            search_root,
            base_cwd,
            type_matcher: &type_matcher,
            glob_filter: glob_filter.as_ref(),
            budget,
        })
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

    let ast_filter = query
        .has_ast_filters()
        .then(|| AstBatchFilter::new(query, params.ast_analyzer, params.ast_caches));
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

        let outcomes: Vec<FileScanOutcome> = chunk
            .par_iter()
            .map(|target| scan_single_file(target, &scan_ctx))
            .collect();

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

pub(crate) struct QueryAccumulator<'a> {
    pub(crate) query: &'a SearchQuery,
    pub(crate) is_file_target: bool,
    pub(crate) has_ast_filters: bool,
    pub(crate) summary_like: bool,
    pub(crate) is_aggregate_summary: bool,
    pub(crate) needs_count_enclosing: bool,
    pub(crate) post_per_file_cap: usize,
    pub(crate) run_enclosing: bool,
    pub(crate) skips: SkipTracker,
    pub(crate) files: Vec<FileMatches>,
    pub(crate) per_file_cap_files: Vec<String>,
    pub(crate) omitted_names: Vec<String>,
    pub(crate) ast_stats: AstPostprocessStats,
    pub(crate) saw_raw_match: bool,
    pub(crate) total_matches: usize,
    pub(crate) truncated: bool,
    pub(crate) any_file_truncated: bool,
    pub(crate) scan_timed_out: bool,
    pub(crate) cancelled: bool,
    pub(crate) probe_incomplete: bool,
    pub(crate) next_unscanned_offset: usize,
}

impl<'a> QueryAccumulator<'a> {
    pub(crate) fn new(
        query: &'a SearchQuery,
        is_file_target: bool,
        post_per_file_cap: usize,
        run_enclosing: bool,
        skips: SkipTracker,
    ) -> Self {
        let has_ast_filters = query.has_ast_filters();
        let summary_like = query.output_mode.is_summary_like();
        let is_aggregate_summary = query.output_mode == OutputMode::Summary;
        let needs_count_enclosing = query.output_mode == OutputMode::Count && query.enclosing;
        Self {
            query,
            is_file_target,
            has_ast_filters,
            summary_like,
            is_aggregate_summary,
            needs_count_enclosing,
            post_per_file_cap,
            run_enclosing,
            skips,
            files: Vec::new(),
            per_file_cap_files: Vec::new(),
            omitted_names: Vec::new(),
            ast_stats: AstPostprocessStats::default(),
            saw_raw_match: false,
            total_matches: 0,
            truncated: false,
            any_file_truncated: false,
            scan_timed_out: false,
            cancelled: false,
            probe_incomplete: false,
            next_unscanned_offset: 0,
        }
    }

    fn add_filtered_stats(&mut self, m: &MatchedFileOutcome) {
        self.ast_stats.filtered_noise += m.filtered_noise;
        self.ast_stats.filtered_defs += m.filtered_defs;
        self.ast_stats.filtered_refs += m.filtered_refs;
    }

    /// Folds one `FileScanOutcome`. Returns `true` when the caller should break out of the current chunk early (on `Cancelled` or `TimedOut`).
    pub(crate) fn fold_outcome(
        &mut self,
        outcome: FileScanOutcome,
        chunk_end_offset: usize,
    ) -> bool {
        match outcome {
            FileScanOutcome::NoMatch => {}
            FileScanOutcome::BinarySkip => self.skips.record_binary(),
            FileScanOutcome::Oversized(rel) => self.skips.record_oversized(rel),
            FileScanOutcome::EncodingSkip(rel) => self.skips.record_encoding_skip(rel),
            FileScanOutcome::Unreadable(s) => self.skips.record_unreadable(s),
            FileScanOutcome::Cancelled => {
                self.cancelled = true;
                self.truncated = true;
                return true;
            }
            FileScanOutcome::TimedOut => {
                if !self.truncated {
                    self.next_unscanned_offset = chunk_end_offset;
                    self.scan_timed_out = true;
                    self.truncated = true;
                    return true;
                }
                self.probe_incomplete = true;
            }
            FileScanOutcome::Matched(matched) => {
                let m = *matched;
                if self.truncated {
                    if m.count > 0 {
                        if self.has_ast_filters {
                            self.probe_incomplete = true;
                        } else {
                            self.omitted_names.push(m.rel_file);
                        }
                    }
                    return false;
                }
                if self.has_ast_filters {
                    self.saw_raw_match = true;
                    if m.count == 0 {
                        self.add_filtered_stats(&m);
                        return false;
                    }
                }

                if self.summary_like {
                    if self.has_ast_filters
                        && !self.is_aggregate_summary
                        && self.files.len() >= self.query.max_results
                    {
                        self.omitted_names.push(m.rel_file);
                        self.truncated = true;
                        return false;
                    }
                    if self.has_ast_filters {
                        self.add_filtered_stats(&m);
                        self.ast_stats.total_defs += m.kept_defs;
                        self.ast_stats.total_refs += m.kept_refs;
                    }
                    let keep_lines = (self.needs_count_enclosing
                        && (self.has_ast_filters || self.files.len() < self.query.max_results))
                        || (self.is_aggregate_summary
                            && !self.has_ast_filters
                            && self.query.enclosing);
                    self.files.push(FileMatches {
                        file: m.rel_file,
                        abs_path: m.abs_path,
                        lines: if keep_lines { m.lines } else { Vec::new() },
                        count: m.count,
                    });
                    if self.is_aggregate_summary {
                        self.total_matches += m.count;
                    }
                    return false;
                }

                if self.total_matches >= self.query.max_results {
                    self.omitted_names.push(m.rel_file);
                    self.truncated = true;
                    return false;
                }
                if self.has_ast_filters {
                    self.add_filtered_stats(&m);
                }

                let remaining = self.query.max_results - self.total_matches;
                let file_hit_cap = if self.has_ast_filters {
                    m.count > self.post_per_file_cap
                } else {
                    m.file_truncated
                };
                if file_hit_cap {
                    self.any_file_truncated = true;
                }

                let keep_limit = if self.has_ast_filters {
                    m.count.min(self.post_per_file_cap).min(remaining)
                } else {
                    m.count.min(remaining)
                };
                let needs_trim =
                    keep_limit < m.count || (self.has_ast_filters && self.query.context_lines > 0);
                let (kept_lines, kept_count) = if needs_trim {
                    trim_lines_to_matches(m.lines, keep_limit, self.query.context_lines)
                } else {
                    (m.lines, m.count)
                };

                let record_cap_file = file_hit_cap
                    && !self.is_file_target
                    && self.post_per_file_cap == DIR_PER_FILE_CAP
                    && (!self.has_ast_filters || remaining >= self.post_per_file_cap)
                    && (self.has_ast_filters || m.count <= remaining);
                if record_cap_file {
                    self.per_file_cap_files.push(m.rel_file.clone());
                }
                if kept_count > 0 {
                    self.files.push(FileMatches {
                        file: m.rel_file,
                        abs_path: m.abs_path,
                        lines: kept_lines,
                        count: kept_count,
                    });
                    self.total_matches += kept_count;
                }
                let exceeded_remaining =
                    keep_limit == remaining && (m.count > keep_limit || m.file_truncated);
                if exceeded_remaining {
                    self.truncated = true;
                }
            }
        }
        false
    }

    pub(crate) fn fold_probe_outcome(&mut self, outcome: FileScanOutcome) {
        match outcome {
            FileScanOutcome::Matched(m) if m.count > 0 => self.omitted_names.push(m.rel_file),
            FileScanOutcome::BinarySkip => self.skips.record_binary(),
            FileScanOutcome::Oversized(rel) => self.skips.record_oversized(rel),
            FileScanOutcome::EncodingSkip(rel) => self.skips.record_encoding_skip(rel),
            FileScanOutcome::Unreadable(s) => self.skips.record_unreadable(s),
            FileScanOutcome::TimedOut => self.probe_incomplete = true,
            FileScanOutcome::Cancelled => self.cancelled = true,
            FileScanOutcome::NoMatch | FileScanOutcome::Matched(_) => {}
        }
    }

    pub(crate) fn finish(
        mut self,
        total_target_files: usize,
        discovery_truncated: bool,
        discovery_budget_exceeded: bool,
        external_base: Option<String>,
        empty_hint: Option<String>,
        skipped_default_noise: usize,
    ) -> (TextSearchResult, AstPostprocessStats) {
        if self.summary_like {
            if self.has_ast_filters && self.run_enclosing && self.saw_raw_match {
                self.ast_stats.has_enclosing = true;
            }
            if !self.has_ast_filters
                && !self.is_aggregate_summary
                && self.files.len() > self.query.max_results
            {
                self.omitted_names = self
                    .files
                    .split_off(self.query.max_results)
                    .into_iter()
                    .map(|f| f.file)
                    .collect();
            }
            let lower_bound = discovery_truncated
                || self.scan_timed_out
                || (self.has_ast_filters
                    && !self.is_aggregate_summary
                    && (self.probe_incomplete || self.next_unscanned_offset < total_target_files));
            let summary_truncated =
                (!self.is_aggregate_summary && !self.omitted_names.is_empty()) || lower_bound;
            let total_matched_files = (!self.is_aggregate_summary && summary_truncated)
                .then_some(self.files.len() + self.omitted_names.len());
            return (
                TextSearchResult {
                    files: self.files,
                    total_matches: if self.is_aggregate_summary {
                        self.total_matches
                    } else {
                        0
                    },
                    truncated: summary_truncated,
                    budget_exceeded: discovery_budget_exceeded || self.scan_timed_out,
                    discovery_truncated,
                    single_file_skip_note: None,
                    per_file_cap_files: Vec::new(),
                    total_matched_files,
                    total_matched_files_lower_bound: !self.is_aggregate_summary && lower_bound,
                    omitted_files: if self.is_aggregate_summary {
                        Vec::new()
                    } else {
                        self.omitted_names
                    },
                    external_base,
                    empty_hint,
                    skip_notes: self.skips.to_info(),
                    skipped_default_noise,
                },
                if self.has_ast_filters {
                    self.ast_stats
                } else {
                    AstPostprocessStats::default()
                },
            );
        }

        if self.has_ast_filters && self.run_enclosing && self.saw_raw_match {
            self.ast_stats.has_enclosing = true;
            (self.ast_stats.total_defs, self.ast_stats.total_refs) =
                count_defs_and_refs(&self.files);
        }

        let content_truncated = self.truncated || self.any_file_truncated || discovery_truncated;
        let content_lower_bound =
            discovery_truncated || self.scan_timed_out || self.probe_incomplete;
        let total_matched_files = (content_truncated
            && (!self.omitted_names.is_empty() || content_lower_bound))
            .then_some(self.files.len() + self.omitted_names.len());

        (
            TextSearchResult {
                files: self.files,
                total_matches: self.total_matches,
                truncated: content_truncated,
                budget_exceeded: discovery_budget_exceeded || self.scan_timed_out,
                discovery_truncated,
                single_file_skip_note: None,
                per_file_cap_files: self.per_file_cap_files,
                total_matched_files,
                total_matched_files_lower_bound: content_truncated && content_lower_bound,
                omitted_files: self.omitted_names,
                external_base,
                empty_hint,
                skip_notes: self.skips.to_info(),
                skipped_default_noise,
            },
            self.ast_stats,
        )
    }
}
