//! 3-byte ASCII-lowercased trigram inverted index for sub-millisecond candidate pruning.
//!
//! Candidate sets are strictly conservative supersets of exact matches: every file
//! that can match a literal or regex query is guaranteed to appear in the returned
//! candidate list (or `TrigramQueryResult::All` is returned when sound pruning is
//! not possible), and downstream exact verification preserves 100% accuracy.

use super::trigram_hash::{FastU32BuildHasher, FastU32Map, TrigramDedupTable, trigram_hash};
use rayon::prelude::*;
use regex_syntax::hir::{Class, ClassUnicode, ClassUnicodeRange, Hir, HirKind};
use std::cell::RefCell;

/// Maximum number of unique trigrams indexed per single file. Files exceeding this
/// (e.g. giant minified bundles with high entropy) are recorded in `overflow_files`
/// and always included in candidate sets so pruning remains 100% sound.
pub(super) const MAX_TRIGRAMS_PER_FILE: usize = 40_000;
const POSTING_SHARDS: usize = 16;

thread_local! {
    static DEDUP_TABLE: RefCell<TrigramDedupTable> = RefCell::new(TrigramDedupTable::new(8_192));
}

/// Result of querying the trigram index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrigramQueryResult {
    /// Query cannot be safely pruned by trigrams; caller must scan all files.
    All,
    /// Sorted list of candidate file IDs guaranteed to be a superset of matches.
    Candidates(Vec<u32>),
}

/// Incremental 3-byte trigram inverted index sharded across 16 buckets for parallel bulk builds.
#[derive(Debug)]
pub struct TrigramIndex {
    shards: Vec<FastU32Map<Vec<u32>>>,
    file_trigrams: FastU32Map<Vec<u32>>,
    /// Files skipped from posting lists due to high trigram cardinality or special case-folding codepoints.
    overflow_files: Vec<u32>,
    cached_approx_bytes: usize,
}

impl Default for TrigramIndex {
    fn default() -> Self {
        Self {
            shards: (0..POSTING_SHARDS).map(|_| FastU32Map::default()).collect(),
            file_trigrams: FastU32Map::default(),
            overflow_files: Vec::new(),
            cached_approx_bytes: 0,
        }
    }
}

#[inline]
fn pack_trigram(a: u8, b: u8, c: u8) -> u32 {
    ((a.to_ascii_lowercase() as u32) << 16)
        | ((b.to_ascii_lowercase() as u32) << 8)
        | (c.to_ascii_lowercase() as u32)
}

#[inline]
fn vec_entry_bytes(v: &Vec<u32>) -> usize {
    v.capacity().saturating_mul(4).saturating_add(32)
}

#[inline]
fn apply_byte_delta(base: usize, delta: isize) -> usize {
    if delta >= 0 {
        base.saturating_add(delta as usize)
    } else {
        base.saturating_sub(delta.unsigned_abs())
    }
}

/// Extracts deduplicated 3-byte ASCII-lowercased trigrams from `bytes` in O(N) time.
/// Returns `None` if the file exceeds `MAX_TRIGRAMS_PER_FILE` unique trigrams or contains
/// rare Unicode codepoints that fold to ASCII under Rust `regex` case-insensitive matching
/// (`U+017F` 'ſ' -> 's', `U+212A` 'K' -> 'k'), ensuring those files stay in `overflow_files`.
pub(super) fn extract_unique_trigrams(bytes: &[u8]) -> Option<Vec<u32>> {
    if bytes.len() < 3 {
        return Some(Vec::new());
    }
    // Check final 2 bytes early for trailing 2-byte UTF-8 U+017F 'ſ'.
    if bytes[bytes.len() - 2] == 0xC5 && bytes[bytes.len() - 1] == 0xBF {
        return None;
    }

    let est_unique = (bytes.len() / 4).clamp(16, MAX_TRIGRAMS_PER_FILE);
    DEDUP_TABLE.with(|cell| {
        let mut table = cell.borrow_mut();
        table.reset_for(est_unique);
        let mut grow_at = (table.slots.len() * 2) / 3;
        let mut tris = Vec::with_capacity(est_unique.min(4_096));

        for w in bytes.windows(3) {
            if w[0] >= 0x80
                && ((w[0] == 0xC5 && w[1] == 0xBF) // U+017F 'ſ'
                    || (w[0] == 0xE2 && w[1] == 0x84 && w[2] == 0xAA))
            // U+212A 'K'
            {
                return None;
            }
            let tri = pack_trigram(w[0], w[1], w[2]);
            if table.insert(tri) {
                if tris.len() >= MAX_TRIGRAMS_PER_FILE {
                    return None;
                }
                tris.push(tri);
                if tris.len() >= grow_at && table.slots.len() < 131_072 {
                    table.grow_preserving(&tris);
                    grow_at = (table.slots.len() * 2) / 3;
                }
            }
        }
        tris.shrink_to_fit();
        Some(tris)
    })
}

impl TrigramIndex {
    /// Minimum combined removal + upsert count that triggers parallel shard updates.
    pub(super) const PARALLEL_BATCH_THRESHOLD: usize = 4;

