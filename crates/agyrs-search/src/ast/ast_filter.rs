//! AST-assisted noise filtering (`exclude_comments`, `exclude_strings`) and `enclosing_role` filtering.

pub use super::AstCaches;
use super::enclosing::{annotate_enclosing_matches, build_query_line_regex, classify_matched_line};
use super::line_noise_slice;
use super::{AstFileEntry, AstSourceVersion};
use crate::parse::types::{
    EnclosingRole, FileMatches, OutputMode, SearchLine, SearchQuery, TextSearchResult,
};
use crate::pattern::SpanRegex;
use agyrs_core::{AstAnalyzer, NoiseKind, NoiseSpan};
use std::path::Path;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, Default)]
pub struct AstPostprocessStats {
    pub has_enclosing: bool,
    pub total_defs: usize,
    pub total_refs: usize,
    pub filtered_defs: usize,
    pub filtered_refs: usize,
    pub filtered_noise: usize,
}

impl AstPostprocessStats {
    pub fn format_header_suffix(&self) -> String {
        let mut filtered_parts = Vec::new();
        if self.filtered_defs > 0 {
            filtered_parts.push(format!("{} def", self.filtered_defs));
        }
        if self.filtered_refs > 0 {
            filtered_parts.push(format!("{} ref", self.filtered_refs));
        }
        if self.filtered_noise > 0 {
            filtered_parts.push(format!("{} noise", self.filtered_noise));
        }
        match (self.has_enclosing, filtered_parts.is_empty()) {
            (true, true) => format!(" ({} def, {} ref)", self.total_defs, self.total_refs),
            (true, false) => format!(
                " ({} def, {} ref; filtered {})",
                self.total_defs,
                self.total_refs,
                filtered_parts.join(", ")
            ),
            (false, false) => format!(" (filtered {})", filtered_parts.join(", ")),
            (false, true) => String::new(),
        }
    }
}

struct LineMatchScanner {
    regex: Option<SpanRegex>,
}

impl LineMatchScanner {
    fn from_query(query: &SearchQuery) -> Self {
        Self {
            regex: build_query_line_regex(query, true),
        }
    }

    fn find_all_spans(&self, line_text: &str) -> Vec<(usize, usize)> {
        self.regex
            .as_ref()
            .map(|re| re.spans(line_text).collect())
            .unwrap_or_default()
    }
}

fn is_noise_kind_excluded(kind: NoiseKind, query: &SearchQuery) -> bool {
    match kind {
        NoiseKind::Comment => query.exclude_comments,
        NoiseKind::StringLiteral => query.exclude_strings,
    }
}

fn is_span_covered_by_noise(
    m_start: usize,
    m_end: usize,
    line_noise: &[NoiseSpan],
    query: &SearchQuery,
) -> bool {
    if m_start == m_end {
        return line_noise.iter().any(|span| {
            is_noise_kind_excluded(span.kind, query)
                && span.start_byte < span.end_byte
                && span.start_byte <= m_start
                && m_start < span.end_byte
        });
    }
    let mut covered_until = m_start;
    for span in line_noise {
        if !is_noise_kind_excluded(span.kind, query)
            || span.start_byte >= span.end_byte
            || span.end_byte <= covered_until
        {
            continue;
        }
        if span.start_byte > covered_until {
            return false;
        }
        covered_until = covered_until.max(span.end_byte);
        if covered_until >= m_end {
            return true;
        }
    }
    covered_until >= m_end
}

