//! Count lines matching multiple case-sensitive literals in one decoded file scan.
use super::discover::TargetFile;
use super::engine::FileScanOutcome;
use crate::parse::types::{
    MAX_QUERIES_PER_CALL, OutputMode, QueryBudget, SearchQuery, SearchQueryType,
};
use aho_corasick::AhoCorasick;

// Small source files did not amortize grouped matching against the existing grep path.
pub(super) const MIN_FUSED_COUNT_BYTES: usize = 128 * 1024;

pub(crate) struct LiteralCounts {
    matcher: AhoCorasick,
    query_slots: Vec<usize>,
    eligible: u32,
}

impl LiteralCounts {
    pub(crate) fn build<'a>(queries: impl Iterator<Item = &'a SearchQuery>) -> Option<Self> {
        let (query_slots, patterns): (Vec<_>, Vec<_>) = queries
            .enumerate()
            .filter(|(_, q)| {
                q.query_type == SearchQueryType::Text
                    && q.output_mode == OutputMode::Count
                    && q.case_sensitive
                    && !q.multiline
                    && !q.word_boundary
                    && !q.enclosing
                    && !q.has_ast_filters()
                    && !q.pattern.is_empty()
                    && !q.pattern.contains(['\r', '\n', '\0'])
            })
            .map(|(slot, q)| (slot, q.pattern.as_str()))
            .unzip();
        if query_slots.len() < 2 {
            return None;
        }
        let eligible = query_slots
            .iter()
            .fold(0u32, |bits, &slot| bits | (1 << slot));
        Some(Self {
            matcher: AhoCorasick::new(patterns).ok()?,
            query_slots,
            eligible,
        })
    }

    /// Return the mask handled here. A late NUL needs grep-searcher's binary semantics.
    pub(crate) fn scan(
        &self,
        target: &TargetFile,
        content: &str,
        wanted: u32,
        budget: &QueryBudget,
        out: &mut Vec<(usize, bool, FileScanOutcome)>,
    ) -> u32 {
        let mask = self.eligible & wanted;
        if mask.count_ones() < 2 || content.contains('\0') {
            return 0;
        }
        // Overlapping matches arrive in end-offset order. Only look for the end of
        // a line when it actually matched, and count each query once on that line.
        let mut counts = [0usize; MAX_QUERIES_PER_CALL];
        let mut line_end = 0;
        let mut seen = 0u32;
        for (i, m) in self.matcher.find_overlapping_iter(content).enumerate() {
            if i % 1024 == 0 {
                if budget.is_cancelled() || budget.is_expired() {
                    break;
                }
                // Dense overlaps enumerate many events on a line that grep can skip.
                // Nothing is emitted until this file's counts have been finalized.
                if i > m.end() / 4 {
                    return 0;
                }
            }
            let slot = self.query_slots[m.pattern().as_usize()];
            let bit = 1 << slot;
            if mask & bit == 0 {
                continue;
            }
            if m.end() > line_end {
                line_end = content[m.end()..]
                    .find('\n')
                    .map_or(content.len(), |n| m.end() + n);
                seen = 0;
            }
            if seen & bit == 0 {
                counts[slot] += 1;
                seen |= bit;
            }
        }
        let cancelled = budget.is_cancelled();
        let expired = budget.is_expired();
        for &slot in &self.query_slots {
            if mask & (1 << slot) == 0 {
                continue;
            }
            let result = if cancelled {
                FileScanOutcome::Cancelled
            } else if expired {
                FileScanOutcome::TimedOut
            } else if counts[slot] > 0 {
                FileScanOutcome::counted(target, counts[slot])
            } else {
                continue;
            };
            out.push((slot, false, result));
        }
        mask
    }
}
