use super::discover::{SingleFileDiscovery, TargetFile, discover_static_targets};
use super::engine::TextSearchParams;
use crate::ast::AstCaches;
use crate::parse::types::{
    DIR_SEARCH_MAX_FILE_BYTES, ExecutedQuerySection, FileMatches, IndexedCandidate, OutputMode,
    QueryBudget, SearchQuery, SearchQueryType, TextCost, TextSearchResult,
};
use crate::render::summary::format_summary_mode;
use agyrs_core::AstAnalyzer;
use agyrs_core::budget::{
    MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES, json_string_encoded_len, slice_safe_chars,
};
use agyrs_core::encoding::{RequestedEncoding, normalize_crlf_cow};
use agyrs_core::rev::content_rev;
use agyrs_core::structural::{
    CancellationToken, StructuralMatch, StructuralMatches, StructuralMode, StructuralPattern,
    StructuralScan, StructuralSource, match_id, read_structural_file,
};
use agyrs_core::workspace::{FileChangeStamp, FileFingerprint};
use rayon::prelude::*;
use serde_json::{Map, Value, json};
use std::borrow::Cow;
use std::sync::Arc;

mod indexed;
pub(crate) use indexed::{content_type, requires_cold_scan, run_groups};

struct Snapshot {
    text: Arc<str>,
    fingerprint: FileFingerprint,
    stamp: FileChangeStamp,
    stamp_stable_at_read: bool,
    candidates: u32,
}

struct Target {
    file: TargetFile,
    snapshot: Option<Snapshot>,
}

struct Scope {
    targets: Vec<Target>,
    external_base: Option<String>,
    partial: bool,
    single: bool,
}

struct FileResult<'a> {
    text: Cow<'a, str>,
    results: Vec<Result<StructuralScan, String>>,
}

impl Target {
    fn scan(
        &self,
        encoding: RequestedEncoding,
        scans: &[Scan<'_>],
        cancel: &CancellationToken,
        budget: &QueryBudget,
    ) -> Result<FileResult<'_>, String> {
        if cancel.is_cancelled() {
            return Err("Search cancelled.".into());
        }
        // The watcher can lag an external write. Probe outside the repo lock.
        // Accept a posting only for the exact version that supplied its text.
        let (raw, version, candidates) = if let Some(snapshot) = &self.snapshot
            && snapshot.stamp_stable_at_read
            && FileChangeStamp::probe_regular_file(&self.file.abs)
                == Some((snapshot.fingerprint, snapshot.stamp))
        {
            (
                Cow::Borrowed(snapshot.text.as_ref()),
                (snapshot.fingerprint, snapshot.stamp),
                snapshot.candidates,
            )
        } else {
            let (text, fingerprint, _) =
                read_structural_file(&self.file.abs, DIR_SEARCH_MAX_FILE_BYTES as u64, encoding)?;
            // A fresh read may share a stamp with an earlier syntax error. Key
            // the verdict by content and reuse postings only for identical text.
            let candidates = self
                .snapshot
                .as_ref()
                .filter(|snapshot| snapshot.text.as_ref() == text)
                .map_or(u32::MAX, |snapshot| snapshot.candidates);
            (
                Cow::Owned(text),
                (fingerprint, FileChangeStamp::default()),
                candidates,
            )
        };
        let source = StructuralSource::new(&self.file.abs, &raw, version);
        let mut results = Vec::with_capacity(scans.len());
        let mut render = false;
        for (index, scan) in scans.iter().enumerate() {
            if cancel.is_cancelled() || budget.is_expired() {
                break;
            }
            if scan.finished() || !scan.pattern.supports_path(&self.file.abs) {
                results.push(Ok(StructuralScan::default()));
                continue;
            }
            let mode = scan.mode(candidates & (1 << index) != 0);
            let result = scan.pattern.scan(&source, mode, cancel);
            render |= result.as_ref().is_ok_and(|r| !r.hits.matches.is_empty());
            results.push(result);
        }
        let text = if render {
            match source.into_text() {
                Cow::Borrowed(_) => raw,
                Cow::Owned(text) => Cow::Owned(text),
            }
        } else {
            Cow::Borrowed("")
        };
        Ok(FileResult { text, results })
    }
}

