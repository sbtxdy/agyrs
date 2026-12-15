//! Evidence of source rows delivered in a resident session.
use super::history;
use agyrs_core::encoding::{RequestedEncoding, normalize_crlf_cow};
use agyrs_core::paths::canonicalize_best_effort;
use agyrs_core::rev::content_rev;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

const MAX_RANGES: usize = 128;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Origin {
    ReadSlices,
    Inspect,
    PackContext,
}

impl Origin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadSlices => "read_slices",
            Self::Inspect => "inspect",
            Self::PackContext => "pack_context",
        }
    }
}

#[derive(Clone)]
pub struct Delivery {
    pub lines: usize,
    pub encoding: RequestedEncoding,
    pub origins: BTreeSet<Origin>,
    /// Inclusive, one-based, sorted and coalesced.
    pub ranges: Vec<(usize, usize)>,
    pub truncated: bool,
    pub(super) observed: Instant,
    // (line, start_char, end_char exclusive). MAX is a confirmed line ending.
    fragments: Vec<(usize, usize, usize)>,
}

impl Delivery {
    pub(super) fn new(lines: usize, encoding: RequestedEncoding, origin: Origin) -> Self {
        Self {
            lines,
            encoding,
            origins: BTreeSet::from([origin]),
            ranges: Vec::new(),
            truncated: false,
            observed: Instant::now(),
            fragments: Vec::new(),
        }
    }

    pub(super) fn fragment(&mut self, line: usize, start: usize, end: Option<usize>) {
        self.fragments
            .push((line, start, end.unwrap_or(usize::MAX)));
    }

    pub(super) fn merge(&mut self, previous: &Self) {
        self.origins.extend(&previous.origins);
        self.ranges.extend_from_slice(&previous.ranges);
        self.fragments.extend_from_slice(&previous.fragments);
        self.truncated |= previous.truncated;
    }

    pub(super) fn normalize(&mut self) {
        self.fragments.sort_unstable();
        self.fragments.dedup_by(|next, prev| {
            if next.0 == prev.0 && next.1 <= prev.2 {
                prev.2 = next.2.max(prev.2);
                true
            } else {
                false
            }
        });
        for &(line, start, end) in &self.fragments {
            if start == 0 && end == usize::MAX {
                self.ranges.push((line, line));
            }
        }
        self.ranges.sort_unstable();
        self.ranges.dedup_by(|next, prev| {
            if next.0 <= prev.1.saturating_add(1) {
                prev.1 = next.1.max(prev.1);
                true
            } else {
                false
            }
        });
        self.fragments.retain(|(line, _, _)| {
            !self
                .ranges
                .iter()
                .any(|&(first, last)| (first..=last).contains(line))
        });
        self.truncated |= self.ranges.len() > MAX_RANGES || self.fragments.len() > MAX_RANGES;
        self.ranges.truncate(MAX_RANGES);
        self.fragments.truncate(MAX_RANGES);
    }

    pub fn partial_ranges(&self) -> impl Iterator<Item = (usize, usize, usize)> + '_ {
        self.fragments.iter().copied()
    }
}

pub struct Reading {
    pub path: String,
    pub rev: String,
    pub source: Option<Arc<str>>,
    pub delivery: Delivery,
}

/// Record complete rows against the decoded source used by the renderer.
pub fn record(session: &str, path: &Path, source: &str, start: usize, end: usize, origin: Origin) {
    let session = session.trim();
    if session.is_empty() || !path.is_absolute() || start == 0 || start > end {
        return;
    }
    let source = normalize_crlf_cow(source);
    let lines = source.lines().count();
    if start > lines {
        return;
    }
    let mut delivery = Delivery::new(lines, RequestedEncoding::Auto, origin);
    delivery.ranges.push((start, end.min(lines)));
    let path = canonicalize_best_effort(path);
    let rev = content_rev(&source);
    let snapshot = (source.len() <= history::FILE_CAP).then(|| Arc::from(source.as_ref()));
    history::remember(session, &path, &rev, snapshot, Some(delivery));
}

/// Oldest observation first. Diff-only baselines never enter the reading list.
pub fn recent(session: &str, root: &Path) -> Vec<Reading> {
    history::recent(session.trim(), root)
}
