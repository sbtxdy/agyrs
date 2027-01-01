//! Definition previews need a stable prefix across files and across pages. Keep
//! at most one result window per priority, even for very common references.

use crate::ast::ast_filter::AstBatchFilter;
use crate::ast::{AstCaches, AstFileEntry, AstSource, AstSourceVersion};
use crate::parse::types::{
    DIR_PER_FILE_CAP, EnclosingTag, FileMatches, QueryBudget, SearchLine, SearchQuery, SortBy,
    TextSearchResult, is_non_prod_path,
};
use crate::pattern::SpanRegex;
use crate::scan::discover::TargetFile;
use crate::scan::matcher::LineCollectSink;
use grep_searcher::{Searcher, Sink, SinkMatch};
use serde_json::Value;
use std::cell::OnceCell;
use std::sync::Arc;

#[cfg(test)]
#[path = "../../tests/definition_body.rs"]
mod tests;

const PRODUCTION_DEF: usize = 0;
const PRODUCTION_IMPL: usize = 1;
const TEST_DEF: usize = 2;
const TEST_IMPL: usize = 3;
const REFERENCE: usize = 4;
const PRIORITIES: usize = REFERENCE + 1;
const MATCH_BATCH: usize = 256;

#[derive(Debug)]
pub(crate) struct DefinitionPage {
    pub cursor: Result<Option<Value>, &'static str>,
    pub capped: bool,
}

pub(crate) struct DefinitionFile {
    file: FileMatches,
    source: Option<AstSource>,
    groups: [Vec<SearchLine>; PRIORITIES],
    pub filtered: (usize, usize, usize),
    pub noise_unavailable: bool,
}

/// Borrow the AST only while classifying this file. A fused scan shares the cell
/// for this decoded snapshot and releases it before moving to the next file.
pub(crate) struct DefinitionScan<'a> {
    result: DefinitionFile,
    entry: &'a AstFileEntry,
    filter: &'a AstBatchFilter<'a>,
    query: &'a SearchQuery,
    budget: &'a QueryBudget,
    non_prod: bool,
}

impl<'a> DefinitionScan<'a> {
    pub fn new(
        target: &TargetFile,
        content: &str,
        seed: Option<(AstSourceVersion, &Arc<str>)>,
        shared: &'a OnceCell<(AstFileEntry, bool)>,
        filter: &'a AstBatchFilter<'a>,
        query: &'a SearchQuery,
        budget: &'a QueryBudget,
    ) -> Self {
        let (entry, supported) = shared.get_or_init(|| {
            let (text, version) = match seed {
                Some((version, text)) => (Arc::clone(text), Some(version)),
                None => (Arc::from(content), None),
            };
            filter.snapshot_entry(&target.abs, text, version)
        });
        Self {
            result: DefinitionFile {
                file: FileMatches {
                    file: target.rel.clone(),
                    abs_path: target.abs.clone(),
                    source_rev: String::new(),
                    lines: Vec::new(),
                    count: 0,
                },
                source: None,
                groups: Default::default(),
                filtered: (0, 0, 0),
                noise_unavailable: filter.noise_unavailable(&target.abs, content, *supported),
            },
            entry,
            filter,
            query,
            budget,
            non_prod: is_non_prod_path(&target.rel),
        }
    }

    fn stopped(&self) -> bool {
        self.budget.is_cancelled() || self.budget.is_expired()
    }

    fn collect(&mut self, lines: &mut Vec<SearchLine>) {
        let result = &mut self.result;
        let mut inline_tests = Vec::new();
        let (noise, defs, refs) =
            self.filter
                .filter_snapshot(&result.file.abs_path, self.entry, lines, false, |line| {
                    inline_tests.push(line)
                });
        result.filtered.0 += noise;
        result.filtered.1 += defs;
        result.filtered.2 += refs;
        for line in lines.drain(..).filter(|line| line.is_match) {
            result.file.count += 1;
            let priority = if let Some(EnclosingTag::Def { kind, .. }) = &line.annotation {
                let test = self.non_prod || inline_tests.binary_search(&line.line_number).is_ok();
                match (test, kind.as_str()) {
                    (false, "impl") => PRODUCTION_IMPL,
                    (false, _) => PRODUCTION_DEF,
                    (true, "impl") => TEST_IMPL,
                    (true, _) => TEST_DEF,
                }
            } else {
                REFERENCE
            };
            if result.groups[priority].len() < self.query.max_results {
                result.groups[priority].push(line);
            }
        }
    }

    pub fn finish(mut self, compute: impl FnOnce() -> String) -> DefinitionFile {
        if self.result.file.count > 0 {
            if self.query.result_page.is_some() {
                self.result.file.source_rev = compute();
            }
            if self.query.context_lines > 0 || self.result.has_definitions() {
                self.result.source = self.entry.snapshot();
                if self.query.context_lines == 0 {
                    self.entry.mark_forwarders(
                        &self.result.file.abs_path,
                        self.result.groups[..REFERENCE].iter_mut().flatten(),
                    );
                }
            }
        }
        self.result
    }