fn render_hit(
    file: &str,
    rev: &str,
    source: &str,
    hit: &StructuralMatch,
    line: usize,
    max_chars: usize,
) -> String {
    let mut captures = Map::new();
    let preview = max_chars / hit.captures.len().max(1);
    for (name, range) in &hit.captures {
        let text = &source[range.clone()];
        let shown = slice_safe_chars(text, preview);
        let mut value = json!({"range":[range.start, range.end], "text":shown});
        if shown.len() != text.len() {
            value["truncated"] = Value::Bool(true);
        }
        captures.insert(name.clone(), value);
    }
    json!({
        "path":file, "rev":rev, "line":line,
        "match_id": match_id(rev, hit.range.clone()),
        "range":[hit.range.start, hit.range.end], "captures":captures
    })
    .to_string()
}

struct Scan<'a> {
    query: &'a SearchQuery,
    pattern: &'a dyn StructuralPattern,
    header: String,
    partial: bool,
    prefix_incomplete: bool,
    more: bool,
    skipped: usize,
    single_error: Option<String>,
    summary: TextSearchResult,
    keys: Vec<(String, String, usize)>,
    lines: Vec<String>,
    offset: usize,
    cost: TextCost,
}

impl<'a> Scan<'a> {
    fn new(
        query: &'a SearchQuery,
        header: String,
        pattern: &'a dyn StructuralPattern,
        scope: &Scope,
    ) -> Self {
        let mut cost = TextCost {
            chars: header.chars().count() + 64,
            bytes: json_string_encoded_len(&header) + MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES + 64,
        };
        let mut lines = Vec::new();
        if let Some(base) = &scope.external_base {
            let line = format!("Base: {base}");
            cost.bytes += json_string_encoded_len(&line);
            cost.chars += line.chars().count() + 1;
            lines.push(line);
        }
        Self {
            query,
            pattern,
            header,
            partial: scope.partial,
            prefix_incomplete: scope.partial,
            more: false,
            skipped: 0,
            single_error: None,
            summary: TextSearchResult::default(),
            keys: Vec::new(),
            lines,
            offset: query.result_page.as_deref().map_or(0, |page| page.offset),
            cost,
        }
    }

    fn finished(&self) -> bool {
        // Only content can resume an unscanned suffix with its cursor.
        self.more && self.query.output_mode == OutputMode::Content
    }

    fn mode(&self, candidate: bool) -> StructuralMode {
        if !candidate || self.more {
            return StructuralMode::Validate;
        }
        match self.query.output_mode {
            OutputMode::Content => {
                StructuralMode::Content(self.query.max_results + 1 - self.keys.len())
            }
            OutputMode::FilesWithMatches => StructuralMode::Exists,
            OutputMode::Count | OutputMode::Summary | OutputMode::Totals => StructuralMode::Count,
        }
    }

    fn append_file(
        &mut self,
        target: &TargetFile,
        query: &SearchQuery,
        source: &str,
        matches: StructuralMatches,
    ) -> Result<bool, String> {
        if matches.matches.is_empty() {
            return Ok(matches.truncated);
        }
        let rev = content_rev(source);
        let mut line = 1;
        let mut previous = 0;
        for hit in matches.matches {
            if self.keys.len() == query.max_results {
                return Ok(true);
            }
            let start = hit.range.start;
            if self.keys.len() >= self.offset {
                line += source[previous..start]
                    .bytes()
                    .filter(|byte| *byte == b'\n')
                    .count();
                previous = start;
                let mut preview = query.max_line_chars;
                loop {
                    let row = render_hit(&target.rel, &rev, source, &hit, line, preview);
                    let cost = self.cost
                        + TextCost {
                            chars: row.chars().count() + 1,
                            bytes: json_string_encoded_len(&row),
                        };
                    if query.result_page.as_ref().is_none_or(|page| {
                        cost.fits(page.body_budget.chars, page.body_budget.bytes)
                    }) {
                        self.cost = cost;
                        self.lines.push(row);
                        break;
                    }
                    if self.keys.len() > self.offset {
                        return Ok(true);
                    }
                    if preview == 0 || hit.captures.is_empty() {
                        return Err(
                            "AST row exceeds budget; increase max_chars or byte limit".into()
                        );
                    }
                    preview /= 2;
                }
            }
            self.keys.push((target.rel.clone(), rev.clone(), start));
        }
        Ok(matches.truncated)
    }

