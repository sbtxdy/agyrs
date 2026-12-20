//! Shared complete-line raw reading, newline scanning, line-start rewinding,
//! and byte-offset-to-char-index mapping primitives for `log_lines` and stream scans.

use crate::output::channel::OutputChannel;
use crate::output::encoding::StreamEncoding;
use crate::output::spill::SpillReader;
use crate::shared::limits::MAX_REGEX_LINE;

const SCAN_CHUNK_BYTES: usize = 256 * 1024;
pub(super) const MAX_RAW_LINE_BYTES: usize = 4 * MAX_REGEX_LINE + 8;

pub(super) fn exceeds_regex_limit(body: &str) -> bool {
    body.len() > MAX_REGEX_LINE && body.encode_utf16().count() > MAX_REGEX_LINE
}

/// Single-handle sequential/random raw reader over an [`OutputChannel`], serving the in-memory
/// head directly and reusing one verified [`SpillReader`] handle for spilled bytes.
pub struct RawReader<'a> {
    channel: &'a OutputChannel,
    mem_len: u64,
    spill: Option<SpillReader>,
    readable: u64,
    error: Option<String>,
}

impl<'a> RawReader<'a> {
    pub fn new(channel: &'a OutputChannel) -> Self {
        let head = channel.head_bytes() as u64;
        let (spill, readable, error) = match channel.open_spill_reader() {
            Ok(Some((reader, readable))) => (Some(reader), readable, channel.spill_error()),
            Ok(None) => (None, head, channel.spill_error()),
            Err(err) => (None, head, Some(err)),
        };
        Self {
            channel,
            mem_len: head.min(readable),
            spill,
            readable,
            error,
        }
    }

    pub fn has_spill(&self) -> bool {
        self.spill.is_some()
    }

    pub fn readable(&self) -> u64 {
        self.readable
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn into_error(self) -> Option<String> {
        self.error
    }

    /// Read up to `dst.len()` bytes at `offset` directly into a reusable slice (zero-memset hot path).
    pub fn read_slice(&mut self, offset: u64, dst: &mut [u8]) -> usize {
        if offset >= self.readable || dst.is_empty() {
            return 0;
        }
        let want = (self.readable - offset).min(dst.len() as u64) as usize;
        let end_req = offset.saturating_add(want as u64);
        if end_req <= self.mem_len || self.spill.is_none() {
            return self
                .channel
                .read_memory_head_slice(offset as usize, &mut dst[..want]);
        }
        if let Some(ref mut reader) = self.spill {
            match reader.read_at_slice(offset, &mut dst[..want]) {
                Ok(n) => return n,
                Err(err) => {
                    self.spill = None;
                    self.channel.record_spill_read_error(err.clone());
                    self.readable = self.mem_len;
                    self.error = Some(err);
                }
            }
        }
        if offset < self.readable {
            let fallback_want = (self.readable - offset).min(dst.len() as u64) as usize;
            return self
                .channel
                .read_memory_head_slice(offset as usize, &mut dst[..fallback_want]);
        }
        0
    }

    pub fn read_into(&mut self, offset: u64, max_len: usize, buf: &mut Vec<u8>) {
        buf.clear();
        if offset >= self.readable || max_len == 0 {
            return;
        }
        let want = (self.readable - offset).min(max_len as u64) as usize;
        let end_req = offset.saturating_add(want as u64);
        if end_req <= self.mem_len || self.spill.is_none() {
            self.channel
                .read_memory_head_into(offset as usize, want, buf);
            return;
        }
        if let Some(ref mut reader) = self.spill {
            match reader.read_at_into(offset, want, buf) {
                Ok(()) => return,
                Err(err) => {
                    self.spill = None;
                    self.channel.record_spill_read_error(err.clone());
                    self.readable = self.mem_len;
                    self.error = Some(err);
                }
            }
        }
        if offset < self.readable {
            let fallback_want = (self.readable - offset).min(max_len as u64) as usize;
            self.channel
                .read_memory_head_into(offset as usize, fallback_want, buf);
        }
    }
}

impl StreamEncoding {
    pub(crate) fn unit_bytes(self) -> usize {
        if self.is_utf16() { 2 } else { 1 }
    }