    /// Bulk-builds a trigram index via two-phase parallel partitioning (1x scan instead of 16x).
    pub(super) fn build_from_files(mut entries: Vec<(u32, Option<Vec<u32>>)>) -> Self {
        entries.sort_unstable_by_key(|(id, _)| *id);
        let mut overflow_files = Vec::new();
        let mut indexed: Vec<(u32, Vec<u32>)> = Vec::with_capacity(entries.len());
        for (file_id, maybe_tris) in entries {
            match maybe_tris {
                Some(tris) => indexed.push((file_id, tris)),
                None => overflow_files.push(file_id),
            }
        }
        overflow_files.dedup();

        // Phase 1: each chunk scans its own files ONCE and scatters `(tri, file_id)` into 16 local buckets.
        // Because `indexed` is sorted by `file_id`, bucket entries remain ordered across chunks.
        let shards: Vec<FastU32Map<Vec<u32>>> = if indexed.is_empty() {
            (0..POSTING_SHARDS).map(|_| FastU32Map::default()).collect()
        } else {
            let chunk_size = (indexed.len() / POSTING_SHARDS).clamp(16, 256);
            let chunk_buckets: Vec<[Vec<(u32, u32)>; POSTING_SHARDS]> = indexed
                .par_chunks(chunk_size)
                .map(|chunk| {
                    let mut local: [Vec<(u32, u32)>; POSTING_SHARDS] =
                        std::array::from_fn(|_| Vec::new());
                    for (file_id, tris) in chunk {
                        let fid = *file_id;
                        for &tri in tris {
                            local[Self::shard_idx(tri)].push((tri, fid));
                        }
                    }
                    local
                })
                .collect();

            // Phase 2: 16 shards build their HashMaps in parallel, touching each trigram exactly ONCE.
            (0..POSTING_SHARDS)
                .into_par_iter()
                .map(|shard_idx| {
                    let total_pairs: usize = chunk_buckets.iter().map(|b| b[shard_idx].len()).sum();
                    let mut map: FastU32Map<Vec<u32>> = FastU32Map::with_capacity_and_hasher(
                        (total_pairs / 4).clamp(64, 65_536),
                        FastU32BuildHasher,
                    );
                    for buckets in &chunk_buckets {
                        for &(tri, file_id) in &buckets[shard_idx] {
                            let list = map.entry(tri).or_default();
                            if list.last().copied() != Some(file_id) {
                                list.push(file_id);
                            }
                        }
                    }
                    map
                })
                .collect()
        };

        let mut file_trigrams: FastU32Map<Vec<u32>> =
            FastU32Map::with_capacity_and_hasher(indexed.len(), FastU32BuildHasher);
        for (file_id, tris) in indexed {
            file_trigrams.insert(file_id, tris);
        }

        let mut index = Self {
            shards,
            file_trigrams,
            overflow_files,
            cached_approx_bytes: 0,
        };
        index.cached_approx_bytes = index.compute_approx_bytes();
        index
    }

    #[inline]
    fn shard_idx(tri: u32) -> usize {
        // Partition on high hash bits so entries in a shard can still use every
        // low bucket in its HashMap.
        (trigram_hash(tri) >> (u32::BITS - POSTING_SHARDS.ilog2())) as usize
    }

    fn compute_approx_bytes(&self) -> usize {
        let posting_entries: usize = self
            .shards
            .iter()
            .flat_map(|s| s.values())
            .map(vec_entry_bytes)
            .sum();
        let file_entries: usize = self.file_trigrams.values().map(vec_entry_bytes).sum();
        posting_entries + file_entries + self.overflow_files.capacity() * 4
    }

    /// Extend a scoped index with previously unloaded, distinct file IDs.
    /// For a majority-new expansion, reuse the retained vectors to emit sorted
    /// posting lists once instead of inserting each new ID into the middle.
    pub(super) fn extend_new_files(mut self, mut entries: Vec<(u32, Option<Vec<u32>>)>) -> Self {
        let retained_count = self.file_trigrams.len() + self.overflow_files.len();
        if entries.len() < Self::PARALLEL_BATCH_THRESHOLD || entries.len() < retained_count {
            self.batch_update_files(&[], entries);
            return self;
        }
        drop(self.shards);
        entries.reserve(retained_count);
        entries.extend(
            self.file_trigrams
                .into_iter()
                .map(|(id, tris)| (id, Some(tris))),
        );
        entries.extend(self.overflow_files.into_iter().map(|id| (id, None)));
        Self::build_from_files(entries)
    }

    /// Incrementally removes `file_id` from all posting lists.
    fn remove_file(&mut self, file_id: u32) {
        let mut delta: isize = 0;
        if let Some(old_tris) = self.file_trigrams.remove(&file_id) {
            delta -= vec_entry_bytes(&old_tris) as isize;
            for tri in old_tris {
                let shard = &mut self.shards[Self::shard_idx(tri)];
                if let Some(list) = shard.get_mut(&tri) {
                    let before = vec_entry_bytes(list) as isize;
                    if let Ok(pos) = list.binary_search(&file_id) {
                        list.remove(pos);
                    }
                    if list.is_empty() {
                        shard.remove(&tri);
                        delta -= before;
                    } else {
                        delta += vec_entry_bytes(list) as isize - before;
                    }
                }
            }
        }
        let ov_before = self.overflow_files.capacity() * 4;
        if let Ok(pos) = self.overflow_files.binary_search(&file_id) {
            self.overflow_files.remove(pos);
        }
        delta += (self.overflow_files.capacity() * 4) as isize - ov_before as isize;
        self.cached_approx_bytes = apply_byte_delta(self.cached_approx_bytes, delta);
    }

    /// Incrementally replaces or inserts `file_id`'s trigrams.
    fn upsert_file(&mut self, file_id: u32, maybe_tris: Option<Vec<u32>>) {
        self.remove_file(file_id);
        let mut delta: isize = 0;
        match maybe_tris {
            Some(tris) => {
                for &tri in &tris {
                    let shard = &mut self.shards[Self::shard_idx(tri)];
                    let existed = shard.contains_key(&tri);
                    let list = shard.entry(tri).or_default();
                    let before = if existed {
                        vec_entry_bytes(list) as isize
                    } else {
                        0
                    };
                    match list.binary_search(&file_id) {
                        Ok(_) => {}
                        Err(pos) => list.insert(pos, file_id),
                    }
                    delta += vec_entry_bytes(list) as isize - before;
                }
                delta += vec_entry_bytes(&tris) as isize;
                self.file_trigrams.insert(file_id, tris);
            }
            None => {
                let ov_before = self.overflow_files.capacity() * 4;
                match self.overflow_files.binary_search(&file_id) {
                    Ok(_) => {}
                    Err(pos) => self.overflow_files.insert(pos, file_id),
                }
                delta += (self.overflow_files.capacity() * 4) as isize - ov_before as isize;
            }
        }
        self.cached_approx_bytes = apply_byte_delta(self.cached_approx_bytes, delta);
    }