    pub fn scan_lines(
        &mut self,
        searcher: &mut Searcher,
        content: &str,
        sink: LineCollectSink<'_>,
    ) -> std::io::Result<bool> {
        let matcher = sink.matcher;
        let mut ranked = DefinitionSink {
            scan: self,
            inner: sink,
        };
        searcher.search_slice(matcher, content.as_bytes(), &mut ranked)?;
        if !ranked.inner.lines.is_empty() && !ranked.scan.stopped() {
            ranked.scan.collect(&mut ranked.inner.lines);
        }
        Ok(ranked.inner.match_count != 0 || ranked.inner.cancelled)
    }

    /// Group whole-source regex spans by line like scan_multiline_content, flushing
    /// only at line boundaries so extra spans survive noise and role filtering.
    pub fn scan_multiline(&mut self, content: &str, regex: &SpanRegex) -> bool {
        let mut pending: Vec<SearchLine> = Vec::new();
        let mut previous_end = None;
        let mut spans = regex
            .spans(content)
            .filter(|&(start, end)| {
                if start == end
                    && (previous_end == Some(start)
                        || (content[..start].ends_with('\r') && content[start..].starts_with('\n')))
                {
                    return false;
                }
                previous_end = Some(end);
                true
            })
            .peekable();
        let mut offset = 0;
        for (index, row) in content.split_inclusive('\n').enumerate() {
            if spans.peek().is_none() {
                break;
            }
            if index.is_multiple_of(MATCH_BATCH) && self.stopped() {
                return true;
            }
            let raw = row.strip_suffix('\n').unwrap_or(row);
            let text = raw.strip_suffix('\r').unwrap_or(raw);
            let mut first = None;
            let mut extra = Vec::new();
            while let Some(&(start, end)) = spans.peek() {
                if start > offset + raw.len() {
                    break;
                }
                let span = (
                    start.saturating_sub(offset).min(text.len()),
                    end.saturating_sub(offset).min(text.len()),
                );
                if first.is_none() {
                    first = Some(span);
                } else {
                    extra.push(span);
                    if extra.len().is_multiple_of(MATCH_BATCH) && self.stopped() {
                        return true;
                    }
                }
                if end > offset + row.len() {
                    break;
                }
                spans.next();
            }
            if first.is_some() {
                pending.push(SearchLine::matched(index + 1, text.into(), first, extra));
                if pending.len() >= MATCH_BATCH {
                    self.collect(&mut pending);
                }
            }
            offset += row.len();
        }
        if !pending.is_empty() && !self.stopped() {
            self.collect(&mut pending);
        }
        self.result.file.count != 0 || self.result.filtered != (0, 0, 0) || self.stopped()
    }
}

// Reuse the ordinary sink's byte spans and cancellation checks. Materialize
// context only after selection so a dense file cannot fill RAM with references.
struct DefinitionSink<'a, 'q, 'm> {
    scan: &'a mut DefinitionScan<'q>,
    inner: LineCollectSink<'m>,
}

impl Sink for DefinitionSink<'_, '_, '_> {
    type Error = std::io::Error;

    fn matched(&mut self, searcher: &Searcher, mat: &SinkMatch<'_>) -> std::io::Result<bool> {
        if !self.inner.matched(searcher, mat)? {
            return Ok(false);
        }
        if self.inner.lines.len() >= MATCH_BATCH {
            if self.scan.stopped() {
                return Ok(false);
            }
            self.scan.collect(&mut self.inner.lines);
        }
        Ok(true)
    }
}

impl DefinitionFile {
    fn has_definitions(&self) -> bool {
        self.groups[..REFERENCE]
            .iter()
            .any(|group| !group.is_empty())
    }
}

#[derive(Default)]
pub(crate) struct DefinitionMatches {
    files: Vec<DefinitionFile>,
    counts: [usize; PRIORITIES],
    eligible: usize,
}

impl DefinitionMatches {
    pub fn push(
        &mut self,
        mut candidate: DefinitionFile,
        query: &SearchQuery,
        single: bool,
        omitted: &mut Vec<String>,
    ) {
        let mut room = if single { usize::MAX } else { DIR_PER_FILE_CAP };
        self.eligible += candidate.file.count.min(room);
        for (group, count) in candidate.groups.iter_mut().zip(&mut self.counts) {
            let eligible = group.len().min(room);
            room -= eligible;
            group.truncate(eligible.min(query.max_results - *count));
            *count += group.len();
        }
        if candidate.groups.iter().any(|group| !group.is_empty()) {
            if query.context_lines == 0 && !candidate.has_definitions() {
                candidate.source = None;
            }
            self.files.push(candidate);
        } else if candidate.file.count > 0 {
            omitted.push(candidate.file.file);
        }
    }

