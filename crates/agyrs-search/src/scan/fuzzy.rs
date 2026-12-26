//! Bounded fuzzy ranking of file names across cold disk walks and indexed catalogs.

use super::discover::DIR_DISCOVERY_MAX_FILES;
use super::glob::prepend_scan_banner;
use super::glob_filter::{parse_glob_filter, resolve_unignored_dirs};
use super::matcher::FileTypeMatcher;
use super::walk::{WalkOptions, WalkResult, walk_files};
use crate::parse::types::{
    DEFAULT_MAX_LINE_CHARS, GlobKind, QueryBudget, SearchBody, abs_posix_display,
    display_path_for_file_target, is_non_prod_path, relative_prefix,
};
use agyrs_core::budget::slice_safe_chars;
use agyrs_core::paths::resolve_checked_path;
use rayon::prelude::*;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};
use std::path::Path;

pub struct FuzzyFileSearch<'a> {
    pub pattern: &'a str,
    pub path: Option<&'a str>,
    pub include_ignored: bool,
    pub max_depth: Option<usize>,
    pub max_results: usize,
}

const SCORE_EXACT: u32 = 1_000;
const SCORE_EXACT_STEM: u32 = 900;
const SCORE_PREFIX: u32 = 750;
const SCORE_WORD_EXACT_TAIL: u32 = 640;
const SCORE_WORD_PREFIX: u32 = 600;
const SCORE_ACRONYM_PREFIX: u32 = 520;
const SCORE_ACRONYM_SUBSTR: u32 = 480;
const SCORE_ACRONYM_SUBSEQ: u32 = 440;
const ACRONYM_SUBSEQ_MAX_EXTRA_WORDS: usize = 2;
const SCORE_SUBSTR: u32 = 400;
const SCORE_SUBSEQ_BASE: u32 = 250;
const SCORE_SUBSEQ_BONUS_MAX: u32 = 100;
const SUBSEQ_DP_CELL_LIMIT: usize = 8_192;
const SUBSEQ_W_BOUNDARY: i32 = 12;
const SUBSEQ_W_CONSEC: i32 = 14;
const SUBSEQ_W_GAP: i32 = 3;
const SEG_DP_CELL_LIMIT: usize = 1_024;
const SEG_ADJACENT_BONUS: i32 = 40;
const SEG_GAP_PENALTY: i32 = 10;
const SEG_MAX_PENALIZED_GAPS: usize = 4;

/// Deterministic multi-tier score for fuzzy path ranking (larger compares better).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct FuzzyScore {
    /// Count of query terms that strongly matched the basename (including tail-on-basename
    /// multi-segment path matches).
    pub(crate) basename_hits: usize,
    /// Aggregate match quality across query terms.
    pub(crate) quality: u32,
    /// Mild tie-break signal: prefer production source paths over test/mock/fixture/example paths
    /// only when primary match quality ties.
    pub(crate) non_test_path: bool,
    /// Shallower path depth (fewer `/` separators) wins ties.
    pub(crate) depth: Reverse<usize>,
    /// Shorter basename wins ties before final display-path lexical order.
    pub(crate) basename_len: Reverse<usize>,
}

#[derive(Default)]
struct MatchText {
    folded: String,
    word_starts: Vec<usize>,
    initials: String,
}

fn initials_byte_limit(text: &str, exclude_extension: bool) -> usize {
    if !exclude_extension {
        return text.len();
    }
    let base_start = text.rfind('/').map_or(0, |i| i + 1);
    let base = &text[base_start..];
    match base.rfind('.') {
        Some(dot) if dot > 0 && dot + 1 < base.len() => base_start + dot,
        _ => text.len(),
    }
}

pub(super) fn starts_word(previous: char, current: char, next: Option<char>) -> bool {
    current.is_alphanumeric()
        && (!previous.is_alphanumeric()
            || (previous.is_lowercase() && current.is_uppercase())
            || (previous.is_uppercase()
                && current.is_uppercase()
                && next.is_some_and(char::is_lowercase))
            || (previous.is_ascii_digit() && current.is_alphabetic())
            || (previous.is_alphabetic() && current.is_ascii_digit()))
}

// Keep the ASCII cases in sync with starts_word, including the split in XMLParser.
fn starts_ascii_word(previous: u8, current: u8, next: Option<&u8>) -> bool {
    current.is_ascii_alphanumeric()
        && (!previous.is_ascii_alphanumeric()
            || (previous.is_ascii_lowercase() && current.is_ascii_uppercase())
            || (previous.is_ascii_uppercase()
                && current.is_ascii_uppercase()
                && next.is_some_and(u8::is_ascii_lowercase))
            || (previous.is_ascii_digit() && current.is_ascii_alphabetic())
            || (previous.is_ascii_alphabetic() && current.is_ascii_digit()))
}

impl MatchText {
    #[cfg(test)]
    fn new(text: &str) -> Self {
        let mut value = Self::default();
        value.reset(text, true);
        value
    }

    fn new_dir_segment(text: &str) -> Self {
        let mut value = Self::default();
        value.reset(text, false);
        value
    }

    fn reset(&mut self, text: &str, exclude_extension: bool) {
        let initials_limit = initials_byte_limit(text, exclude_extension);
        let Self {
            folded,
            word_starts,
            initials,
        } = self;
        folded.clear();
        folded.reserve(text.len());
        word_starts.clear();
        initials.clear();
        if text.is_ascii() {
            let bytes = text.as_bytes();
            let mut previous = b' ';
            for (idx, &ch) in bytes.iter().enumerate() {
                let lower = char::from(ch.to_ascii_lowercase());
                if starts_ascii_word(previous, ch, bytes.get(idx + 1)) {
                    // ASCII case folding preserves byte offsets.
                    word_starts.push(idx);
                    if idx < initials_limit {
                        initials.push(lower);
                    }
                }
                folded.push(lower);
                previous = ch;
            }
            return;
        }
        let mut previous = ' ';
        let mut chars = text.char_indices().peekable();
        while let Some((raw_idx, ch)) = chars.next() {
            let next = chars.peek().map(|&(_, next_ch)| next_ch);
            if starts_word(previous, ch, next) {
                word_starts.push(folded.len());
                if raw_idx < initials_limit {
                    initials.extend(ch.to_lowercase());
                }
            }
            folded.extend(ch.to_lowercase());
            previous = ch;
        }
    }