    /// Batch-applies removals and upserts across all 16 posting shards in parallel when beneficial.
    pub(super) fn batch_update_files(
        &mut self,
        remove_ids: &[u32],
        upserts: Vec<(u32, Option<Vec<u32>>)>,
    ) {
        let total_files = remove_ids.len() + upserts.len();
        if total_files == 0 {
            return;
        }
        if total_files < Self::PARALLEL_BATCH_THRESHOLD {
            let remove_set: std::collections::HashSet<u32> = remove_ids.iter().copied().collect();
            for &id in remove_ids {
                self.remove_file(id);
            }
            for (id, tris) in upserts {
                if !remove_set.contains(&id) {
                    self.upsert_file(id, tris);
                }
            }
            return;
        }

        let mut delta: isize = 0;
        let mut shard_removals: [Vec<(u32, u32)>; POSTING_SHARDS] =
            std::array::from_fn(|_| Vec::new());
        let mut shard_additions: [Vec<(u32, u32)>; POSTING_SHARDS] =
            std::array::from_fn(|_| Vec::new());

        let ov_before = self.overflow_files.capacity() * 4;
        let remove_from_overflow = |fid: u32, ov: &mut Vec<u32>| {
            if let Ok(pos) = ov.binary_search(&fid) {
                ov.remove(pos);
            }
        };

        for &fid in remove_ids {
            if let Some(old_tris) = self.file_trigrams.remove(&fid) {
                delta -= vec_entry_bytes(&old_tris) as isize;
                for tri in old_tris {
                    shard_removals[Self::shard_idx(tri)].push((tri, fid));
                }
            }
            remove_from_overflow(fid, &mut self.overflow_files);
        }

        // Defensively deduplicate `upserts` (last wins) and suppress ids also in `remove_ids`
        // so shard additions can never leave orphan postings behind.
        let remove_set: std::collections::HashSet<u32> = remove_ids.iter().copied().collect();
        let mut dedup_upserts: Vec<(u32, Option<Vec<u32>>)> = Vec::with_capacity(upserts.len());
        let mut upsert_pos: FastU32Map<usize> =
            FastU32Map::with_capacity_and_hasher(upserts.len(), FastU32BuildHasher);
        for (fid, maybe_tris) in upserts {
            if remove_set.contains(&fid) {
                continue;
            }
            if let Some(&pos) = upsert_pos.get(&fid) {
                dedup_upserts[pos].1 = maybe_tris;
            } else {
                upsert_pos.insert(fid, dedup_upserts.len());
                dedup_upserts.push((fid, maybe_tris));
            }
        }

        for (fid, maybe_tris) in dedup_upserts {
            if let Some(old_tris) = self.file_trigrams.remove(&fid) {
                delta -= vec_entry_bytes(&old_tris) as isize;
                for tri in old_tris {
                    shard_removals[Self::shard_idx(tri)].push((tri, fid));
                }
            }
            remove_from_overflow(fid, &mut self.overflow_files);

            match maybe_tris {
                Some(tris) => {
                    for &tri in &tris {
                        shard_additions[Self::shard_idx(tri)].push((tri, fid));
                    }
                    delta += vec_entry_bytes(&tris) as isize;
                    self.file_trigrams.insert(fid, tris);
                }
                None => {
                    if let Err(pos) = self.overflow_files.binary_search(&fid) {
                        self.overflow_files.insert(pos, fid);
                    }
                }
            }
        }
        delta += (self.overflow_files.capacity() * 4) as isize - ov_before as isize;

        let shard_deltas: isize = self
            .shards
            .par_iter_mut()
            .enumerate()
            .map(|(shard_idx, shard)| {
                let mut local_delta: isize = 0;
                for &(tri, fid) in &shard_removals[shard_idx] {
                    if let Some(list) = shard.get_mut(&tri) {
                        let before = vec_entry_bytes(list) as isize;
                        if let Ok(pos) = list.binary_search(&fid) {
                            list.remove(pos);
                        }
                        if list.is_empty() {
                            shard.remove(&tri);
                            local_delta -= before;
                        } else {
                            local_delta += vec_entry_bytes(list) as isize - before;
                        }
                    }
                }
                for &(tri, fid) in &shard_additions[shard_idx] {
                    let existed = shard.contains_key(&tri);
                    let list = shard.entry(tri).or_default();
                    let before = if existed {
                        vec_entry_bytes(list) as isize
                    } else {
                        0
                    };
                    if let Err(pos) = list.binary_search(&fid) {
                        list.insert(pos, fid);
                    }
                    local_delta += vec_entry_bytes(list) as isize - before;
                }
                local_delta
            })
            .sum();

        self.cached_approx_bytes = apply_byte_delta(self.cached_approx_bytes, delta + shard_deltas);
    }

    /// Returns the number of indexed unique trigrams currently stored for `file_id`.
    pub(super) fn file_trigram_count(&self, file_id: u32) -> usize {
        self.file_trigrams.get(&file_id).map_or(0, Vec::len)
    }

    /// Approximate memory footprint of the trigram index in bytes in O(1) time.
    #[inline]
    pub(super) fn approx_bytes(&self) -> usize {
        self.cached_approx_bytes
    }

    /// Queries candidate file IDs for a plain literal string.
    pub fn query_literal(&self, pattern: &str, case_sensitive: bool) -> TrigramQueryResult {
        if pattern.len() < 3 || (!case_sensitive && !literal_supports_ascii_folding(pattern)) {
            return TrigramQueryResult::All;
        }
        let tris = literal_trigrams(pattern.as_bytes());
        let mut out = self.intersect_trigrams(&tris);
        merge_sorted_in_place(&mut out, &self.overflow_files);
        TrigramQueryResult::Candidates(out)
    }

    /// Queries candidate file IDs for a regex pattern via sound mandatory-literal extraction.
    pub fn query_regex(&self, pattern: &str, case_sensitive: bool) -> TrigramQueryResult {
        if pattern.len() < 3 {
            return TrigramQueryResult::All;
        }
        let Some(branches) = extract_sound_regex_literal_branches(pattern, case_sensitive) else {
            return TrigramQueryResult::All;
        };
        let mut combined: Vec<u32> = Vec::new();
        for branch in branches {
            let branch_hits = self.intersect_trigrams(&branch.trigrams);
            merge_sorted_in_place(&mut combined, &branch_hits);
            if combined.len() == self.file_trigrams.len() {
                break;
            }
        }
        merge_sorted_in_place(&mut combined, &self.overflow_files);
        TrigramQueryResult::Candidates(combined)
    }