    fn append(
        &mut self,
        target: &TargetFile,
        source: &str,
        result: StructuralScan,
    ) -> Result<bool, String> {
        let query = self.query;
        if query.output_mode == OutputMode::Content {
            return self.append_file(target, query, source, result.hits);
        }
        if result.count == 0 {
            return Ok(false);
        }
        if !query.output_mode.is_aggregate() && self.summary.files.len() == query.max_results {
            return Ok(true);
        }
        if result.hits.truncated && query.output_mode != OutputMode::FilesWithMatches {
            self.summary.truncated = true;
            self.summary.per_file_cap_files.push(target.rel.clone());
        }
        self.summary.total_matches += result.count;
        self.summary.files.push(FileMatches {
            file: target.rel.clone(),
            abs_path: Default::default(),
            source_rev: String::new(),
            lines: Vec::new(),
            count: result.count,
        });
        Ok(false)
    }

    fn render_aggregate(&mut self, query: &SearchQuery, partial: bool) {
        if self.summary.files.is_empty() {
            return;
        }
        match query.output_mode {
            OutputMode::Summary | OutputMode::Totals => {
                self.summary.discovery_truncated = partial;
                self.lines.push(format_summary_mode(query, &self.summary));
            }
            OutputMode::FilesWithMatches | OutputMode::Count => {
                for file in &self.summary.files {
                    self.lines.push(if query.output_mode == OutputMode::Count {
                        let suffix = if self.summary.per_file_cap_files.contains(&file.file) {
                            "+"
                        } else {
                            ""
                        };
                        format!("{}: {}{suffix} matches", file.file, file.count)
                    } else {
                        file.file.clone()
                    });
                }
            }
            OutputMode::Content => {}
        }
    }

    fn skip(&mut self, file: &TargetFile, error: &str, single: bool) {
        if single {
            self.single_error = Some(format!("{}: {error}", file.rel));
            return;
        }
        self.partial = true;
        self.prefix_incomplete |= self.keys.len() < self.offset;
        self.skipped += 1;
        if self.skipped == 1 {
            self.lines
                .push(format!("[incomplete scan: {}: {error}]", file.rel));
        }
    }

    fn finish(mut self) -> Result<ExecutedQuerySection, String> {
        if let Some(error) = self.single_error.take() {
            return Err(error);
        }
        let query = self.query;
        let partial = self.partial;
        let skipped = self.skipped;
        let more = self.more;
        let prefix_incomplete = self.prefix_incomplete;
        let window = query.result_page.as_deref();
        let page = if let Some(window) = window {
            let keys: Vec<_> = self
                .keys
                .iter()
                .map(|(path, rev, start)| (path.as_str(), rev.as_str(), *start))
                .collect();
            window.cursor(&keys, prefix_incomplete, more && !partial, None)?
        } else {
            None
        };
        let mut coverage = agyrs_core::continuation::Coverage::default();
        self.render_aggregate(query, partial || self.summary.truncated);
        if self.summary.truncated {
            coverage.scan_gap("per_file_cap");
            self.lines.push(
                "[incomplete scan: AST match limit per file reached; counts are lower bounds]"
                    .into(),
            );
        }
        if partial {
            coverage.scan_gap(if skipped > 0 {
                "skipped_files"
            } else {
                "scan_budget"
            });
            self.lines.push(format!(
                "[incomplete scan: discovery/budget or skipped files ({skipped})]"
            ));
        } else if self.keys.is_empty() && self.summary.files.is_empty() {
            self.lines.push("(no AST matches)".into());
        }
        if more {
            coverage.omit(
                if query.output_mode.is_summary_like() || self.keys.len() == query.max_results {
                    "max_results"
                } else {
                    "output_budget"
                },
            );
            self.lines.push("... [truncated: more AST matches]".into());
        }
        let mut section = ExecutedQuerySection::ok(self.header, &self.lines.join("\n"));
        section.result_page = page;
        Ok(section.with_coverage(coverage))
    }
}

