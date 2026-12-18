//! Fixed-capacity circular raw-byte buffer retaining the true tail of a stream
//! even when disk spilling is capped or fails.

/// Default capacity of `TailRing` (16 KiB).
pub const DEFAULT_TAIL_RING_CAPACITY: usize = 16 * 1024;

/// Bounded circular byte buffer storing the most recently pushed raw bytes.
#[derive(Debug, Clone)]
pub struct TailRing {
    capacity: usize,
    buffer: Vec<u8>,
    cursor: usize,
    len: usize,
    total_pushed: u64,
}

impl Default for TailRing {
    fn default() -> Self {
        Self::new(DEFAULT_TAIL_RING_CAPACITY)
    }
}

impl TailRing {
    /// Create a new empty ring buffer with the given byte capacity.
    /// Backing storage is allocated lazily on the first non-empty `push`.
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            buffer: Vec::new(),
            cursor: 0,
            len: 0,
            total_pushed: 0,
        }
    }

    /// Append raw bytes into the ring, overwriting the oldest bytes once capacity is reached.
    pub fn push(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.total_pushed = self.total_pushed.saturating_add(bytes.len() as u64);
        if self.capacity == 0 {
            return;
        }
        if self.buffer.is_empty() {
            self.buffer = vec![0u8; self.capacity];
        }
        if bytes.len() >= self.capacity {
            let tail = &bytes[bytes.len() - self.capacity..];
            self.buffer[..self.capacity].copy_from_slice(tail);
            self.cursor = 0;
            self.len = self.capacity;
            return;
        }
        let first = bytes.len().min(self.capacity - self.cursor);
        self.buffer[self.cursor..self.cursor + first].copy_from_slice(&bytes[..first]);
        let rem = bytes.len() - first;
        if rem > 0 {
            self.buffer[..rem].copy_from_slice(&bytes[first..]);
        }
        self.cursor = (self.cursor + bytes.len()) % self.capacity;
        self.len = (self.len + bytes.len()).min(self.capacity);
    }

    /// Return up to the last `max_bytes` retained bytes in chronological order.
    pub fn tail(&self, max_bytes: usize) -> Vec<u8> {
        let count = max_bytes.min(self.len);
        if count == 0 {
            return Vec::new();
        }
        if self.len < self.capacity {
            return self.buffer[self.len - count..self.len].to_vec();
        }
        let start = (self.cursor + self.capacity - count) % self.capacity;
        if start < self.cursor {
            self.buffer[start..self.cursor].to_vec()
        } else {
            let mut out = Vec::with_capacity(count);
            out.extend_from_slice(&self.buffer[start..self.capacity]);
            out.extend_from_slice(&self.buffer[..self.cursor]);
            out
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn retains_partial_and_wrapped_bytes_in_order() {
        let mut ring = TailRing::new(5);
        assert_eq!(ring.len, 0);
        assert_eq!(ring.total_pushed, 0);
        assert_eq!(ring.tail(usize::MAX), b"");

        ring.push(b"ab");
        assert_eq!(ring.len, 2);
        assert_eq!(ring.total_pushed, 2);
        assert_eq!(ring.tail(usize::MAX), b"ab");
        assert_eq!(ring.tail(1), b"b");

        ring.push(b"cde");
        assert_eq!(ring.len, 5);
        assert_eq!(ring.tail(usize::MAX), b"abcde");

        ring.push(b"fg");
        assert_eq!(ring.len, 5);
        assert_eq!(ring.total_pushed, 7);
        assert_eq!(ring.tail(usize::MAX), b"cdefg");
        assert_eq!(ring.tail(1), b"g");
        assert_eq!(ring.tail(2), b"fg");
        assert_eq!(ring.tail(3), b"efg");
        assert_eq!(ring.tail(5), b"cdefg");
        assert_eq!(ring.tail(99), b"cdefg");
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 64,
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        #[test]
        fn tail_matches_vec_suffix_after_random_pushes(
            capacity in 0usize..33,
            pushes in prop::collection::vec(
                (prop::collection::vec(any::<u8>(), 0..49), 0usize..65),
                1..40,
            ),
        ) {
            let mut ring = TailRing::new(capacity);
            let mut model = Vec::new();
            let mut total_pushed = 0u64;

            for (chunk, max_bytes) in pushes {
                ring.push(&chunk);
                model.extend_from_slice(&chunk);
                total_pushed = total_pushed.saturating_add(chunk.len() as u64);
                if model.len() > capacity {
                    let excess = model.len() - capacity;
                    model.drain(..excess);
                }

                prop_assert_eq!(ring.len, model.len());
                prop_assert_eq!(ring.total_pushed, total_pushed);
                prop_assert_eq!(ring.tail(usize::MAX), model.clone());

                let tail_len = max_bytes.min(model.len());
                prop_assert_eq!(
                    ring.tail(max_bytes),
                    model[model.len() - tail_len..].to_vec(),
                );
            }
        }
    }

    #[test]
    fn handles_chunk_larger_than_capacity_and_zero_capacity() {
        let mut ring = TailRing::new(4);
        ring.push(b"0123456789");
        assert_eq!(ring.len, 4);
        assert_eq!(ring.total_pushed, 10);
        assert_eq!(ring.tail(usize::MAX), b"6789");
        ring.push(b"AB");
        assert_eq!(ring.tail(usize::MAX), b"89AB");
        assert_eq!(ring.tail(3), b"9AB");

        let mut zero = TailRing::new(0);
        zero.push(b"hello");
        assert_eq!(zero.len, 0);
        assert_eq!(zero.total_pushed, 5);
        assert!(zero.tail(usize::MAX).is_empty());
    }
}