    /// Queries the union of multiple literal strings (e.g. caller targets in `diff_impact`).
    pub fn query_any_literals(
        &self,
        patterns: &[&str],
        case_sensitive: bool,
    ) -> TrigramQueryResult {
        if patterns.is_empty() {
            return TrigramQueryResult::Candidates(Vec::new());
        }
        let mut combined: Vec<u32> = Vec::new();
        for pat in patterns {
            match self.query_literal(pat, case_sensitive) {
                TrigramQueryResult::All => return TrigramQueryResult::All,
                TrigramQueryResult::Candidates(ids) => merge_sorted_in_place(&mut combined, &ids),
            }
        }
        TrigramQueryResult::Candidates(combined)
    }

    fn intersect_trigrams(&self, tris: &[u32]) -> Vec<u32> {
        let mut lists: Vec<&[u32]> = Vec::with_capacity(tris.len());
        let (mut first, mut last) = (u32::MIN, u32::MAX);
        for &tri in tris {
            let Some(list) = self.shards[Self::shard_idx(tri)].get(&tri) else {
                return Vec::new();
            };
            let (Some(&lo), Some(&hi)) = (list.first(), list.last()) else {
                return Vec::new();
            };
            first = first.max(lo);
            last = last.min(hi);
            if first > last {
                return Vec::new();
            }
            lists.push(list);
        }
        lists.sort_unstable_by_key(|l| l.len());
        let mut acc = lists[0].to_vec();
        for (i, next) in lists.iter().enumerate().skip(1) {
            // All remaining postings cover every indexed file. Overflow is merged separately.
            if acc.is_empty() || next.len() == self.file_trigrams.len() {
                break;
            }
            if acc.len() <= 8 {
                // Finish each surviving ID on its first miss, without materializing more sets.
                acc.retain(|id| lists[i..].iter().all(|list| list.binary_search(id).is_ok()));
                break;
            }
            acc = intersect_sorted(&acc, next);
        }
        acc
    }
}

// Use the matcher's Unicode simple-fold table, including reverse mappings. The two
// non-ASCII folds of ASCII letters in documents are already covered by overflow_files.
fn literal_supports_ascii_folding(pattern: &str) -> bool {
    pattern.is_ascii()
        || pattern.chars().all(|ch| {
            if ch.is_ascii() {
                return true;
            }
            let mut class = ClassUnicode::new([ClassUnicodeRange::new(ch, ch)]);
            class.try_case_fold_simple().is_ok()
                && matches!(class.ranges(), [range] if range.start() == range.end())
        })
}

fn literal_trigrams(bytes: &[u8]) -> Vec<u32> {
    if bytes.len() < 3 {
        return Vec::new();
    }
    let mut tris: Vec<u32> = bytes
        .windows(3)
        .map(|w| pack_trigram(w[0], w[1], w[2]))
        .collect();
    tris.sort_unstable();
    tris.dedup();
    tris
}

fn intersect_sorted(a: &[u32], b: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(a.len().min(b.len()));
    if b.len() > a.len().saturating_mul(8) {
        // Galloping binary search when one posting list is much larger.
        let mut start = 0usize;
        for &x in a {
            match b[start..].binary_search(&x) {
                Ok(off) => {
                    out.push(x);
                    start += off + 1;
                }
                Err(off) => {
                    start += off;
                }
            }
            if start >= b.len() {
                break;
            }
        }
        return out;
    }

    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                out.push(a[i]);
                i += 1;
                j += 1;
            }
        }
    }
    out
}

fn merge_sorted_in_place(dst: &mut Vec<u32>, src: &[u32]) {
    if src.is_empty() {
        return;
    }
    if dst.is_empty() {
        dst.extend_from_slice(src);
        return;
    }
    let mut merged = Vec::with_capacity(dst.len() + src.len());
    let (mut i, mut j) = (0usize, 0usize);
    while i < dst.len() && j < src.len() {
        match dst[i].cmp(&src[j]) {
            std::cmp::Ordering::Less => {
                merged.push(dst[i]);
                i += 1;
            }
            std::cmp::Ordering::Greater => {
                merged.push(src[j]);
                j += 1;
            }
            std::cmp::Ordering::Equal => {
                merged.push(dst[i]);
                i += 1;
                j += 1;
            }
        }
    }
    merged.extend_from_slice(&dst[i..]);
    merged.extend_from_slice(&src[j..]);
    *dst = merged;
}

// Charge every fork against the whole expression, including nested alternatives and
// products of adjacent groups. A large prefix must not be copied into 32 large buffers.
const MAX_REGEX_BRANCHES: usize = 32;
const MAX_REGEX_EXPANDED_BYTES: usize = 64 * 1024;

#[derive(Clone, Default)]
struct RegexBranch {
    run: Vec<u8>,
    trigrams: Vec<u32>,
}

impl RegexBranch {
    fn flush(&mut self) {
        self.trigrams
            .extend(self.run.windows(3).map(|w| pack_trigram(w[0], w[1], w[2])));
        self.run.clear();
    }
}

/// Every possible match must contain all the trigrams in at least one branch.
fn extract_sound_regex_literal_branches(
    pattern: &str,
    case_sensitive: bool,
) -> Option<Vec<RegexBranch>> {
    let hir = regex_syntax::ParserBuilder::new()
        .case_insensitive(!case_sensitive)
        .build()
        .parse(pattern)
        .ok()?;
    let mut branches = vec![RegexBranch::default()];
    let mut forks =
        (MAX_REGEX_EXPANDED_BYTES / pattern.len().max(1)).clamp(1, MAX_REGEX_BRANCHES) - 1;
    collect_hir_mandatory_runs(&hir, &mut branches, &mut forks);
    for branch in &mut branches {
        branch.flush();
        if branch.trigrams.is_empty() {
            return None;
        }
        branch.trigrams.sort_unstable();
        branch.trigrams.dedup();
    }
    Some(branches)
}

fn expand_choices<T>(
    choices: &[T],
    branches: &mut Vec<RegexBranch>,
    forks: &mut usize,
    extend: impl Fn(&T, &mut Vec<RegexBranch>, &mut usize),
) {
    let Some((first, rest)) = choices.split_first() else {
        return;
    };
    let cost = branches.len().saturating_mul(rest.len());
    if cost > *forks {
        // Treat the entire group as a gap. Keeping only some arms would lose matches.
        branches.iter_mut().for_each(RegexBranch::flush);
        return;
    }
    *forks -= cost;
    let mut expanded = Vec::with_capacity(cost);
    for choice in rest {
        let mut group = branches.clone();
        extend(choice, &mut group, forks);
        expanded.append(&mut group);
    }
    extend(first, branches, forks);
    branches.append(&mut expanded);
}