fn compile(
    query: &SearchQuery,
    analyzer: &dyn AstAnalyzer,
) -> Result<Box<dyn StructuralPattern>, String> {
    let language = query.language.as_deref().ok_or("ast requires language")?;
    analyzer.compile_ast(language, &normalize_crlf_cow(&query.pattern))
}

pub(crate) fn search(
    params: &TextSearchParams<'_>,
    header: String,
) -> Result<ExecutedQuerySection, String> {
    let query = params.query;
    let pattern = compile(query, params.ast_analyzer)?;
    let scope = cold_scope(params, pattern.as_ref())?;
    let mut scan = Scan::new(query, header, pattern.as_ref(), &scope);
    scan_files(std::slice::from_mut(&mut scan), params.budget, &scope)?;
    scan.finish()
}

fn cold_scope(
    params: &TextSearchParams<'_>,
    pattern: &dyn StructuralPattern,
) -> Result<Scope, String> {
    let query = params.query;
    let single = params.target_meta.is_file();
    if single && !pattern.supports_path(params.search_root) {
        let language = query.language.as_deref().unwrap_or_default();
        return Err(format!(
            "path is not supported for AST language '{language}'"
        ));
    }
    let discovery = match discover_static_targets(params)? {
        SingleFileDiscovery::Ready(discovery) => discovery,
        SingleFileDiscovery::EarlyReturn(result) => {
            if let Some(note) = result.single_file_skip_note {
                return Err(note);
            }
            return Ok(Scope {
                targets: Vec::new(),
                external_base: None,
                partial: false,
                single,
            });
        }
    };
    if discovery.cancelled || params.budget.is_cancelled() {
        return Err("Search cancelled.".into());
    }
    let partial = discovery.truncated
        || discovery.budget_exceeded
        || discovery.skipped_errors > 0
        || discovery.unreachable_dirs > 0;
    let targets = discovery
        .target_files
        .into_iter()
        .filter(|target| pattern.supports_path(&target.abs))
        .map(|file| Target {
            file,
            snapshot: None,
        })
        .collect();
    Ok(Scope {
        targets,
        external_base: discovery.external_base,
        partial,
        single,
    })
}

type Sections = Vec<(usize, ExecutedQuerySection)>;

fn run_group(
    group: &[IndexedCandidate],
    analyzer: &dyn AstAnalyzer,
    budget: &QueryBudget,
    load: impl FnOnce(&dyn StructuralPattern, &[Option<&str>]) -> Option<Result<Scope, String>>,
) -> Option<Sections> {
    let mut done = Vec::new();
    let mut compiled = Vec::new();
    for (idx, header, query, _, _) in group {
        match compile(query, analyzer) {
            Ok(pattern) => compiled.push((*idx, header, query, pattern)),
            Err(error) => done.push((*idx, ExecutedQuerySection::err(header.clone(), &error))),
        }
    }
    if compiled.is_empty() {
        return Some(done);
    }
    let literals: Vec<_> = compiled
        .iter()
        .map(|(_, _, _, pattern)| pattern.required_literal())
        .collect();
    let scope = match load(compiled[0].3.as_ref(), &literals)? {
        Ok(scope) => scope,
        Err(error) => {
            done.extend(compiled.into_iter().map(|(idx, header, _, _)| {
                (idx, ExecutedQuerySection::err(header.clone(), &error))
            }));
            return Some(done);
        }
    };
    let mut scans: Vec<_> = compiled
        .iter()
        .map(|(_, header, query, pattern)| {
            Scan::new(query, header.to_string(), pattern.as_ref(), &scope)
        })
        .collect();
    let result = scan_files(&mut scans, budget, &scope);
    for ((idx, header, _, _), scan) in compiled.iter().zip(scans) {
        let section = result
            .clone()
            .and_then(|()| scan.finish())
            .unwrap_or_else(|error| ExecutedQuerySection::err(header.to_string(), &error));
        done.push((*idx, section));
    }
    Some(done)
}