    fn stem_end(&self) -> usize {
        match self.folded.rfind('.') {
            Some(dot) if dot > 0 && dot + 1 < self.folded.len() => dot,
            _ => self.folded.len(),
        }
    }

    fn quality(&self, term: &str) -> Option<usize> {
        if self.folded == term {
            Some(6)
        } else if self.folded.starts_with(term) {
            Some(5)
        } else if self
            .word_starts
            .iter()
            .any(|&i| self.folded[i..].starts_with(term))
        {
            Some(4)
        } else if is_subsequence(term, &self.initials) {
            Some(3)
        } else if self.folded.contains(term) {
            Some(2)
        } else {
            is_subsequence(term, &self.folded).then_some(1)
        }
    }

    fn detailed_score(&self, term: &str, match_stem: bool) -> Option<u32> {
        match self.quality(term)? {
            6 => Some(SCORE_EXACT),
            5 => {
                if match_stem && self.stem_end() == term.len() {
                    Some(SCORE_EXACT_STEM)
                } else {
                    Some(SCORE_PREFIX)
                }
            }
            4 => {
                let stem_end = if match_stem {
                    self.stem_end()
                } else {
                    self.folded.len()
                };
                let exact_tail = self.word_starts.iter().any(|&i| {
                    self.folded[i..].starts_with(term)
                        && (i + term.len() == stem_end || i + term.len() == self.folded.len())
                });
                Some(if exact_tail {
                    SCORE_WORD_EXACT_TAIL
                } else {
                    SCORE_WORD_PREFIX
                })
            }
            3 => {
                if self.initials.starts_with(term) {
                    Some(SCORE_ACRONYM_PREFIX)
                } else if self.initials.contains(term) {
                    Some(SCORE_ACRONYM_SUBSTR)
                } else if self
                    .initials
                    .chars()
                    .count()
                    .saturating_sub(term.chars().count())
                    <= ACRONYM_SUBSEQ_MAX_EXTRA_WORDS
                {
                    Some(SCORE_ACRONYM_SUBSEQ)
                } else {
                    // Sparse skipped-word initial matches fall back to span-aware subsequence
                    // scoring so a 50-char accidental match never beats a tight filename match.
                    Some(self.best_subsequence_score(term))
                }
            }
            2 => Some(SCORE_SUBSTR),
            _ => Some(self.best_subsequence_score(term)),
        }
    }

    fn best_subsequence_score(&self, term: &str) -> u32 {
        let term_chars: Vec<char> = term.chars().collect();
        let m = term_chars.len();
        if m == 0 {
            return SCORE_SUBSEQ_BASE;
        }
        let mut text_chars = Vec::with_capacity(self.folded.len());
        let mut word_start_flags = Vec::with_capacity(self.folded.len());
        let mut ws_idx = 0usize;
        for (byte_idx, ch) in self.folded.char_indices() {
            while ws_idx < self.word_starts.len() && self.word_starts[ws_idx] < byte_idx {
                ws_idx += 1;
            }
            text_chars.push(ch);
            word_start_flags.push(self.word_starts.get(ws_idx) == Some(&byte_idx));
        }
        let n = text_chars.len();
        if n < m {
            return 1;
        }
        if m.saturating_mul(n) > SUBSEQ_DP_CELL_LIMIT {
            let raw = greedy_subsequence_raw(&term_chars, &text_chars, &word_start_flags);
            return map_subsequence_raw(raw, m);
        }

        const NEG_INF: i32 = i32::MIN / 4;
        let mut prev = vec![NEG_INF; n];
        let first = term_chars[0];
        for ((slot, &ch), &is_ws) in prev
            .iter_mut()
            .zip(text_chars.iter())
            .zip(word_start_flags.iter())
        {
            if ch == first {
                *slot = if is_ws { SUBSEQ_W_BOUNDARY } else { 0 };
            }
        }

        let mut curr = vec![NEG_INF; n];
        for &wanted in &term_chars[1..] {
            curr.fill(NEG_INF);
            let mut best_gapped = NEG_INF;
            for (j, (&ch, &is_ws)) in text_chars.iter().zip(word_start_flags.iter()).enumerate() {
                if j >= 2 {
                    if best_gapped > NEG_INF / 2 {
                        best_gapped -= SUBSEQ_W_GAP;
                    }
                    let cand_gap = prev[j - 2];
                    if cand_gap > NEG_INF / 2 {
                        best_gapped = best_gapped.max(cand_gap - SUBSEQ_W_GAP);
                    }
                }
                if ch == wanted {
                    let mut best_in = best_gapped;
                    if j >= 1 && prev[j - 1] > NEG_INF / 2 {
                        best_in = best_in.max(prev[j - 1] + SUBSEQ_W_CONSEC);
                    }
                    if best_in > NEG_INF / 2 {
                        curr[j] = best_in + if is_ws { SUBSEQ_W_BOUNDARY } else { 0 };
                    }
                }
            }
            std::mem::swap(&mut prev, &mut curr);
        }

        let best_raw = prev.into_iter().max().unwrap_or(NEG_INF);
        if best_raw <= NEG_INF / 2 {
            1
        } else {
            map_subsequence_raw(best_raw, m)
        }
    }
}