fn keep_match_line_after_noise(
    line: &mut SearchLine,
    line_noise: &[NoiseSpan],
    query: &SearchQuery,
    scanner: &LineMatchScanner,
) -> bool {
    // Fast path: if the primary recorded match span is already valid and outside excluded noise
    // (the common case for real code matches on lines with trailing comments), skip re-running regex.
    if let (Some(s), Some(e)) = (line.match_start, line.match_end)
        && s <= e
        && e <= line.text.len()
        && !is_span_covered_by_noise(s, e, line_noise, query)
    {
        return true;
    }

    let matches = scanner.find_all_spans(&line.text);
    if !matches.is_empty() {
        for (m_start, m_end) in matches {
            if !is_span_covered_by_noise(m_start, m_end, line_noise, query) {
                line.match_start = Some(m_start);
                line.match_end = Some(m_end);
                return true;
            }
        }
        return false;
    }

    if let (Some(s), Some(e)) = (line.match_start, line.match_end) {
        let mut saw_valid_bounds = false;
        let mut chosen = None;
        for (m_start, m_end) in
            std::iter::once((s, e)).chain(line.extra_match_spans.iter().copied())
        {
            if m_start <= m_end && m_end <= line.text.len() {
                saw_valid_bounds = true;
                if !is_span_covered_by_noise(m_start, m_end, line_noise, query) {
                    chosen = Some((m_start, m_end));
                    break;
                }
            }
        }
        if saw_valid_bounds {
            return match chosen {
                Some((m_start, m_end)) => {
                    line.match_start = Some(m_start);
                    line.match_end = Some(m_end);
                    line.extra_match_spans.retain(|&(es, ee)| {
                        (es, ee) != (m_start, m_end)
                            && es <= ee
                            && ee <= line.text.len()
                            && !is_span_covered_by_noise(es, ee, line_noise, query)
                    });
                    true
                }
                None => false,
            };
        }
    }
    true
}

pub(crate) fn count_defs_and_refs_in_lines(lines: &[SearchLine]) -> (usize, usize) {
    let (mut defs, mut refs) = (0usize, 0usize);
    for line in lines.iter().filter(|l| l.is_match) {
        if line
            .annotation
            .as_ref()
            .is_some_and(crate::parse::types::EnclosingTag::is_def)
        {
            defs += 1;
        } else {
            refs += 1;
        }
    }
    (defs, refs)
}

pub(crate) fn count_defs_and_refs(files: &[FileMatches]) -> (usize, usize) {
    files.iter().fold((0, 0), |(d, r), fm| {
        let (fd, fr) = count_defs_and_refs_in_lines(&fm.lines);
        (d + fd, r + fr)
    })
}

pub(crate) struct AstBatchFilter<'a> {
    query: &'a SearchQuery,
    analyzer: &'a dyn AstAnalyzer,
    caches: &'a AstCaches,
    run_enclosing: bool,
    scanner: Option<LineMatchScanner>,
    line_regex: Option<SpanRegex>,
}

fn downgrade_match_to_context(line: &mut SearchLine) {
    line.is_match = false;
    line.match_start = None;
    line.match_end = None;
    line.extra_match_spans.clear();
    line.annotation = None;
    line.definition = None;
}

impl<'a> AstBatchFilter<'a> {
    pub(crate) fn for_scan(
        query: &'a SearchQuery,
        analyzer: &'a dyn AstAnalyzer,
        caches: &'a AstCaches,
    ) -> Option<Self> {
        (query.has_ast_filters() || query.definition_body)
            .then(|| Self::new(query, analyzer, caches))
    }

    pub(crate) fn new(
        query: &'a SearchQuery,
        analyzer: &'a dyn AstAnalyzer,
        caches: &'a AstCaches,
    ) -> Self {
        let run_noise = query.exclude_comments || query.exclude_strings;
        let run_enclosing = (query.enclosing
            && matches!(
                query.output_mode,
                OutputMode::Content | OutputMode::Count | OutputMode::Summary
            ))
            || query.enclosing_role != EnclosingRole::All;
        let scanner = run_noise.then(|| LineMatchScanner::from_query(query));
        let line_regex = run_enclosing
            .then(|| {
                scanner
                    .as_ref()
                    .and_then(|s| s.regex.clone())
                    .or_else(|| build_query_line_regex(query, false))
            })
            .flatten();
        Self {
            query,
            analyzer,
            caches,
            run_enclosing,
            scanner,
            line_regex,
        }
    }

    pub(crate) fn run_enclosing(&self) -> bool {
        self.run_enclosing
    }

    pub(crate) fn filter_file_lines(
        &self,
        abs_path: &Path,
        lines: &mut Vec<SearchLine>,
        keep_as_context: bool,
    ) -> (usize, usize, usize) {
        let entry = self.caches.entry(abs_path, self.query.encoding);
        self.filter_snapshot(abs_path, &entry, lines, keep_as_context, |_| {})
    }