fn same_scope(a: &IndexedCandidate, b: &IndexedCandidate) -> bool {
    let (_, _, a, root_a, _) = a;
    let (_, _, b, root_b, _) = b;
    root_a == root_b
        && a.path.is_some() == b.path.is_some()
        && a.include_ignored == b.include_ignored
        && a.language == b.language
        && a.glob == b.glob
        && a.file_type == b.file_type
        && a.max_depth == b.max_depth
        && a.exclude_tests == b.exclude_tests
        && a.encoding == b.encoding
}

fn take_groups(
    candidates: &mut Vec<IndexedCandidate>,
    indexed_only: bool,
) -> Vec<Vec<IndexedCandidate>> {
    if !candidates
        .iter()
        .any(|item| item.2.query_type == SearchQueryType::Ast)
    {
        return Vec::new();
    }
    let mut groups: Vec<Vec<IndexedCandidate>> = Vec::new();
    for candidate in std::mem::take(candidates) {
        let query = &candidate.2;
        if query.query_type != SearchQueryType::Ast || (indexed_only && requires_cold_scan(query)) {
            candidates.push(candidate);
        } else if let Some(group) = groups
            .iter_mut()
            .find(|group| same_scope(&group[0], &candidate))
        {
            group.push(candidate);
        } else {
            groups.push(vec![candidate]);
        }
    }

    groups
}

pub(crate) fn cold_tasks(
    candidates: &mut Vec<IndexedCandidate>,
    base_cwd: &std::path::Path,
    budget: &QueryBudget,
    analyzer: &Arc<dyn AstAnalyzer>,
    caches: &AstCaches,
) -> Vec<tokio::task::JoinHandle<Sections>> {
    let mut tasks = Vec::new();
    for group in take_groups(candidates, false) {
        if group.len() == 1 {
            candidates.extend(group);
            continue;
        }
        let base_cwd = base_cwd.to_owned();
        let budget = budget.clone();
        let ast_analyzer = Arc::clone(analyzer);
        let ast_caches = caches.clone();
        tasks.push(tokio::task::spawn_blocking(move || {
            let (_, _, query, search_root, target_meta) = &group[0];
            let params = TextSearchParams {
                query,
                search_root,
                target_meta,
                base_cwd: &base_cwd,
                budget: &budget,
                ast_analyzer: ast_analyzer.as_ref(),
                ast_caches: &ast_caches,
            };
            run_group(&group, params.ast_analyzer, &budget, |pattern, _| {
                Some(cold_scope(&params, pattern))
            })
            .unwrap_or_default()
        }));
    }
    tasks
}

fn scan_files(scans: &mut [Scan<'_>], budget: &QueryBudget, scope: &Scope) -> Result<(), String> {
    let Some(first) = scans.first() else {
        return Ok(());
    };
    let encoding = first.query.encoding;
    let cancel = budget.cancel.clone().unwrap_or_default();
    // A file owns one transient parse across all patterns, regardless of tree
    // cache admission. Keep at most four such files active, in discovery order.
    for batch in scope.targets.chunks(4) {
        if scans.iter().all(Scan::finished) {
            break;
        }
        if budget.is_cancelled() || budget.is_expired() {
            for scan in scans.iter_mut().filter(|s| !s.finished()) {
                scan.partial = true;
            }
            break;
        }
        let parsed: Vec<_> = batch
            .par_iter()
            .map(|target| target.scan(encoding, scans, &cancel, budget))
            .collect();
        for (target, result) in batch.iter().zip(parsed) {
            let target = &target.file;
            let file = match result {
                Ok(file) => file,
                Err(error) => {
                    for scan in scans.iter_mut().filter(|s| !s.finished()) {
                        scan.skip(target, &error, scope.single);
                    }
                    continue;
                }
            };
            for scan in &mut scans[file.results.len()..] {
                if !scan.finished() {
                    scan.partial = true;
                    scan.prefix_incomplete |= scan.keys.len() < scan.offset;
                }
            }
            for (scan, result) in scans.iter_mut().zip(file.results) {
                if scan.finished() {
                    continue;
                }
                match result.and_then(|r| scan.append(target, &file.text, r)) {
                    Ok(more) => scan.more |= more,
                    Err(error) => scan.skip(target, &error, scope.single),
                }
            }
        }
    }
    if budget.is_cancelled() {
        return Err("Search cancelled.".into());
    }
    Ok(())
}