fn map_subsequence_raw(raw: i32, term_len: usize) -> u32 {
    if raw >= 0 {
        let max_pos = (term_len as i64)
            .saturating_mul(i64::from(SUBSEQ_W_BOUNDARY))
            .saturating_add(
                (term_len.saturating_sub(1) as i64).saturating_mul(i64::from(SUBSEQ_W_CONSEC)),
            )
            .max(1);
        let bonus = ((i64::from(raw).saturating_mul(i64::from(SCORE_SUBSEQ_BONUS_MAX))) / max_pos)
            .clamp(0, i64::from(SCORE_SUBSEQ_BONUS_MAX)) as u32;
        SCORE_SUBSEQ_BASE + bonus
    } else {
        SCORE_SUBSEQ_BASE.saturating_sub(raw.unsigned_abs()).max(1)
    }
}

fn greedy_subsequence_raw(term_chars: &[char], text_chars: &[char], word_starts: &[bool]) -> i32 {
    let m = term_chars.len();
    let mut ti = 0usize;
    let mut end_pos = 0usize;
    for (j, &ch) in text_chars.iter().enumerate() {
        if ch == term_chars[ti] {
            ti += 1;
            end_pos = j;
            if ti == m {
                break;
            }
        }
    }
    if ti < m {
        return -(text_chars.len().min(10_000) as i32 * SUBSEQ_W_GAP);
    }

    let mut positions = vec![0usize; m];
    let mut rev_ti = m;
    for (j, &ch) in text_chars[..=end_pos].iter().enumerate().rev() {
        if ch == term_chars[rev_ti - 1] {
            rev_ti -= 1;
            positions[rev_ti] = j;
            if rev_ti == 0 {
                break;
            }
        }
    }

    let mut raw = 0i32;
    for (k, &pos) in positions.iter().enumerate() {
        if word_starts[pos] {
            raw = raw.saturating_add(SUBSEQ_W_BOUNDARY);
        }
        if k > 0 {
            let prev_pos = positions[k - 1];
            if pos == prev_pos + 1 {
                raw = raw.saturating_add(SUBSEQ_W_CONSEC);
            } else {
                let gap = pos.saturating_sub(prev_pos + 1).min(10_000) as i32;
                raw = raw.saturating_sub(gap.saturating_mul(SUBSEQ_W_GAP));
            }
        }
    }
    raw
}

pub(super) fn is_subsequence(term: &str, text: &str) -> bool {
    let mut chars = text.chars();
    term.chars().all(|wanted| chars.any(|ch| ch == wanted))
}

fn score_segmented_term(path: &str, basename: &MatchText, q_segs: &[&str]) -> Option<(bool, u32)> {
    let q_len = q_segs.len();
    let p_segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let p_len = p_segs.len();
    if q_len < 2
        || p_len < q_len
        || path.ends_with('/')
        || q_len.saturating_mul(p_len) > SEG_DP_CELL_LIMIT
    {
        return None;
    }

    let dir_texts: Vec<MatchText> = p_segs[..p_len - 1]
        .iter()
        .copied()
        .map(MatchText::new_dir_segment)
        .collect();
    let seg_text = |pi: usize| -> &MatchText {
        if pi == p_len - 1 {
            basename
        } else {
            &dir_texts[pi]
        }
    };

    let mut prev_dp: Vec<Option<i32>> = vec![None; p_len];
    let first_q = q_segs[0];
    for (pi, slot) in prev_dp.iter_mut().enumerate().take(p_len - q_len + 1) {
        if let Some(score) = seg_text(pi).detailed_score(first_q, false)
            && score >= SCORE_SUBSTR
        {
            *slot = Some(score as i32);
        }
    }

    let mut curr_dp: Vec<Option<i32>> = vec![None; p_len];
    let mut tail_basename_score: Option<u32> = None;

    for (qi, &q_seg) in q_segs.iter().enumerate().skip(1) {
        curr_dp.fill(None);
        let is_tail = qi == q_len - 1;
        let max_pi = p_len - (q_len - 1 - qi);

        for (pi, slot) in curr_dp.iter_mut().enumerate().take(max_pi).skip(qi) {
            let is_basename = pi == p_len - 1;
            let Some(seg_score) = seg_text(pi).detailed_score(q_seg, is_basename) else {
                continue;
            };
            if (!is_tail || !is_basename) && seg_score < SCORE_SUBSTR {
                continue;
            }
            if is_tail && is_basename {
                tail_basename_score = Some(seg_score);
            }
            let weighted = (seg_score as i32) * if is_tail { 2 } else { 1 };

            let mut best: Option<i32> = None;
            for (prev_pi, prev_opt) in prev_dp.iter().enumerate().take(pi).skip(qi - 1) {
                let Some(prev_total) = *prev_opt else {
                    continue;
                };
                let gap = pi - prev_pi - 1;
                let adj_delta = if gap == 0 {
                    SEG_ADJACENT_BONUS
                } else {
                    -(gap.min(SEG_MAX_PENALIZED_GAPS) as i32 * SEG_GAP_PENALTY)
                };
                let cand = prev_total + weighted + adj_delta;
                best = Some(best.map_or(cand, |b| b.max(cand)));
            }
            *slot = best;
        }
        std::mem::swap(&mut prev_dp, &mut curr_dp);
    }

    let denom = (q_len + 1) as u32;
    let normalize = |total: i32| -> u32 { (total.max(1) as u32 / denom).max(1) };

    if let Some(base_total) = prev_dp[p_len - 1] {
        if tail_basename_score.is_some_and(|s| s >= SCORE_SUBSEQ_BASE) {
            return Some((true, normalize(base_total)));
        }
        let best_total = prev_dp[..p_len - 1]
            .iter()
            .flatten()
            .copied()
            .fold(base_total, i32::max);
        return Some((false, normalize(best_total)));
    }
    let best_dir_total = prev_dp[..p_len - 1].iter().flatten().copied().max()?;
    Some((false, normalize(best_dir_total)))
}

fn strip_root_anchored_basename_term(term: &str) -> Option<&str> {
    let rest = term.strip_prefix('/')?;
    if !rest.is_empty() && !rest.contains('/') {
        Some(rest)
    } else {
        None
    }
}

