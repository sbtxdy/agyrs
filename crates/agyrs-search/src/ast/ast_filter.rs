//! AST-assisted noise filtering (`exclude_comments`, `exclude_strings`) and `enclosing_role` filtering.

pub use super::AstCaches;
use super::enclosing::{annotate_enclosing_matches, build_query_line_regex, classify_matched_line};
use super::{AstFileEntry, AstSourceVersion, LineNoise};
use crate::parse::types::{
    EnclosingRole, FileMatches, OutputMode, SearchLine, SearchQuery, TextSearchResult,
};
use crate::pattern::SpanRegex;
use agyrs_core::AstAnalyzer;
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
    pub unfiltered_noise_files: usize,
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

fn keep_match_line_after_noise(
    line: &mut SearchLine,
    noise: &LineNoise,
    line_regex: Option<&SpanRegex>,
) -> bool {
    let len = line.text.len();
    let primary = line
        .match_start
        .zip(line.match_end)
        .filter(|&(s, e)| s <= e && e <= len);
    let mut has_bounds = primary.is_some();
    let mut kept = primary.filter(|&(s, e)| !noise.covers(s, e));

    // Single-line scans record just the first hit, so a later one can save
    // the line. Multiline hits have their own offsets and never rescan text.
    if kept.is_none()
        && let Some(re) = line_regex
    {
        kept = re.spans(&line.text).find(|&(s, e)| {
            has_bounds = true;
            !noise.covers(s, e)
        });
    }

    // Even when the first hit survives, excluded extras must not influence
    // the definition/reference classification of a grouped content line.
    line.extra_match_spans.retain(|&(s, e)| {
        if s > e || e > len {
            return false;
        }
        has_bounds = true;
        if noise.covers(s, e) {
            return false;
        }
        if kept.is_none() {
            kept = Some((s, e));
            return false;
        }
        true
    });
    if let Some((s, e)) = kept {
        line.match_start = Some(s);
        line.match_end = Some(e);
        true
    } else {
        !has_bounds
    }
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
    run_noise: bool,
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
        let line_regex = (run_noise || run_enclosing)
            .then(|| build_query_line_regex(query, run_noise))
            .flatten();
        Self {
            query,
            analyzer,
            caches,
            run_enclosing,
            run_noise,
            line_regex,
        }
    }

    pub(crate) fn run_enclosing(&self) -> bool {
        self.run_enclosing
    }

    pub(crate) fn noise_unavailable(&self, path: &Path, source: &str, supported: bool) -> bool {
        self.run_noise && (!supported || !self.analyzer.supports_noise_filter(path, source))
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
    ) -> (AstFileEntry, bool) {
        let entry = AstFileEntry::seeded(self.caches.workspace_engine, text, version);
        let supported = self.analyzer.is_supported_path(abs_path);
        if !supported {
            let _ = entry.noise.set(Arc::from([]));
            let _ = entry.symbols.set(None);
        }
        (entry, supported)
    }

    pub(crate) fn filter_snapshot(
        &self,
        abs_path: &Path,
        entry: &AstFileEntry,
        lines: &mut Vec<SearchLine>,
        keep_as_context: bool,
        mut inline_test_def: impl FnMut(usize),
    ) -> (usize, usize, usize) {
        if !lines.iter().any(|l| l.is_match) {
            return (0, 0, 0);
        }
        if self.run_noise && self.run_enclosing {
            entry.prefetch_noise_and_symbols(abs_path, self.query.encoding, self.analyzer);
        }
        let noise_spans = self
            .run_noise
            .then(|| entry.noise_spans(abs_path, self.query.encoding, self.analyzer));
        let loaded_symbols = self
            .run_enclosing
            .then(|| entry.symbols(abs_path, self.query.encoding, self.analyzer))
            .flatten();
        let classify = self.run_enclosing
            && (loaded_symbols.is_some() || !self.analyzer.is_supported_path(abs_path));
        let symbols = loaded_symbols.as_deref().unwrap_or(&[]);
        let mut noise = LineNoise::default();
        let (mut f_noise, mut f_defs, mut f_refs) = (0, 0, 0);
        lines.retain_mut(|line| {
            if !line.is_match {
                return true;
            }
            if let Some(spans) = &noise_spans {
                noise.select(spans, line.line_number, self.query);
            }
            let keep = if !noise.ranges.is_empty()
                && !keep_match_line_after_noise(line, &noise, self.line_regex.as_ref())
            {
                f_noise += 1;
                false
            } else if classify {
                let definition = classify_matched_line(
                    line,
                    symbols,
                    self.query,
                    self.line_regex.as_ref(),
                    &noise,
                );
                if definition.is_some_and(|symbol| symbol.inline_test) {
                    inline_test_def(line.line_number);
                }
                match (self.query.enclosing_role, definition.is_some()) {
                    (EnclosingRole::Def, false) => {
                        f_refs += 1;
                        false
                    }
                    (EnclosingRole::Ref, true) => {
                        f_defs += 1;
                        false
                    }
                    _ => true,
                }
            } else {
                true
            };
            if !keep && keep_as_context {
                downgrade_match_to_context(line);
            }
            keep || keep_as_context
        });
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