/// Returns `Some(ascii_lower)` when `cls` matches only a single ASCII byte (optionally with its
/// ASCII case twin and the two Unicode codepoints `U+017F`/`U+212A` that fold to ASCII `s`/`k`,
/// whose files are already kept in `overflow_files`).
fn single_ascii_folded_byte(cls: &Class) -> Option<u8> {
    let mut base: Option<u8> = None;
    let mut accept_ascii = |b: u8| -> bool {
        let lower = b.to_ascii_lowercase();
        match base {
            Some(prev) => prev == lower,
            None => {
                base = Some(lower);
                true
            }
        }
    };
    match cls {
        Class::Unicode(u) => {
            let mut extra_k = false;
            let mut extra_s = false;
            for r in u.iter() {
                if r.start() != r.end() {
                    return None;
                }
                let ch = r.start();
                if ch.is_ascii() {
                    if !accept_ascii(ch as u8) {
                        return None;
                    }
                } else if ch == '\u{212A}' {
                    extra_k = true;
                } else if ch == '\u{017F}' {
                    extra_s = true;
                } else {
                    return None;
                }
            }
            let b = base?;
            if (extra_k && b != b'k') || (extra_s && b != b's') {
                return None;
            }
            Some(b)
        }
        Class::Bytes(bs) => {
            for r in bs.iter() {
                if r.start() != r.end() || !r.start().is_ascii() || !accept_ascii(r.start()) {
                    return None;
                }
            }
            base
        }
    }
}

/// HIR can turn one-character alternatives into a class. Collapse ASCII case
/// twins before charging the branch budget, just as the index folds their bytes.
fn expand_small_literals(hir: &Hir, branches: &mut Vec<RegexBranch>, forks: &mut usize) -> bool {
    if *forks == 0 {
        return false;
    }
    let seq = regex_syntax::hir::literal::Extractor::new()
        .limit_class(16)
        .limit_repeat(4)
        .limit_total(MAX_REGEX_BRANCHES)
        .extract(hir);
    // Only complete alternatives can be concatenated with the following run.
    let Some(literals) = seq.literals().filter(|_| seq.is_exact()) else {
        return false;
    };
    let mut choices: Vec<_> = literals
        .iter()
        .map(|lit| lit.as_bytes().to_ascii_lowercase())
        .collect();
    choices.sort_unstable();
    choices.dedup();
    expand_choices(&choices, branches, forks, |bytes, group, _| {
        for branch in group {
            branch.run.extend_from_slice(bytes);
        }
    });
    true
}

fn collect_hir_mandatory_runs(hir: &Hir, branches: &mut Vec<RegexBranch>, forks: &mut usize) {
    match hir.kind() {
        HirKind::Empty | HirKind::Look(_) => {}
        HirKind::Literal(lit) => {
            // The HIR translator has already expanded case variants into classes,
            // including local (?i:...) and (?-i:...) switches.
            for branch in branches {
                branch.run.extend_from_slice(&lit.0);
            }
        }
        HirKind::Capture(cap) => collect_hir_mandatory_runs(&cap.sub, branches, forks),
        HirKind::Concat(subs) => {
            for sub in subs {
                collect_hir_mandatory_runs(sub, branches, forks);
            }
        }
        HirKind::Alternation(subs) => {
            expand_choices(subs, branches, forks, collect_hir_mandatory_runs);
        }
        HirKind::Class(cls) => {
            if let Some(byte) = single_ascii_folded_byte(cls) {
                for branch in branches {
                    branch.run.push(byte);
                }
            } else if !expand_small_literals(hir, branches, forks) {
                branches.iter_mut().for_each(RegexBranch::flush);
            }
        }
        HirKind::Repetition(rep) if rep.min == 0 && rep.max == Some(1) => {
            let choices = [None, Some(rep.sub.as_ref())];
            expand_choices(&choices, branches, forks, |choice, group, forks| {
                if let Some(sub) = choice {
                    collect_hir_mandatory_runs(sub, group, forks);
                }
            });
        }
        HirKind::Repetition(rep) => {
            if rep.max == Some(rep.min)
                && rep.min <= 4
                && expand_small_literals(hir, branches, forks)
            {
                return;
            }
            // For an unbounded or large repetition, only its first copy is
            // mandatory. A suffix need not immediately follow that copy.
            if rep.min > 0 {
                collect_hir_mandatory_runs(&rep.sub, branches, forks);
            }
            branches.iter_mut().for_each(RegexBranch::flush);
        }
    }
}