    pub(crate) fn is_newline(self, bytes: &[u8]) -> bool {
        match self {
            Self::Utf16Le => bytes == [b'\n', 0],
            Self::Utf16Be => bytes == [0, b'\n'],
            _ => bytes == b"\n",
        }
    }

    /// Return the first byte of the code unit, including for big-endian LF.
    pub(crate) fn newline_forward(self, bytes: &[u8], pos: usize) -> Option<usize> {
        if !self.is_utf16() {
            return memchr::memchr(b'\n', &bytes[pos..]).map(|r| pos + r);
        }
        let start = pos - pos % 2;
        memchr::memchr_iter(b'\n', &bytes[start..]).find_map(|i| {
            let unit = start + i - i % 2;
            self.is_newline(bytes.get(unit..unit + 2)?).then_some(unit)
        })
    }

    pub(super) fn newline_backward(self, bytes: &[u8], pos: usize) -> Option<usize> {
        if !self.is_utf16() {
            return memchr::memrchr(b'\n', &bytes[..pos.saturating_add(1).min(bytes.len())]);
        }
        let end = (pos - pos % 2).saturating_add(2).min(bytes.len());
        memchr::memrchr_iter(b'\n', &bytes[..end]).find_map(|i| {
            let unit = i - i % 2;
            self.is_newline(bytes.get(unit..unit + 2)?).then_some(unit)
        })
    }
}

/// Strip a trailing `\n` and optional preceding `\r` from a decoded line.
pub fn strip_line_ending(s: &str) -> &str {
    let s = s.strip_suffix('\n').unwrap_or(s);
    s.strip_suffix('\r').unwrap_or(s)
}

/// Rewind `offset` back to the start of its enclosing line within `4 * MAX_REGEX_LINE + 8` bytes.
/// Returns `(line_start, scan_cursor, skipping_overlong_line)`.
pub(crate) fn rewind_to_line_start(
    reader: &mut RawReader<'_>,
    offset: u64,
    encoding: StreamEncoding,
) -> (u64, u64, bool) {
    let unit = encoding.unit_bytes() as u64;
    let aligned = offset - offset % unit;
    let floor = aligned.saturating_sub(MAX_RAW_LINE_BYTES as u64);
    let mut end = aligned;
    let mut raw = Vec::new();
    while end > floor {
        let begin = end.saturating_sub(SCAN_CHUNK_BYTES as u64).max(floor);
        reader.read_into(begin, (end - begin) as usize, &mut raw);
        if raw.len() as u64 != end - begin {
            return (aligned, aligned, false);
        }
        if raw.len() >= unit as usize
            && let Some(lf) = encoding.newline_backward(&raw, raw.len() - unit as usize)
        {
            let line_start = begin + lf as u64 + unit;
            return (line_start, line_start, false);
        }
        end = begin;
    }
    let skipping = floor > 0 && end == floor;
    let scan_pos = if skipping { aligned } else { end };
    (end, scan_pos, skipping)
}

/// Map a source byte offset into `raw_line` via monotonic `byte_at(char_idx)`, rounding down
/// to a UTF-8 char boundary.
pub fn index_at_byte<F>(raw_line: &str, line_end: u64, target_offset: u64, byte_at: &F) -> usize
where
    F: Fn(usize) -> u64,
{
    if target_offset <= byte_at(0) {
        return 0;
    }
    if target_offset >= line_end {
        return raw_line.len();
    }
    // Search UTF-8 boundaries in place, even for a dense block of progress frames.
    let mut low = 0usize;
    let mut high = raw_line.len();
    while low < high {
        let mid = raw_line.ceil_char_boundary((low + high).div_ceil(2));
        if byte_at(mid) <= target_offset {
            low = mid;
        } else {
            high = raw_line.floor_char_boundary(mid - 1);
        }
    }
    low
}