/// Prefer matches inside the basename (exact > exact stem > prefix > word boundary > acronym >
/// substring > tight subsequence), segment-aware multi-part `/` queries, then mild tie-breaks
/// (production path > shallower depth > shorter basename) before final lexical order.
#[cfg(test)]
pub(crate) fn rank_fuzzy_path(path: &str, terms: &[String]) -> Option<FuzzyScore> {
    rank_fuzzy_path_with_rel(path, path, terms)
}

pub(crate) fn rank_fuzzy_path_with_rel(
    path: &str,
    rel_from_search: &str,
    terms: &[String],
) -> Option<FuzzyScore> {
    rank_fuzzy_path_with_scratch(path, rel_from_search, terms, &mut FuzzyScratch::default())
}

// Owned by one sequential accumulator or Rayon fold, never shared across queries.
#[derive(Default)]
struct FuzzyScratch {
    name: MatchText,
    full_path: MatchText,
}

fn rank_fuzzy_path_with_scratch(
    path: &str,
    rel_from_search: &str,
    terms: &[String],
    scratch: &mut FuzzyScratch,
) -> Option<FuzzyScore> {
    let basename = path.rsplit('/').next().unwrap_or(path);
    let FuzzyScratch { name, full_path } = scratch;
    name.reset(basename, true);
    // Keep full-path preparation lazy. Validity belongs to this candidate only.
    let mut full_path_ready = false;
    let mut full_score = |term: &str| {
        if !full_path_ready {
            full_path.reset(path, true);
            full_path_ready = true;
        }
        full_path.detailed_score(term, false)
    };
    let mut basename_hits = 0usize;
    let mut quality = 0u32;

    for term in terms {
        if let Some(root_term) = strip_root_anchored_basename_term(term) {
            if rel_from_search.contains('/') {
                return None;
            }
            let score = name.detailed_score(root_term, true)?;
            basename_hits += 1;
            quality = quality.saturating_add(score);
        } else if term.contains('/') {
            let q_segs: Vec<&str> = term.split('/').filter(|s| !s.is_empty()).collect();
            if q_segs.len() >= 2
                && let Some((hit_basename, seg_score)) = score_segmented_term(path, name, &q_segs)
            {
                if hit_basename {
                    basename_hits += 1;
                }
                quality = quality.saturating_add(seg_score);
                continue;
            }
            quality = quality.saturating_add(full_score(term)?);
        } else if let Some(score) = name.detailed_score(term, true) {
            basename_hits += 1;
            quality = quality.saturating_add(score);
        } else {
            quality = quality.saturating_add(full_score(term)?);
        }
    }

    let depth = path.bytes().filter(|&b| b == b'/').count();
    let basename_len = basename.chars().count();
    Some(FuzzyScore {
        basename_hits,
        quality,
        non_test_path: !is_non_prod_path(path),
        depth: Reverse(depth),
        basename_len: Reverse(basename_len),
    })
}

#[cfg(test)]
fn rank(path: &str, terms: &[String]) -> Option<FuzzyScore> {
    rank_fuzzy_path(path, terms)
}

pub(crate) fn parse_fuzzy_terms(pattern: &str) -> Result<Vec<String>, String> {
    let terms: Vec<_> = pattern
        .split_whitespace()
        .map(|s| s.replace('\\', "/").to_lowercase())
        .collect();
    if terms.is_empty() {
        return Err("Expected at least one fuzzy file name or path fragment.".into());
    }
    Ok(terms)
}

pub(crate) fn clamp_fuzzy_line(line: &str, max_line_chars: usize) -> String {
    let limit = max_line_chars.max(4);
    if line.chars().count() <= limit {
        return line.to_string();
    }
    let prefix = slice_safe_chars(line, limit - 3);
    format!("{prefix}...")
}

type FuzzyMatch = (Reverse<FuzzyScore>, String);

/// Quality only decreases within one basename-hit tier. Keep one extra match
/// per tier so weak basename hits cannot evict qualifying directory matches.
#[derive(Default)]
pub(super) struct FuzzyCandidates {
    by_basename_hits: BTreeMap<usize, BinaryHeap<FuzzyMatch>>,
    scratch: FuzzyScratch,
}

impl FuzzyCandidates {
    fn push_ranked(&mut self, candidate: FuzzyMatch, limit: usize) {
        let (Reverse(score), _) = &candidate;
        let tier = self
            .by_basename_hits
            .entry(score.basename_hits)
            .or_default();
        tier.push(candidate);
        if tier.len() > limit {
            tier.pop();
        }
    }

    pub(super) fn push(
        &mut self,
        display: String,
        rel_from_search: &str,
        terms: &[String],
        limit: usize,
    ) {
        self.push_display(display, Some(rel_from_search), terms, limit);
    }

    /// The search-relative path can be omitted only when it is the display path.
    pub(super) fn push_display(
        &mut self,
        display: String,
        relative: Option<&str>,
        terms: &[String],
        limit: usize,
    ) {
        let rel_from_search = relative.unwrap_or(&display);
        if let Some(score) =
            rank_fuzzy_path_with_scratch(&display, rel_from_search, terms, &mut self.scratch)
        {
            self.push_ranked((Reverse(score), display), limit);
        }
    }

    pub(super) fn merge(mut self, other: Self, limit: usize) -> Self {
        for candidate in other.by_basename_hits.into_values().flatten() {
            self.push_ranked(candidate, limit);
        }
        self
    }

    fn into_ranked(self) -> impl Iterator<Item = FuzzyMatch> {
        self.by_basename_hits
            .into_values()
            .rev()
            .flat_map(BinaryHeap::into_sorted_vec)
    }
}