    pub fn finish(
        mut self,
        query: &SearchQuery,
        single: bool,
        caches: &AstCaches,
        budget: &QueryBudget,
        result: &mut TextSearchResult,
    ) -> DefinitionPage {
        // Discovery already establishes file order (including mtime tie-breaks).
        // Only the default path order permits definitions to jump across files.
        let mut ordered = Vec::with_capacity(self.counts.iter().sum());
        for (index, candidate) in self.files.iter_mut().enumerate() {
            for (priority, group) in candidate.groups.iter_mut().enumerate() {
                ordered.extend(group.drain(..).map(|line| (priority, index, line)));
            }
        }
        if query.sort_by == SortBy::Path {
            ordered.sort_by_key(|(priority, _, _)| *priority);
        }
        ordered.truncate(query.max_results);
        let capped = self.eligible > ordered.len();
        let mut offset = 0;
        let mut cursor = if let Some(page) = &query.result_page {
            offset = page.offset;
            let keys = ordered
                .iter()
                .map(|(_, idx, line)| {
                    let file = &self.files[*idx].file;
                    (
                        file.file.as_str(),
                        file.source_rev.as_str(),
                        line.line_number,
                    )
                })
                .collect::<Vec<_>>();
            let partial = result.budget_exceeded
                || result.discovery_truncated
                || result.total_matched_files_lower_bound
                || result.skip_notes.unreachable_dirs > 0
                || result.skip_notes.skipped_errors > 0;
            let missing_revision = keys.iter().any(|(_, rev, _)| rev.is_empty());
            page.cursor(&keys, partial || missing_revision, capped, None)
        } else {
            Ok(None)
        };
        result.total_matches = ordered.len().saturating_sub(offset);
        let mut prefix_counts = vec![0; self.files.len()];
        let mut first_hit = vec![usize::MAX; self.files.len()];
        for (rank, (_, index, line)) in ordered.into_iter().enumerate() {
            prefix_counts[index] += 1;
            if rank >= offset {
                first_hit[index] = first_hit[index].min(rank);
                self.files[index].file.lines.push(line);
            }
        }
        let matched_files = self.files.len() + result.omitted_files.len();
        let mut files = Vec::new();
        for (index, candidate) in self.files.into_iter().enumerate() {
            let mut file = candidate.file;
            if prefix_counts[index] == 0 {
                result.omitted_files.push(file.file);
                continue;
            }
            if !single && prefix_counts[index] == DIR_PER_FILE_CAP && file.count > DIR_PER_FILE_CAP
            {
                result.per_file_cap_files.push(file.file.clone());
            }
            if file.lines.is_empty() {
                continue;
            }
            file.count = file.lines.len();
            file.lines.sort_unstable_by_key(|line| line.line_number);
            if let Some(source) = candidate.source {
                if query.context_lines > 0
                    && !add_context(&mut file.lines, &source.text, query.context_lines, budget)
                {
                    result.budget_exceeded = true;
                }
                if file
                    .lines
                    .iter()
                    .any(|line| line.annotation.as_ref().is_some_and(EnclosingTag::is_def))
                {
                    caches.seed(&file.abs_path, query.encoding, source);
                }
            }
            files.push((first_hit[index], file));
        }
        if query.sort_by == SortBy::Path {
            files.sort_unstable_by_key(|(rank, _)| *rank);
        }
        result.files = files.into_iter().map(|(_, file)| file).collect();
        result.truncated |= capped || !result.per_file_cap_files.is_empty();
        if !result.omitted_files.is_empty() || result.total_matched_files_lower_bound {
            result.total_matched_files = Some(matched_files);
        }
        if budget.is_cancelled() {
            cursor = Err("Search cancelled.");
        } else if result.budget_exceeded || budget.is_expired() {
            result.budget_exceeded = true;
            result.truncated = true;
            cursor = if offset > 0 {
                Err(crate::parse::paging::STALE_PAGE)
            } else {
                Ok(None)
            };
        }
        DefinitionPage { cursor, capped }
    }
}

fn add_context(
    lines: &mut Vec<SearchLine>,
    source: &str,
    radius: usize,
    budget: &QueryBudget,
) -> bool {
    let mut matches = std::mem::take(lines).into_iter().peekable();
    let mut through = 0;
    for (index, text) in source.lines().enumerate() {
        if index.is_multiple_of(MATCH_BATCH) && (budget.is_cancelled() || budget.is_expired()) {
            lines.extend(matches);
            return false;
        }
        let number = index + 1;
        if matches
            .peek()
            .is_some_and(|line| line.line_number == number)
        {
            lines.extend(matches.next());
            through = number + radius;
        } else if number <= through
            || matches
                .peek()
                .is_some_and(|line| line.line_number <= number + radius)
        {
            lines.push(SearchLine::context(number, text.into()));
        } else if matches.peek().is_none() {
            break;
        }
    }
    lines.extend(matches);
    true
}