#[cfg(test)]
mod query_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn build_sample_index() -> TrigramIndex {
        let docs = [
            (
                0u32,
                b"fn extract_symbols(path: &Path) -> Vec<OutlineSymbol>".as_slice(),
            ),
            (
                1u32,
                b"pub fn dispatch_bus_event(ev: &Event) { coreComputeOrder(); }".as_slice(),
            ),
            (2u32, b"let fobar = 1; // missing second o".as_slice()),
            (3u32, b"let foobar = 2; // has both o".as_slice()),
            (4u32, "中文测试函数 handle_utf8_payload()".as_bytes()),
        ];
        let entries = docs
            .iter()
            .map(|(id, bytes)| (*id, extract_unique_trigrams(bytes)))
            .collect();
        TrigramIndex::build_from_files(entries)
    }

    #[test]
    fn literal_and_case_insensitive_queries_prune_accurately() {
        let idx = build_sample_index();
        assert_eq!(
            idx.query_literal("extract_symbols", true),
            TrigramQueryResult::Candidates(vec![0])
        );
        assert_eq!(
            idx.query_literal("EXTRACT_SYMBOLS", false),
            TrigramQueryResult::Candidates(vec![0])
        );
        assert_eq!(idx.query_literal("fn", true), TrigramQueryResult::All);
        assert_eq!(
            idx.query_literal("中文测试", true),
            TrigramQueryResult::Candidates(vec![4])
        );
    }

    #[test]
    fn regex_soundness_handles_quantifiers_and_alternation() {
        let idx = build_sample_index();
        // `foo?bar` MUST include both `fobar` (id 2) and `foobar` (id 3).
        assert_eq!(
            idx.query_regex(r"foo?bar", true),
            TrigramQueryResult::Candidates(vec![2, 3])
        );
        assert_eq!(
            idx.query_regex(r"extract_symbols|dispatch_bus_event", true),
            TrigramQueryResult::Candidates(vec![0, 1])
        );
        assert_eq!(
            idx.query_regex(r"\b(?:coreComputeOrder)\b", true),
            TrigramQueryResult::Candidates(vec![1])
        );
        // Unbounded alternation branch falls back to All soundly.
        assert_eq!(
            idx.query_regex(r"extract_symbols|ab", true),
            TrigramQueryResult::All
        );
    }

    #[test]
    fn expanded_index_preserves_interleaved_ids_and_overflow_in_both_update_paths() {
        let retained = vec![(4, extract_unique_trigrams(b"old shared")), (7, None)];
        let added = [
            (3, extract_unique_trigrams(b"new shared")),
            (8, None),
            (1, extract_unique_trigrams(b"only new")),
            (6, extract_unique_trigrams(b"new shared again")),
        ];
        for n in [1, added.len()] {
            let expected = TrigramIndex::build_from_files(
                retained.iter().chain(&added[..n]).cloned().collect(),
            );
            let mut actual = TrigramIndex::build_from_files(retained.clone())
                .extend_new_files(added[..n].to_vec());
            assert_eq!(actual.shards, expected.shards);
            assert_eq!(actual.overflow_files, expected.overflow_files);
            assert_eq!(actual.file_trigrams, expected.file_trigrams);
            assert_eq!(actual.approx_bytes(), actual.compute_approx_bytes());
            actual.remove_file(4);
            actual.remove_file(7);
            let fresh = TrigramIndex::build_from_files(added[..n].to_vec());
            assert_eq!(actual.shards, fresh.shards);
            assert_eq!(actual.overflow_files, fresh.overflow_files);
        }
    }

    #[test]
    fn trigram_dedup_rehashes_retained_keys_into_their_new_slots() {
        let mut table = TrigramDedupTable::new(2048);
        table.reset_for(40);
        let keys: Vec<_> = (0..=255).map(|first| (first << 16) | 0x6172).collect();
        for &key in &keys {
            assert!(table.insert(key));
        }
        table.grow_preserving(&keys);
        for &key in &keys {
            assert!(!table.insert(key));
            assert!(table.insert(key ^ 1));
        }
        table.reset_for(40);
        assert!(keys.iter().all(|&key| table.insert(key)));
    }

    #[test]
    fn incremental_upsert_and_remove_keep_postings_consistent() {
        let mut idx = build_sample_index();
        idx.upsert_file(1, extract_unique_trigrams(b"fn totally_new_handler() {}"));
        assert_eq!(
            idx.query_literal("dispatch_bus_event", true),
            TrigramQueryResult::Candidates(vec![])
        );
        assert_eq!(
            idx.query_literal("totally_new_handler", true),
            TrigramQueryResult::Candidates(vec![1])
        );
        idx.remove_file(1);
        assert_eq!(
            idx.query_literal("totally_new_handler", true),
            TrigramQueryResult::Candidates(vec![])
        );
    }

    #[test]
    fn regex_multi_char_escapes_and_nested_posix_classes_never_false_negative() {
        let docs = [
            (0u32, b"fooAbar".as_slice()),
            (1u32, b"barfoo".as_slice()),
            (2u32, b"Xfoo".as_slice()),
            (3u32, b"afoo".as_slice()),
            (4u32, b"]foo".as_slice()),
            (
                5u32,
                "kelvin_\u{212A}elvin and long_\u{017F}tring".as_bytes(),
            ),
        ];
        let entries = docs
            .iter()
            .map(|(id, bytes)| (*id, extract_unique_trigrams(bytes)))
            .collect();
        let idx = TrigramIndex::build_from_files(entries);

        let contains = |res: TrigramQueryResult, id: u32| match res {
            TrigramQueryResult::All => true,
            TrigramQueryResult::Candidates(ids) => ids.contains(&id),
        };

        // Multi-char escapes must NOT leak hex digits or property letters into literal runs.
        assert!(contains(idx.query_regex(r"foo\x41bar", true), 0));
        assert!(contains(idx.query_regex(r"foo\x{41}bar", true), 0));
        assert!(contains(idx.query_regex(r"bar\u0041?foo", true), 1));
        assert!(contains(idx.query_regex(r"bar\u{0041}?foo", true), 1));
        assert!(contains(idx.query_regex(r"\pLfoo", true), 2));
        assert!(contains(idx.query_regex(r"\p{Latin}foo", true), 2));

        // Nested and POSIX character classes must NOT leak outer `]` into `"]foo"`.
        assert!(contains(idx.query_regex(r"[[:alpha:]]foo", true), 3));
        assert!(contains(idx.query_regex(r"[a-z&&[^c]]foo", true), 3));
        assert!(contains(idx.query_regex(r"[]a]foo", true), 3));
        assert!(contains(idx.query_regex(r"[]a]foo", true), 4));
        assert!(contains(idx.query_regex(r"[^]b]foo", true), 3));
        assert!(contains(
            idx.query_regex(r"[[:alpha:]]foo|bar\u0041?foo", true),
            1
        ));
        assert!(contains(
            idx.query_regex(r"[[:alpha:]]foo|bar\u0041?foo", true),
            3
        ));

        // Rare Unicode characters folding to ASCII ('K' -> 'k', 'ſ' -> 's') stay in overflow_files.
        assert!(contains(idx.query_literal("kelvin", false), 5));
        assert!(contains(idx.query_literal("string", false), 5));
    }

    #[test]
    fn batch_update_files_matches_exact_bytes_and_queries() {
        let initial: Vec<(u32, Option<Vec<u32>>)> = (1..=12u32)
            .map(|id| {
                let body = format!("pub fn alpha_item_{id}() {{ let v = common_tok; }}\n");
                (id, extract_unique_trigrams(body.as_bytes()))
            })
            .collect();
        let mut idx = TrigramIndex::build_from_files(initial);
        assert_eq!(idx.approx_bytes(), idx.compute_approx_bytes());

        let upserts: Vec<(u32, Option<Vec<u32>>)> = (1..=6u32)
            .map(|id| {
                let body = format!("pub fn beta_updated_{id}() {{ let z = fresh_tok; }}\n");
                (id, extract_unique_trigrams(body.as_bytes()))
            })
            .chain(std::iter::once((7u32, None)))
            .collect();
        idx.batch_update_files(&[10, 11, 12], upserts);

        assert_eq!(idx.approx_bytes(), idx.compute_approx_bytes());
        assert_eq!(
            idx.query_literal("alpha_item_10", true),
            TrigramQueryResult::Candidates(vec![7])
        );
        assert_eq!(
            idx.query_literal("beta_updated_3", true),
            TrigramQueryResult::Candidates(vec![3, 7])
        );
        assert_eq!(
            idx.query_literal("alpha_item_8", true),
            TrigramQueryResult::Candidates(vec![7, 8])
        );
    }

    use proptest::prelude::*;

    fn trigram_prop_cfg() -> ProptestConfig {
        ProptestConfig {
            cases: 64,
            failure_persistence: None,
            ..ProptestConfig::default()
        }
    }

    fn trigram_doc_strategy() -> impl Strategy<Value = String> {
        const TOKS: &[&str] = &[
            "foo",
            "bar",
            "baz",
            "FOO",
            "Bar",
            "123",
            "_id",
            " ",
            "\n",
            "中",
            "\u{017F}tr",
            "\u{212A}el",
        ];
        prop::collection::vec(prop::sample::select(TOKS), 1..12).prop_map(|v| v.concat())
    }

    fn trigram_regex_atom_strategy() -> impl Strategy<Value = String> {
        prop_oneof![
            3 => prop::sample::select(
                &[
                    "foo",
                    "bar",
                    "baz",
                    "FOO",
                    "Bar",
                    "123",
                    "_id",
                    "str",
                    "kel",
                    "中",
                    "中文",
                    "\u{017F}tr",
                    "\u{212A}el",
                ][..],
            )
            .prop_map(str::to_string),
            1 => prop::sample::select(
                &[
                    "[a-z]",
                    "[a-z_]+",
                    "[A-Za-z0-9_]",
                    "[[:alpha:]]",
                    r"\d{1,3}",
                    r"\w+",
                    ".",
                ][..],
            )
            .prop_map(str::to_string),
        ]
    }

    fn trigram_regex_strategy() -> impl Strategy<Value = String> {
        let leaf = trigram_regex_atom_strategy();
        let node = leaf.prop_recursive(2, 12, 3, |inner| {
            prop_oneof![
                2 => (inner.clone(), inner.clone()).prop_map(|(a, b)| format!("{a}{b}")),
                1 => (inner.clone(), prop::sample::select(&["?", "*", "+"][..]))
                    .prop_map(|(a, q)| format!("(?:{a}){q}")),
                1 => (inner.clone(), inner).prop_map(|(a, b)| format!("(?:{a}|{b})")),
            ]
        });
        (any::<bool>(), node).prop_map(
            |(ci_inline, pat)| {
                if ci_inline { format!("(?i){pat}") } else { pat }
            },
        )
    }

    fn extract_char_fragment(doc: &str, start_seed: usize, len_seed: usize) -> Option<String> {
        let indices: Vec<usize> = doc.char_indices().map(|(i, _)| i).collect();
        if indices.is_empty() {
            return None;
        }
        let start_idx = start_seed % indices.len();
        let max_chars = (indices.len() - start_idx).min(5);
        let take_chars = (len_seed % max_chars).max(1);
        let start_byte = indices[start_idx];
        let end_byte = indices
            .get(start_idx + take_chars)
            .copied()
            .unwrap_or(doc.len());
        let frag = &doc[start_byte..end_byte];
        (!frag.trim().is_empty()).then(|| frag.to_string())
    }

    proptest! {
        #![proptest_config(trigram_prop_cfg())]

        #[test]
        fn trigram_regex_query_never_false_negatives_across_random_docs_and_patterns(
            docs in prop::collection::vec(trigram_doc_strategy(), 2..7),
            pattern in trigram_regex_strategy(),
            case_sensitive in any::<bool>(),
            frag_doc_seed in any::<usize>(),
            frag_start_seed in any::<usize>(),
            frag_len_seed in any::<usize>(),
        ) {
            let Ok(re) = regex::RegexBuilder::new(&pattern)
                .case_insensitive(!case_sensitive)
                .build()
            else {
                return Ok(());
            };
            // Exercise both normal indexed postings and overflow/hot paths (including \u{017F} / \u{212A}).
            let entries: Vec<(u32, Option<Vec<u32>>)> = docs
                .iter()
                .enumerate()
                .map(|(id, body)| (id as u32, extract_unique_trigrams(body.as_bytes())))
                .collect();
            let idx = TrigramIndex::build_from_files(entries);
            let split = docs.len() / 2;
            let inc_init: Vec<(u32, Option<Vec<u32>>)> = docs[..split]
                .iter()
                .enumerate()
                .map(|(id, body)| (id as u32, extract_unique_trigrams(body.as_bytes())))
                .collect();
            let inc_rest: Vec<(u32, Option<Vec<u32>>)> = docs[split..]
                .iter()
                .enumerate()
                .map(|(off, body)| ((split + off) as u32, extract_unique_trigrams(body.as_bytes())))
                .collect();
            let inc_idx = TrigramIndex::build_from_files(inc_init).extend_new_files(inc_rest);

            let check_hits = |res: &TrigramQueryResult, id: u32, ctx: &str| -> Result<(), TestCaseError> {
                let found = match res {
                    TrigramQueryResult::All => true,
                    TrigramQueryResult::Candidates(ids) => ids.contains(&id),
                };
                prop_assert!(found, "trigram false negative ({ctx}) id={id} res={res:?}");
                Ok(())
            };

            let res_cold = idx.query_regex(&pattern, case_sensitive);
            let res_hot = inc_idx.query_regex(&pattern, case_sensitive);
            for (id, body) in docs.iter().enumerate() {
                if re.is_match(body) {
                    check_hits(&res_cold, id as u32, &format!("regex cold pat={pattern:?} cs={case_sensitive} doc={body:?}"))?;
                    check_hits(&res_hot, id as u32, &format!("regex hot pat={pattern:?} cs={case_sensitive} doc={body:?}"))?;
                }
            }

            // Directly extract a real fragment from a generated document and test literal, regex, and union paths.
            if let Some(frag) = extract_char_fragment(&docs[frag_doc_seed % docs.len()], frag_start_seed, frag_len_seed) {
                let escaped = regex::escape(&frag);
                let combined_pat = format!("(?:{pattern}|{escaped})");
                let frag_re = regex::RegexBuilder::new(&escaped)
                    .case_insensitive(!case_sensitive)
                    .build()
                    .expect("escaped fragment regex");
                let comb_re = regex::RegexBuilder::new(&combined_pat)
                    .case_insensitive(!case_sensitive)
                    .build()
                    .expect("combined regex");

                let lit_cold = idx.query_literal(&frag, case_sensitive);
                let lit_hot = inc_idx.query_literal(&frag, case_sensitive);
                let any_cold = idx.query_any_literals(&[&frag, "absent_xyz"], case_sensitive);
                let comb_cold = idx.query_regex(&combined_pat, case_sensitive);
                let comb_hot = inc_idx.query_regex(&combined_pat, case_sensitive);

                for (id, body) in docs.iter().enumerate() {
                    if frag_re.is_match(body) {
                        check_hits(&lit_cold, id as u32, &format!("lit cold frag={frag:?} doc={body:?}"))?;
                        check_hits(&lit_hot, id as u32, &format!("lit hot frag={frag:?} doc={body:?}"))?;
                        check_hits(&any_cold, id as u32, &format!("any_lit cold frag={frag:?} doc={body:?}"))?;
                    }
                    if comb_re.is_match(body) {
                        check_hits(&comb_cold, id as u32, &format!("comb cold pat={combined_pat:?} doc={body:?}"))?;
                        check_hits(&comb_hot, id as u32, &format!("comb hot pat={combined_pat:?} doc={body:?}"))?;
                    }
                }
            }
        }

        #[test]
        fn trigram_incremental_updates_match_fresh_build_and_exact_byte_accounting(
            ops in prop::collection::vec(
                (0u32..10, prop::option::of(trigram_doc_strategy())),
                1..20,
            ),
            batch_removals in prop::collection::vec(0u32..10, 0..4),
            batch_upserts in prop::collection::vec((0u32..10, prop::option::of(trigram_doc_strategy())), 0..5),
            probe in prop::sample::select(&["foo", "foobar", "123", "bar"][..]),
            query_doc_seed in any::<usize>(),
            query_len_seed in any::<usize>(),
        ) {
            let mut idx = TrigramIndex::default();
            let mut oracle: std::collections::BTreeMap<u32, Option<Vec<u32>>> =
                std::collections::BTreeMap::new();
            let mut oracle_docs = std::collections::BTreeMap::new();
            let check_hits = |res: &TrigramQueryResult, id: u32, ctx: &str| -> Result<(), TestCaseError> {
                let found = match res {
                    TrigramQueryResult::All => true,
                    TrigramQueryResult::Candidates(ids) => ids.contains(&id),
                };
                prop_assert!(found, "trigram false negative ({ctx}) id={id} res={res:?}");
                Ok(())
            };

            for (id, maybe_doc) in ops {
                match maybe_doc {
                    Some(body) => {
                        let tris = extract_unique_trigrams(body.as_bytes());
                        idx.upsert_file(id, tris.clone());
                        oracle.insert(id, tris);
                        oracle_docs.insert(id, body);
                    }
                    None => {
                        idx.remove_file(id);
                        oracle.remove(&id);
                        oracle_docs.remove(&id);
                    }
                }
                prop_assert_eq!(idx.approx_bytes(), idx.compute_approx_bytes());
            }

            let mut upserts_vec: Vec<(u32, Option<Vec<u32>>)> = Vec::with_capacity(batch_upserts.len());
            for (id, maybe_doc) in batch_upserts {
                let tris = match maybe_doc {
                    Some(body) => {
                        oracle_docs.insert(id, body.clone());
                        extract_unique_trigrams(body.as_bytes())
                    }
                    None => {
                        oracle_docs.remove(&id);
                        None
                    }
                };
                oracle.insert(id, tris.clone());
                upserts_vec.push((id, tris));
            }
            for r in &batch_removals {
                oracle.remove(r);
                oracle_docs.remove(r);
            }
            idx.batch_update_files(&batch_removals, upserts_vec);
            prop_assert_eq!(idx.approx_bytes(), idx.compute_approx_bytes());

            let fresh = TrigramIndex::build_from_files(oracle.into_iter().collect());
            for cs in [true, false] {
                prop_assert_eq!(idx.query_literal(probe, cs), fresh.query_literal(probe, cs));
            }

            let query_docs: Vec<_> = oracle_docs.iter().collect();
            if !query_docs.is_empty() {
                let query_start = query_doc_seed % query_docs.len();
                let query = (0..query_docs.len()).find_map(|offset| {
                    let body = query_docs[(query_start + offset) % query_docs.len()].1;
                    (0..body.chars().count())
                        .find_map(|start| extract_char_fragment(body, start, query_len_seed))
                });

                if let Some(literal) = query {
                    let pattern = regex::escape(&literal);
                    for case_sensitive in [true, false] {
                        let re = regex::RegexBuilder::new(&pattern)
                            .case_insensitive(!case_sensitive)
                            .build()
                            .expect("escaped literal regex");
                        let literal_result = idx.query_literal(&literal, case_sensitive);
                        let regex_result = idx.query_regex(&pattern, case_sensitive);

                        for (&id, body) in &oracle_docs {
                            if re.is_match(body) {
                                check_hits(
                                    &literal_result,
                                    id,
                                    &format!("updated literal={literal:?} cs={case_sensitive} doc={body:?}"),
                                )?;
                                check_hits(
                                    &regex_result,
                                    id,
                                    &format!("updated regex={pattern:?} cs={case_sensitive} doc={body:?}"),
                                )?;
                            }
                        }
                    }
                }
            }
        }
    }
}