pub(super) fn finish_fuzzy_matches(
    top: FuzzyCandidates,
    terms: &[String],
    max_results: usize,
    max_line_chars: usize,
    walked: &WalkResult,
) -> SearchBody {
    let mut ranked = top.into_ranked().peekable();
    // Explicit paths already constrain the search. Leave room for an ordered
    // subsequence (250 points) alongside an exact path (1,000 points).
    let divisor = if terms.iter().any(|term| term.contains('/')) {
        4
    } else {
        2
    };
    let cutoff = ranked
        .peek()
        .map_or(0, |(Reverse(best), _)| best.quality.div_ceil(divisor));
    let mut shown = Vec::new();
    let mut below_cutoff = false;
    let mut more_eligible = false;
    for (Reverse(score), path) in ranked {
        if score.quality < cutoff {
            below_cutoff = true;
            continue;
        }
        if shown.len() == max_results {
            more_eligible = true;
            break;
        }
        shown.push((Reverse(score), path));
    }
    let body = format_fuzzy_matches(&shown, max_line_chars);
    let discovery_capped = walked.truncated && !walked.timed_out && !walked.dirs_truncated;
    let mut result = prepend_scan_banner(body, walked, discovery_capped, more_eligible);
    if !more_eligible && below_cutoff {
        result.coverage.omit("fuzzy_score_cutoff");
    }
    result
}

fn format_fuzzy_matches(ranked: &[FuzzyMatch], max_line_chars: usize) -> String {
    if ranked.is_empty() {
        "(no files matched)".to_owned()
    } else {
        ranked
            .iter()
            .map(|(_, path)| clamp_fuzzy_line(path, max_line_chars))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

pub(super) const PARALLEL_SCORE_THRESHOLD: usize = 1_024;

fn collect_fuzzy_matches<F>(
    rels: &[String],
    format_display: &F,
    terms: &[String],
    limit: usize,
) -> FuzzyCandidates
where
    F: Fn(&str) -> String + Sync,
{
    let score = |mut top: FuzzyCandidates, rel: &String| {
        top.push(format_display(rel), rel, terms, limit);
        top
    };
    if rels.len() < PARALLEL_SCORE_THRESHOLD {
        return rels.iter().fold(FuzzyCandidates::default(), score);
    }
    rels.par_iter()
        .fold(FuzzyCandidates::default, score)
        .reduce(FuzzyCandidates::default, |a, b| a.merge(b, limit))
}

pub(crate) struct FuzzyResolveOptions<'a> {
    pub(crate) base_cwd: &'a Path,
    pub(crate) root: &'a Path,
    pub(crate) meta: &'a std::fs::Metadata,
    pub(crate) glob: Option<&'a str>,
    pub(crate) file_type: Option<&'a str>,
    pub(crate) exclude_tests: bool,
    pub(crate) max_line_chars: usize,
    pub(crate) budget: &'a QueryBudget,
}

impl FuzzyFileSearch<'_> {
    pub fn run(&self, cwd: &Path, timeout_secs: u64) -> Result<String, String> {
        self.run_filtered(cwd, None, None, timeout_secs)
    }

    pub fn run_filtered(
        &self,
        cwd: &Path,
        glob: Option<&str>,
        file_type: Option<&str>,
        timeout_secs: u64,
    ) -> Result<String, String> {
        let root = match self.path {
            Some(path) => resolve_checked_path(path, cwd)?,
            None => cwd.to_owned(),
        };
        let meta = root
            .metadata()
            .map_err(|err| format!("Cannot access {}: {err}", root.display()))?;
        if !meta.is_file() && !meta.is_dir() {
            return Err(format!("Expected a file or directory: {}", root.display()));
        }
        let budget = QueryBudget::from_timeout_secs(timeout_secs);
        self.run_with_resolved(&FuzzyResolveOptions {
            base_cwd: cwd,
            root: &root,
            meta: &meta,
            glob,
            file_type,
            exclude_tests: false,
            max_line_chars: DEFAULT_MAX_LINE_CHARS,
            budget: &budget,
        })
        .map(|result| result.text)
    }

    pub(crate) fn run_with_resolved(
        &self,
        opts: &FuzzyResolveOptions<'_>,
    ) -> Result<SearchBody, String> {
        let base_cwd = opts.base_cwd;
        let root = opts.root;
        let meta = opts.meta;
        let glob = opts.glob;
        let file_type = opts.file_type;
        let exclude_tests = opts.exclude_tests;
        let max_line_chars = opts.max_line_chars;
        let budget = opts.budget;
        let terms = parse_fuzzy_terms(self.pattern)?;
        let type_matcher = FileTypeMatcher::build(file_type)?;
        let glob_filter = parse_glob_filter(glob, false)?;
        let no_match = "(no files matched)";

        if meta.is_file() {
            let display = display_path_for_file_target(base_cwd, root);
            let rel_for_root = root
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&display);
            let allowed = type_matcher.matches(&display)
                && (!exclude_tests || !agyrs_core::lang::is_test_path(Path::new(&display)))
                && glob_filter.as_ref().is_none_or(|gf| gf.matches(&display));
            return Ok(SearchBody::new(
                if self.max_results > 0
                    && allowed
                    && rank_fuzzy_path_with_rel(&display, rel_for_root, &terms).is_some()
                {
                    clamp_fuzzy_line(&display, max_line_chars)
                } else {
                    no_match.to_owned()
                },
            ));
        }
        if !meta.is_dir() {
            return Err(format!("Expected a file or directory: {}", root.display()));
        }

        let include_hidden =
            self.include_ignored || glob_filter.as_ref().is_some_and(|gf| gf.targets_hidden);
        let unignored_dirs = resolve_unignored_dirs(self.include_ignored, &[glob_filter.as_ref()]);
        let exclude_filters = glob_filter
            .iter()
            .filter(|gf| gf.has_negatives())
            .cloned()
            .collect();
        let options = WalkOptions {
            search_root: root,
            base_cwd,
            explicit_path: self.path.is_some(),
            include_ignored: self.include_ignored,
            include_hidden,
            unignored_dirs,
            exclude_filters,
            max_files: DIR_DISCOVERY_MAX_FILES,
            max_depth: self.max_depth,
            budget,
            kind: GlobKind::File,
        };
        let prefix = relative_prefix(base_cwd, root);
        let display_prefix = prefix.as_deref().filter(|s| !s.is_empty());
        let format_display = |rel: &str| match &prefix {
            Some(p) if p.is_empty() => rel.to_string(),
            Some(p) => format!("{p}/{rel}"),
            None => abs_posix_display(&root.join(rel)),
        };

        let has_filters = glob_filter.is_some() || file_type.is_some() || exclude_tests;
        let walked = if has_filters {
            walk_files(&options, |rel, _| {
                if !type_matcher.matches(rel) {
                    return false;
                }
                let display_rel = if exclude_tests || glob_filter.is_some() {
                    display_prefix.map(|p| format!("{p}/{rel}"))
                } else {
                    None
                };
                if exclude_tests
                    && agyrs_core::lang::is_test_path(Path::new(
                        display_rel.as_deref().unwrap_or(rel),
                    ))
                {
                    return false;
                }
                glob_filter
                    .as_ref()
                    .is_none_or(|gf| gf.matches_paths(rel, display_rel.as_deref(), false))
            })
        } else {
            walk_files(&options, |_, _| true)
        };
        if walked.cancelled || budget.is_cancelled() {
            return Err("Search cancelled.".to_string());
        }
        let top = collect_fuzzy_matches(
            &walked.files,
            &format_display,
            &terms,
            self.max_results.saturating_add(1),
        );
        if budget.is_cancelled() {
            return Err("Search cancelled.".to_string());
        }
        Ok(finish_fuzzy_matches(
            top,
            &terms,
            self.max_results,
            max_line_chars,
            &walked,
        ))
    }
}

