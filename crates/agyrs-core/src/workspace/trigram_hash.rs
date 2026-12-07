//! Fast non-cryptographic FxHash-style integer/path hasher and reusable generation-stamped
//! deduplication table for linear-time trigram extraction.

use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};

/// Fast, deterministic, zero-dependency FxHash-style hasher for internal integer & path keys.
#[derive(Default, Clone)]
pub(super) struct FastU32Hasher {
    state: u64,
}

impl Hasher for FastU32Hasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.state
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        const K: u64 = 0x517c_c1b7_2722_0a95;
        let mut h = self.state;
        let (chunks, rem) = bytes.as_chunks::<8>();
        for chunk in chunks {
            let word = u64::from_ne_bytes(*chunk);
            h = (h.rotate_left(5) ^ word).wrapping_mul(K);
        }
        for &b in rem {
            h = (h.rotate_left(5) ^ (b as u64)).wrapping_mul(K);
        }
        self.state = h;
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.state = (self.state.rotate_left(5) ^ (i as u64)).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.state = (self.state.rotate_left(5) ^ (i as u64)).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

#[derive(Default, Clone, Copy, Debug)]
pub(super) struct FastU32BuildHasher;

impl BuildHasher for FastU32BuildHasher {
    type Hasher = FastU32Hasher;

    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        FastU32Hasher::default()
    }
}

pub(super) type FastU32Map<V> = HashMap<u32, V, FastU32BuildHasher>;

/// Keep all three packed input bytes involved when choosing a table slot or shard.
#[inline]
pub(super) fn trigram_hash(trigram: u32) -> u32 {
    trigram.wrapping_mul(0x9e37_79b1)
}

/// Reusable open-addressed generation-stamped deduplication table for O(N) trigram extraction.
pub(super) struct TrigramDedupTable {
    pub(super) slots: Vec<(u32, u32)>,
    mask: usize,
    generation: u32,
}

impl TrigramDedupTable {
    pub(super) fn new(size: usize) -> Self {
        let cap = size.next_power_of_two().max(1024);
        Self {
            slots: vec![(0, 0); cap],
            mask: cap - 1,
            generation: 0,
        }
    }

    #[inline]
    pub(super) fn reset_for(&mut self, expected_unique: usize) {
        let needed = (expected_unique.saturating_mul(3) / 2)
            .next_power_of_two()
            .clamp(2_048, 131_072);
        if needed > self.slots.len() {
            self.slots.resize(needed, (0, 0));
            self.mask = needed - 1;
            self.generation = 1;
            for slot in &mut self.slots {
                slot.1 = 0;
            }
            return;
        }
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            self.generation = 1;
            for slot in &mut self.slots {
                slot.1 = 0;
            }
        }
    }

    #[inline]
    pub(super) fn grow_preserving(&mut self, existing: &[u32]) {
        let next_cap = (self.slots.len() * 2).min(131_072);
        self.slots.resize(next_cap, (0, 0));
        self.mask = next_cap - 1;
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            self.generation = 1;
        }
        for slot in &mut self.slots {
            slot.1 = 0;
        }
        let gen_now = self.generation;
        let mask = self.mask;
        for &tri in existing {
            let mut idx = (trigram_hash(tri).rotate_left(16) as usize) & mask;
            loop {
                let slot = &mut self.slots[idx];
                if slot.1 != gen_now {
                    *slot = (tri, gen_now);
                    break;
                }
                idx = (idx + 1) & mask;
            }
        }
    }

    /// Inserts `tri` if absent; returns `true` when newly inserted.
    #[inline]
    pub(super) fn insert(&mut self, tri: u32) -> bool {
        let gen_now = self.generation;
        let mask = self.mask;
        let mut idx = (trigram_hash(tri).rotate_left(16) as usize) & mask;
        loop {
            let slot = &mut self.slots[idx];
            if slot.1 != gen_now {
                *slot = (tri, gen_now);
                return true;
            }
            if slot.0 == tri {
                return false;
            }
            idx = (idx + 1) & mask;
        }
    }
}
