//! Per-query match accumulator, truncation accounting, and result finalization.

mod definition_body;

use super::discover::TargetFile;
use super::matcher::trim_lines_to_matches;
use crate::ast::ast_filter::{AstCaches, AstPostprocessStats, count_defs_and_refs};
use crate::parse::types::{
    DIR_PER_FILE_CAP, FileMatches, OutputMode, QueryBudget, SearchLine, SearchQuery, SkipTracker,
    TextSearchResult,
};
pub(super) use definition_body::DefinitionScan;
use definition_body::{DefinitionFile, DefinitionMatches, DefinitionPage};
use std::path::PathBuf;

#[derive(Debug, Default)]
pub(crate) struct ScanStats {
    pub ast: AstPostprocessStats,
    pub definition_page: Option<DefinitionPage>,
    pub missing_grammars: std::collections::BTreeSet<&'static str>,
}

pub(crate) struct MatchedFileOutcome {
    pub(crate) rel_file: String,
    pub(crate) abs_path: PathBuf,
    pub(crate) lines: Vec<SearchLine>,
    pub(crate) count: usize,
    pub(crate) file_truncated: bool,
    pub(crate) source_rev: String,
    pub(crate) filtered_noise: usize,
    pub(crate) noise_unavailable: bool,
    pub(crate) filtered_defs: usize,
    pub(crate) filtered_refs: usize,
    pub(crate) kept_defs: usize,
    pub(crate) kept_refs: usize,
}

pub(crate) enum FileScanOutcome {
    Matched(Box<MatchedFileOutcome>),
    Definitions(Box<DefinitionFile>),
    NoMatch,
    BinarySkip,
    Oversized(String),
    EncodingSkip(String),
    MissingGrammar(&'static str),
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
            source_rev: String::new(),
            filtered_noise: 0,
            noise_unavailable: false,
            filtered_defs: 0,
            filtered_refs: 0,
            kept_defs: 0,
            kept_refs: 0,
        }))
    }
}

pub(crate) struct QueryAccumulator<'a> {
    pub(crate) query: &'a SearchQuery,
    caches: &'a AstCaches,
    budget: &'a QueryBudget,
    definitions: DefinitionMatches,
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
    missing_grammars: std::collections::BTreeSet<&'static str>,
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
        caches: &'a AstCaches,
        budget: &'a QueryBudget,
        is_file_target: bool,
        post_per_file_cap: usize,
        run_enclosing: bool,
        skips: SkipTracker,
    ) -> Self {
        let has_ast_filters = query.has_ast_filters() || query.definition_body;
        let summary_like = query.output_mode.is_summary_like();
        let is_aggregate_summary = query.output_mode.is_aggregate();
        let needs_count_enclosing = query.output_mode == OutputMode::Count && query.enclosing;
        Self {
            query,
            caches,
            budget,
            definitions: DefinitionMatches::default(),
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
            missing_grammars: Default::default(),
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
        self.ast_stats.unfiltered_noise_files += usize::from(m.noise_unavailable);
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
            FileScanOutcome::MissingGrammar(name) => {
                self.missing_grammars.insert(name);
            }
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
            FileScanOutcome::Definitions(file) => {
                self.saw_raw_match = true;
                self.ast_stats.unfiltered_noise_files += usize::from(file.noise_unavailable);
                self.ast_stats.filtered_noise += file.filtered.0;
                self.ast_stats.filtered_defs += file.filtered.1;
                self.ast_stats.filtered_refs += file.filtered.2;
                // A reference filling the current window cannot end discovery: later
                // files may contain a higher-priority definition.
                self.definitions.push(
                    *file,
                    self.query,
                    self.is_file_target,
                    &mut self.omitted_names,
                );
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
                        || (self.query.output_mode == OutputMode::Summary
                            && !self.has_ast_filters
                            && self.query.enclosing);
                    self.files.push(FileMatches {
                        file: m.rel_file,
                        source_rev: m.source_rev,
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
                        source_rev: m.source_rev,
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
            FileScanOutcome::MissingGrammar(name) => {
                self.missing_grammars.insert(name);
            }
            FileScanOutcome::Unreadable(s) => self.skips.record_unreadable(s),
            FileScanOutcome::TimedOut => self.probe_incomplete = true,
            FileScanOutcome::Cancelled => self.cancelled = true,
            FileScanOutcome::NoMatch
            | FileScanOutcome::Matched(_)
            | FileScanOutcome::Definitions(_) => {}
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
    ) -> (TextSearchResult, ScanStats) {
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
                ScanStats {
                    ast: if self.has_ast_filters {
                        self.ast_stats
                    } else {
                        AstPostprocessStats::default()
                    },
                    definition_page: None,
                    missing_grammars: self.missing_grammars,
                },
            );
        }

        let content_truncated = self.truncated || self.any_file_truncated || discovery_truncated;
        let content_lower_bound =
            discovery_truncated || self.scan_timed_out || self.probe_incomplete;
        let total_matched_files = (content_truncated
            && (!self.omitted_names.is_empty() || content_lower_bound))
            .then_some(self.files.len() + self.omitted_names.len());

        let mut result = TextSearchResult {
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
        };
        let definition_page = self.query.definition_body.then(|| {
            self.definitions.finish(
                self.query,
                self.is_file_target,
                self.caches,
                self.budget,
                &mut result,
            )
        });
        if self.has_ast_filters && self.run_enclosing && self.saw_raw_match {
            self.ast_stats.has_enclosing = true;
            (self.ast_stats.total_defs, self.ast_stats.total_refs) =
                count_defs_and_refs(&result.files);
        }
        (
            result,
            ScanStats {
                ast: self.ast_stats,
                missing_grammars: self.missing_grammars,
                definition_page,
            },
        )
    }
}