#[cfg(test)]
mod cutoff_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_boundaries_agree_with_character_rules() {
        for prev in 0..=127u8 {
            for ch in 0..=127u8 {
                // Only a lowercase lookahead can change an acronym boundary.
                for next in [None, Some(b'a'), Some(b'A'), Some(b'0'), Some(b'_')] {
                    assert_eq!(
                        starts_ascii_word(prev, ch, next.as_ref()),
                        starts_word(char::from(prev), char::from(ch), next.map(char::from)),
                        "{prev:?} {ch:?} {next:?}",
                    );
                }
            }
        }
    }

    #[test]
    fn folding_tracks_byte_offsets_and_extension_boundaries() {
        let path = MatchText::new("src/XMLHttp2DB_foo.rs");
        assert_eq!(path.folded, "src/xmlhttp2db_foo.rs");
        assert_eq!(path.word_starts, [0, 4, 7, 11, 12, 15, 19]);
        assert_eq!(path.initials, "sxh2df");
        assert_eq!(
            MatchText::new_dir_segment("XMLHttp2DB_foo.rs").initials,
            "xh2dfr"
        );

        let expanded = MatchText::new("src/\u{130}D2Zip.RS");
        assert_eq!(expanded.folded, "src/i\u{307}d2zip.rs");
        assert_eq!(expanded.word_starts, [0, 4, 8, 9, 13]);
        assert_eq!(expanded.initials, "si\u{307}2z");
    }

    #[test]
    fn recognizes_acronym_and_digit_word_boundaries() {
        let http = MatchText::new("HTTPServer.rs");
        assert_eq!(http.quality("server"), Some(4));
        assert_eq!(http.quality("hs"), Some(3));

        let iocp = MatchText::new("IOCPReactor.rs");
        assert_eq!(iocp.quality("reactor"), Some(4));
        assert_eq!(iocp.quality("ir"), Some(3));

        let win32 = MatchText::new("win32Api.rs");
        assert_eq!(win32.quality("api"), Some(4));
        assert_eq!(win32.quality("32"), Some(4));

        let sha = MatchText::new("sha256Check.rs");
        assert_eq!(sha.quality("check"), Some(4));
        assert_eq!(sha.quality("256"), Some(4));
    }

    #[test]
    fn preserves_camel_and_snake_case_ranking() {
        let up = MatchText::new("UP.rs");
        let camel = MatchText::new("UserProfile.rs");
        let snake = MatchText::new("user_profile.rs");
        let sub = MatchText::new("makeup.rs");

        assert_eq!(up.quality("up"), Some(5));
        assert_eq!(camel.quality("up"), Some(3));
        assert_eq!(snake.quality("up"), Some(3));
        assert_eq!(camel.quality("profile"), Some(4));
        assert_eq!(snake.quality("profile"), Some(4));
        assert_eq!(sub.quality("up"), Some(2));

        assert!(rank("src/a/UP.rs", &["up".into()]) > rank("src/UserProfile.rs", &["up".into()]));
        assert!(rank("src/UserProfile.rs", &["up".into()]) > rank("src/makeup.rs", &["up".into()]));
    }

    #[test]
    fn exact_stem_outranks_prefix_and_word_boundary() {
        let terms = parse_fuzzy_terms("worker").expect("terms");
        let exact_full = rank(
            "src/worker.rs",
            &parse_fuzzy_terms("worker.rs").expect("full"),
        );
        let exact_stem = rank("src/worker.rs", &terms);
        let prefix = rank("src/worker_helper.rs", &terms);
        let word_tail = rank("src/my_worker.rs", &terms);
        let word_prefix = rank("src/my_worker_helper.rs", &terms);

        assert!(exact_full > exact_stem);
        assert!(exact_stem > prefix);
        assert!(prefix > word_tail);
        assert!(word_tail > word_prefix);
    }

    #[test]
    fn tight_subsequence_outranks_sparse_long_span_subsequence() {
        let terms = parse_fuzzy_terms("bdgpck").expect("terms");
        let tight = rank("src/budget_pack.rs", &terms);
        let medium = rank("src/b_xx_d_xx_g_xx_p_xx_c_xx_k.rs", &terms);
        let sparse_words = rank(
            "src/b_xxxxx_d_xxxxx_g_xxxxx_p_xxxxx_c_xxxxx_k_tail.rs",
            &terms,
        );
        let sparse_plain = rank("src/bxxxxxdxxxxxgxxxxxpxxxxxcxxxxxktail.rs", &terms);

        assert!(
            tight.is_some() && medium.is_some() && sparse_words.is_some() && sparse_plain.is_some()
        );
        assert!(
            tight > medium && medium > sparse_words && sparse_words > sparse_plain,
            "expected tight ({tight:?}) > medium ({medium:?}) > sparse_words ({sparse_words:?}) > sparse_plain ({sparse_plain:?})"
        );
    }

    #[test]
    fn segmented_slash_queries_rank_ordered_segments_and_basename_highest() {
        let terms = parse_fuzzy_terms("edits/matcher").expect("terms");
        let direct = rank("edits/matcher.rs", &terms);
        let nested_exact_stem = rank("crates/agyrs-edits/src/plan/matcher.rs", &terms);
        let nested_dir_tail = rank("crates/agyrs-edits/src/matcher/mod.rs", &terms);
        let weak_full_subseq = rank("crates/dead_items/src/matcher.rs", &terms);
        let wrong_order = rank("crates/matcher/src/edits.rs", &terms);

        assert!(direct > nested_exact_stem);
        assert!(nested_exact_stem > nested_dir_tail);
        assert!(nested_dir_tail > weak_full_subseq);
        assert!(weak_full_subseq.is_some());
        assert!(wrong_order.is_none());

        let lsp_terms = parse_fuzzy_terms("lsp/client").expect("lsp terms");
        let lsp_client = rank("crates/agyrs-lsp/src/client.rs", &lsp_terms);
        let lsp_client_mod = rank("crates/agyrs-lsp/src/client/mod.rs", &lsp_terms);
        let lsp_other = rank("crates/agyrs-lsp/src/client_helper.rs", &lsp_terms);
        assert!(lsp_client > lsp_other);
        assert!(lsp_other > lsp_client_mod);
    }

    #[test]
    fn tie_break_prefers_shallow_prod_over_deep_tests_without_hurting_explicit_test_queries() {
        let worker_terms = parse_fuzzy_terms("worker").expect("worker");
        let prod = rank("src/worker.rs", &worker_terms);
        let deep_test_same_name = rank("a_crate/tests/worker.rs", &worker_terms);
        let same_depth_test_same_name = rank("tests/worker.rs", &worker_terms);
        let deep_test_prefix = rank("a_crate/tests/worker_test.rs", &worker_terms);
        let prod_prefix = rank("src/worker_helper.rs", &worker_terms);

        assert!(prod > same_depth_test_same_name);
        assert!(same_depth_test_same_name > deep_test_same_name);
        assert!(prod > prod_prefix);
        assert!(prod_prefix > deep_test_prefix);

        // Explicit test filename queries must still rank the exact test file #1.
        let explicit_test = parse_fuzzy_terms("fuzzy_and_spill").expect("explicit");
        let target_test = rank(
            "crates/agyrs-search/src/tests/fuzzy_and_spill.rs",
            &explicit_test,
        );
        let prod_prefix_only = rank("src/fuzzy_and_spill_helper.rs", &explicit_test);
        assert!(target_test > prod_prefix_only);

        // Heap pruning must place `src/worker.rs` before `a_crate/tests/worker_test.rs`.
        let mut top = FuzzyCandidates::default();
        for p in [
            "a_crate/tests/worker_test.rs",
            "a_crate/tests/worker.rs",
            "src/worker_helper.rs",
            "src/worker.rs",
        ] {
            top.push(p.to_string(), p, &worker_terms, 4);
        }
        let ranked: Vec<_> = top.into_ranked().collect();
        let rendered = format_fuzzy_matches(&ranked, DEFAULT_MAX_LINE_CHARS);
        let lines: Vec<&str> = rendered.lines().collect();
        assert_eq!(
            lines,
            vec![
                "src/worker.rs",
                "a_crate/tests/worker.rs",
                "src/worker_helper.rs",
                "a_crate/tests/worker_test.rs",
            ]
        );
    }

    #[test]
    fn filename_initials_exclude_extension_and_leading_slash_anchors_root() {
        let bar = MatchText::new("bar.rs");
        assert_eq!(bar.initials, "b");
        assert_eq!(bar.quality("br"), Some(1));

        let dotfile = MatchText::new(".gitignore");
        assert_eq!(dotfile.initials, "g");

        let br_terms = parse_fuzzy_terms("br").expect("br");
        assert!(
            rank("src/bar_runner.rs", &br_terms) > rank("src/bar.rs", &br_terms),
            "bar_runner.rs acronym must outrank bar.rs extension-letter subsequence"
        );

        let root_file = parse_fuzzy_terms("/worker.rs").expect("root file");
        assert!(rank("worker.rs", &root_file).is_some());
        assert!(rank("src/worker.rs", &root_file).is_none());

        let root_stem = parse_fuzzy_terms("/worker").expect("root stem");
        assert!(rank("worker.rs", &root_stem) > rank("worker_helper.rs", &root_stem));
        assert!(rank("src/worker.rs", &root_stem).is_none());

        let multi_seg = parse_fuzzy_terms("/src/worker.rs").expect("multi seg");
        assert!(rank("src/worker.rs", &multi_seg).is_some());
    }

    #[test]
    fn collect_fuzzy_matches_parallel_matches_sequential_deterministically() {
        let rels: Vec<String> = (0..1_200)
            .map(|i| format!("pkg_{:02}/sub_{:02}/worker_{i:04}.rs", i % 17, i % 11))
            .collect();
        let terms = parse_fuzzy_terms("worker").expect("terms");
        let fmt = |rel: &str| rel.to_string();

        let parallel = collect_fuzzy_matches(&rels, &fmt, &terms, 25);
        let mut sequential = FuzzyCandidates::default();
        for rel in &rels {
            sequential.push(fmt(rel), rel, &terms, 25);
        }

        assert!(parallel.into_ranked().eq(sequential.into_ranked()));
    }

    mod prop_tests {
        use super::*;
        use proptest::prelude::*;

        fn lite_cfg() -> ProptestConfig {
            ProptestConfig {
                cases: 64,
                failure_persistence: None,
                ..ProptestConfig::default()
            }
        }

        fn path_strategy() -> impl Strategy<Value = String> {
            let dirs = prop::collection::vec(
                prop::sample::select(
                    &[
                        "src",
                        "crates",
                        "agyrs-edits",
                        "agyrs-lsp",
                        "plan",
                        "scan",
                        "tests",
                        "fixtures",
                        "a",
                        "sub_dir",
                    ][..],
                ),
                0..=3,
            );
            let file = prop::sample::select(
                &[
                    "worker.rs",
                    "worker_helper.rs",
                    "worker_test.rs",
                    "matcher.rs",
                    "client.rs",
                    "budget_pack.rs",
                    "fuzzy_and_spill.rs",
                    "mod.rs",
                    "UserProfile.rs",
                    "b_x_d_x_g_x_p_x_c_x_k.rs",
                ][..],
            );
            (dirs, file).prop_map(|(ds, f)| {
                if ds.is_empty() {
                    f.to_string()
                } else {
                    format!("{}/{f}", ds.join("/"))
                }
            })
        }

        fn query_terms_strategy() -> impl Strategy<Value = Vec<String>> {
            prop::collection::vec(
                prop::sample::select(
                    &[
                        "worker",
                        "matcher",
                        "edits/matcher",
                        "lsp/client",
                        "bdgpck",
                        "up",
                        "src/worker",
                        "fuzzy",
                        "mod",
                        "test",
                    ][..],
                )
                .prop_map(str::to_string),
                1..=2,
            )
        }

        proptest! {
            #![proptest_config(lite_cfg())]

            #[test]
            fn fuzzy_score_order_is_total_transitive_and_permutation_invariant(
                paths in prop::collection::vec(path_strategy(), 3..=12),
                terms in query_terms_strategy(),
                max_results in 1usize..=6,
            ) {
                // Verify reflexivity, antisymmetry, and transitivity across all pairs/triples.
                let mut scored: Vec<(Reverse<FuzzyScore>, String)> = Vec::new();
                for p in &paths {
                    if let Some(s) = rank_fuzzy_path(p, &terms) {
                        prop_assert!(s.basename_hits <= terms.len());
                        prop_assert!(s.quality >= terms.len() as u32);
                        scored.push((Reverse(s), p.clone()));
                    }
                }

                for a in &scored {
                    prop_assert_eq!(a.cmp(a), std::cmp::Ordering::Equal);
                    for b in &scored {
                        let ab = a.cmp(b);
                        let ba = b.cmp(a);
                        prop_assert_eq!(ab, ba.reverse());
                        for c in &scored {
                            if ab != std::cmp::Ordering::Greater
                                && b.cmp(c) != std::cmp::Ordering::Greater
                            {
                                prop_assert_ne!(a.cmp(c), std::cmp::Ordering::Greater);
                            }
                        }
                    }
                }

                // Deduplicate candidate paths and verify cold vs indexed insertion order parity.
                let mut unique: Vec<String> = Vec::new();
                for p in paths {
                    if !unique.contains(&p) {
                        unique.push(p);
                    }
                }
                let mut fwd = FuzzyCandidates::default();
                let mut rev = FuzzyCandidates::default();
                for p in &unique {
                    fwd.push(p.clone(), p, &terms, max_results);
                }
                for p in unique.iter().rev() {
                    rev.push(p.clone(), p, &terms, max_results);
                }
                prop_assert!(fwd.into_ranked().eq(rev.into_ranked()));
            }
        }
    }

    #[test]
    fn fuzzy_single_file_exclude_tests_ignores_ancestor_tests_dir() {
        let base =
            std::env::temp_dir().join(format!("agyrs-fuzzy-ancestor-tests-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let cwd = base.join("tests").join("my-repo");
        let src = cwd.join("src");
        std::fs::create_dir_all(&src).expect("mkdir src");
        let prod_file = src.join("engine.rs");
        let test_file = src.join("engine_test.rs");
        std::fs::write(&prod_file, "pub fn ok() {}\n").expect("write prod");
        std::fs::write(&test_file, "#[test] fn t() {}\n").expect("write test");

        let budget = QueryBudget::from_timeout_secs(5);
        let search = FuzzyFileSearch {
            pattern: "engine",
            path: None,
            include_ignored: false,
            max_depth: None,
            max_results: 10,
        };
        let prod_meta = prod_file.metadata().expect("prod meta");
        let prod_out = search
            .run_with_resolved(&FuzzyResolveOptions {
                base_cwd: &cwd,
                root: &prod_file,
                meta: &prod_meta,
                glob: None,
                file_type: None,
                exclude_tests: true,
                max_line_chars: DEFAULT_MAX_LINE_CHARS,
                budget: &budget,
            })
            .expect("fuzzy prod")
            .text;
        assert!(
            prod_out.contains("src/engine.rs"),
            "ancestor tests/ dir above cwd must not exclude prod file: {prod_out}"
        );

        let test_meta = test_file.metadata().expect("test meta");
        let test_out = search
            .run_with_resolved(&FuzzyResolveOptions {
                base_cwd: &cwd,
                root: &test_file,
                meta: &test_meta,
                glob: None,
                file_type: None,
                exclude_tests: true,
                max_line_chars: DEFAULT_MAX_LINE_CHARS,
                budget: &budget,
            })
            .expect("fuzzy test")
            .text;
        assert_eq!(test_out, "(no files matched)");

        let _ = std::fs::remove_dir_all(&base);
    }
}