    /// Construct a transient entry for the exact source being filtered. Its
    /// caller chooses which snapshots to pin for a subsequent preview.
    pub(crate) fn snapshot_entry(
        &self,
        abs_path: &Path,
        text: Arc<str>,
        version: Option<AstSourceVersion>,
    ) -> AstFileEntry {
        let entry = AstFileEntry::seeded(self.caches.workspace_engine, text, version);
        if !self.analyzer.is_supported_path(abs_path) {
            let _ = entry.noise.set(Arc::from([]));
            let _ = entry.symbols.set(None);
        }
        entry
    }

    pub(crate) fn filter_snapshot(
        &self,
        abs_path: &Path,
        entry: &AstFileEntry,
        lines: &mut Vec<SearchLine>,
        keep_as_context: bool,
        mut inline_test_def: impl FnMut(usize),
    ) -> (usize, usize, usize) {
        if self.scanner.is_some() && self.run_enclosing {
            entry.prefetch_noise_and_symbols(abs_path, self.query.encoding, self.analyzer);
        }
        let mut f_noise = 0usize;
        if let Some(ref sc) = self.scanner {
            let noise_spans = entry.noise_spans(abs_path, self.query.encoding, self.analyzer);
            if !noise_spans.is_empty() {
                lines.retain_mut(|line| {
                    if !line.is_match {
                        return true;
                    }
                    let spans = line_noise_slice(&noise_spans, line.line_number);
                    if spans.is_empty() {
                        return true;
                    }
                    if keep_match_line_after_noise(line, spans, self.query, sc) {
                        true
                    } else {
                        f_noise += 1;
                        if keep_as_context {
                            downgrade_match_to_context(line);
                            true
                        } else {
                            false
                        }
                    }
                });
            }
        }

        let (mut f_defs, mut f_refs) = (0usize, 0usize);
        if self.run_enclosing && lines.iter().any(|l| l.is_match) {
            let loaded_symbols = entry.symbols(abs_path, self.query.encoding, self.analyzer);
            if loaded_symbols.is_some() || !self.analyzer.is_supported_path(abs_path) {
                let symbols = loaded_symbols.as_deref().unwrap_or(&[]);
                lines.retain_mut(|line| {
                    if !line.is_match {
                        return true;
                    }
                    let definition =
                        classify_matched_line(line, symbols, self.query, self.line_regex.as_ref());
                    if definition.is_some_and(|symbol| symbol.inline_test) {
                        inline_test_def(line.line_number);
                    }
                    let is_def = definition.is_some();
                    match self.query.enclosing_role {
                        EnclosingRole::All => true,
                        EnclosingRole::Def if is_def => true,
                        EnclosingRole::Def => {
                            f_refs += 1;
                            if keep_as_context {
                                downgrade_match_to_context(line);
                                true
                            } else {
                                false
                            }
                        }
                        EnclosingRole::Ref if !is_def => true,
                        EnclosingRole::Ref => {
                            f_defs += 1;
                            if keep_as_context {
                                downgrade_match_to_context(line);
                                true
                            } else {
                                false
                            }
                        }
                    }
                });
            }
        }
        (f_noise, f_defs, f_refs)
    }
}

/// Annotate enclosing symbols for queries without in-loop AST filters (`exclude_*`/`enclosing_role`).
pub fn annotate_enclosing_postpass(
    query: &SearchQuery,
    res: &mut TextSearchResult,
    analyzer: &dyn AstAnalyzer,
    caches: &AstCaches,
) -> AstPostprocessStats {
    let run_enclosing = query.enclosing
        && matches!(
            query.output_mode,
            OutputMode::Content | OutputMode::Count | OutputMode::Summary
        );
    if res.files.is_empty() || !run_enclosing {
        return AstPostprocessStats::default();
    }
    let (total_defs, total_refs) = annotate_enclosing_matches(query, res, analyzer, caches);
    AstPostprocessStats {
        has_enclosing: true,
        total_defs,
        total_refs,
        ..AstPostprocessStats::default()
    }
}
