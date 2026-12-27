//! Block-level SIMD regex prefilter and zero-allocation preceding-context ring
//! primitives used by `log_lines`.

use crate::output::ansi::{
    AnsiState, VisibleText, has_ansi_introducer, scan_ansi, visible_line_with_byte_map,
};
pub use crate::output::compact::{LineSelectParams, LineSelectResult, compile_log_pattern};
use crate::output::encoding::{
    StreamEncoding, bytes_through_text_with_fallback, decode_bytes_with_fallback,
    starts_with_utf8_bom,
};
use crate::output::line_scan::{RawReader, index_at_byte};
use crate::output::sanitize::detect_binary_decoded_text;
use crate::output::terminal_line::{
    clip_head_utf8_end, clip_tail_utf8_start, has_terminal_cursor_control,
    render_terminal_line_streaming,
};
use encoding_rs::Encoding;
use std::collections::VecDeque;

pub(crate) const SCAN_CHUNK_BYTES: usize = 1024 * 1024;

pub(crate) fn find_tail_lines_start(
    reader: &mut RawReader<'_>,
    snapshot_end: u64,
    mut lines: usize,
    encoding: StreamEncoding,
    floor: u64,
) -> u64 {
    if lines == 0 || snapshot_end == 0 {
        return snapshot_end;
    }
    let unit = encoding.unit_bytes() as u64;
    let mut end = snapshot_end - snapshot_end % unit;
    let mut chunk_size: u64 = 16 * 1024;
    let mut raw = Vec::new();
    while end > floor {
        let begin = end.saturating_sub(chunk_size).max(floor);
        reader.read_into(begin, (end - begin) as usize, &mut raw);
        if raw.len() as u64 != end - begin {
            return floor;
        }
        if raw.len() < unit as usize {
            end = begin;
            chunk_size = (chunk_size.saturating_mul(4)).min(256 * 1024);
            continue;
        }
        let mut pos = raw.len() - unit as usize;
        while let Some(lf) = encoding.newline_backward(&raw, pos) {
            let after = begin + lf as u64 + unit;
            if after != snapshot_end {
                lines -= 1;
                if lines == 0 {
                    return after;
                }
            }
            if lf < unit as usize {
                break;
            }
            pos = lf - unit as usize;
        }
        end = begin;
        chunk_size = (chunk_size.saturating_mul(4)).min(256 * 1024);
    }
    floor
}

#[derive(Clone, Copy)]
pub(crate) struct DecodeSpec {
    pub encoding: StreamEncoding,
    pub fallback: &'static Encoding,
}

impl DecodeSpec {
    fn byte_at(self, raw: &[u8], text: &str, start: u64, idx: usize) -> u64 {
        if idx == 0 && start == 0 {
            if self.encoding.has_utf16_bom(raw) {
                return 2;
            }
            if self.encoding == StreamEncoding::Auto && starts_with_utf8_bom(raw) {
                return 3;
            }
        }
        start
            + bytes_through_text_with_fallback(
                raw,
                text,
                idx,
                start == 0,
                self.encoding,
                self.fallback,
            ) as u64
    }

    /// Align an arbitrary raw offset to the same character in a line or a CR-delimited block.
    pub(super) fn align_at(self, raw: &[u8], text: &str, start: u64, offset: u64) -> (usize, u64) {
        let byte_at = |idx| self.byte_at(raw, text, start, idx);
        if offset <= start || offset < byte_at(0) {
            return (0, start);
        }
        let idx = index_at_byte(text, start + raw.len() as u64, offset, &byte_at);
        (idx, byte_at(idx))
    }
}

/// Cursor edits can overwrite earlier cells or insert spaces with no raw byte equivalent.
/// Keep the raw render origin fixed until its visible UTF-8 suffix has been consumed.
#[derive(Clone, Copy)]
pub(super) struct LineCursor {
    pub raw: u64,
    pub visible: Option<usize>,
}

impl LineCursor {
    fn at(raw: u64) -> Self {
        Self { raw, visible: None }
    }
}

#[derive(Clone)]
pub(crate) struct DecodedLine {
    raw: Vec<u8>,
    pub raw_line: String,
    pub visible: VisibleText,
    cursor_rendered: bool,
    visible_from: usize,
    pub start: u64,
    pub end: u64,
    pub from: usize,
    pub begin: u64,
    spec: DecodeSpec,
}

impl DecodedLine {
    pub fn from_raw(
        raw_slice: &[u8],
        start: u64,
        end: u64,
        spec: DecodeSpec,
        strip_ansi_line: bool,
        ansi_before: AnsiState,
    ) -> Self {
        let encoding = spec.encoding;
        let fallback = spec.fallback;
        let raw_line = if encoding == StreamEncoding::Auto {
            let slice = if start == 0 && starts_with_utf8_bom(raw_slice) {
                &raw_slice[3..]
            } else {
                raw_slice
            };
            match std::str::from_utf8(slice) {
                Ok(s) => s.to_string(),
                Err(_) => decode_bytes_with_fallback(raw_slice, encoding, start == 0, fallback),
            }
        } else {
            decode_bytes_with_fallback(raw_slice, encoding, start == 0, fallback)
        };
        let (visible, cursor_rendered) = if strip_ansi_line
            && has_terminal_cursor_control(&raw_line)
            && !raw_line.contains('\0')
            && detect_binary_decoded_text(&raw_line).is_none()
        {
            let mut st = ansi_before;
            let text = render_terminal_line_streaming(&raw_line, &mut st).into_owned();
            (
                VisibleText {
                    text,
                    spans: Vec::new(),
                    source_len: raw_line.len(),
                },
                true,
            )
        } else if strip_ansi_line && (!ansi_before.is_normal() || has_ansi_introducer(&raw_line)) {
            let mut st = ansi_before;
            (visible_line_with_byte_map(&raw_line, &mut st), false)
        } else {
            (VisibleText::identity(&raw_line), false)
        };
        Self {
            raw: raw_slice.to_vec(),
            raw_line,
            visible,
            cursor_rendered,
            visible_from: 0,
            start,
            end,
            from: 0,
            begin: start,
            spec,
        }
    }

    fn align_to_start(&mut self, sel_start: u64, visible_offset: usize, mut ansi: AnsiState) {
        (self.from, self.begin) =
            self.spec
                .align_at(&self.raw, &self.raw_line, self.start, sel_start);
        if self.cursor_rendered && self.from > 0 {
            // The decoded line is already bounded by MAX_RAW_LINE_BYTES. Recover even
            // an OSC opened on a previous line without another read of the channel.
            scan_ansi(&self.raw_line[..self.from], &mut ansi, |_, _| {});
            self.visible.text =
                render_terminal_line_streaming(&self.raw_line[self.from..], &mut ansi).into_owned();
        }
        if self.cursor_rendered && (self.start..self.end).contains(&sel_start) {
            self.visible_from = self.visible.text.floor_char_boundary(visible_offset);
        }
    }

    pub fn byte_at(&self, text_idx: usize) -> u64 {
        self.spec
            .byte_at(&self.raw, &self.raw_line, self.start, text_idx)
    }

    pub(super) fn tail(&self, limit: usize, matched: bool) -> (&str, RetainedLine) {
        let retain = |offset, size, head_clipped| RetainedLine {
            start: self.start,
            offset,
            size,
            head_clipped,
            matched,
        };
        if self.cursor_rendered {
            // A redraw has no one-to-one mapping from visible to raw bytes.
            let vf = clip_tail_utf8_start(&self.visible.text, limit);
            let text = &self.visible.text[vf..];
            return (text, retain(self.begin, text.len(), vf > 0));
        }
        let (mut from, mut begin) = (self.from, self.begin);
        if self.end.saturating_sub(begin) > limit as u64 {
            let wanted = self.end - limit as u64;
            from = self.index_at_byte(wanted);
            let next = next_char_index(&self.raw_line, from);
            if self.byte_at(from) < wanted && next < self.raw_line.len() {
                from = next;
            }
            begin = if from > 0 {
                self.byte_at(from)
            } else {
                self.start
            };
        }
        let text = &self.visible.text[self.visible.visible_at_source(from)..];
        let size = self.end.saturating_sub(begin) as usize;
        (text, retain(begin, size, begin > self.begin))
    }

    pub fn forward_byte_span(&self) -> u64 {
        if self.cursor_rendered {
            (self.visible.text.len() - self.visible_from) as u64
        } else {
            self.end.saturating_sub(self.begin)
        }
    }

    fn is_first_slice(&self) -> bool {
        // Rendered pages keep their raw origin, including a manual mid-line origin.
        // Plain pages advance the source cursor, even when only the LF is left.
        if self.cursor_rendered {
            self.visible_from == 0
        } else {
            self.from == 0
        }
    }

    pub(super) fn slice_forward(&self, rem: u64) -> (&str, usize, Option<LineCursor>) {
        if self.cursor_rendered {
            let rest = &self.visible.text[self.visible_from..];
            let consumed = clip_head_utf8_end(rest, rem.min(usize::MAX as u64) as usize);
            let resume = (consumed < rest.len()).then_some(LineCursor {
                raw: self.begin,
                visible: Some(self.visible_from + consumed),
            });
            return (&rest[..consumed], consumed, resume);
        }
        let to = if self.end.saturating_sub(self.begin) > rem {
            next_char_index(&self.raw_line, self.from).max(self.index_at_byte(self.begin + rem))
        } else {
            self.raw_line.len()
        };
        let vf = self.visible.visible_at_source(self.from);
        let vt = self.visible.visible_at_source(to);
        let end = self.byte_at(to);
        let consumed = end.saturating_sub(self.begin) as usize;
        let resume = (to < self.raw_line.len()).then_some(LineCursor::at(end));
        (&self.visible.text[vf..vt], consumed, resume)
    }

    pub fn index_at_byte(&self, target_offset: u64) -> usize {
        index_at_byte(&self.raw_line, self.end, target_offset, &|idx| {
            self.byte_at(idx)
        })
    }
}

pub(crate) fn next_char_index(s: &str, idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    idx + s[idx..].chars().next().map_or(0, char::len_utf8)
}

pub(crate) struct PendingLine {
    pub raw: Vec<u8>,
    pub start: u64,
    pub end: u64,
    pub ansi_before: AnsiState,
    pub strip_ansi_line: bool,
    rendered: Option<DecodedLine>,
}

/// Fixed-capacity ring reusing slot buffers so non-matching lines with `context_lines > 0`
/// perform zero heap allocations in steady state.
pub(crate) struct PrecedingRing {
    slots: Vec<PendingLine>,
    head: usize,
    pub len: usize,
}

impl PrecedingRing {
    pub fn new(cap: usize) -> Self {
        let mut slots = Vec::with_capacity(cap);
        for _ in 0..cap {
            slots.push(PendingLine {
                raw: Vec::new(),
                start: 0,
                end: 0,
                ansi_before: AnsiState::default(),
                strip_ansi_line: false,
                rendered: None,
            });
        }
        Self {
            slots,
            head: 0,
            len: 0,
        }
    }

    pub fn cap(&self) -> usize {
        self.slots.len()
    }

    pub fn clear(&mut self) {
        self.head = 0;
        self.len = 0;
    }

    pub fn front(&self) -> Option<&PendingLine> {
        (self.len > 0).then(|| &self.slots[self.head])
    }

    fn next_slot(&mut self) -> Option<&mut PendingLine> {
        let cap = self.slots.len();
        if cap == 0 {
            return None;
        }
        let idx = if self.len < cap {
            let i = (self.head + self.len) % cap;
            self.len += 1;
            i
        } else {
            let i = self.head;
            self.head = (self.head + 1) % cap;
            i
        };
        Some(&mut self.slots[idx])
    }

    pub fn push(
        &mut self,
        raw: &[u8],
        start: u64,
        end: u64,
        ansi_before: AnsiState,
        strip_ansi_line: bool,
    ) {
        let Some(slot) = self.next_slot() else {
            return;
        };
        slot.rendered = None;
        slot.raw.clear();
        slot.raw.extend_from_slice(raw);
        slot.start = start;
        slot.end = end;
        slot.ansi_before = ansi_before;
        slot.strip_ansi_line = strip_ansi_line;
    }

    pub fn get(&self, offset: usize) -> &PendingLine {
        &self.slots[(self.head + offset) % self.slots.len()]
    }
}

/// Push the last `<= cap` complete LF-terminated lines from `slice[from..to]` into `ring`,
/// clearing `ring` first when `slice[from..to]` itself contains at least `cap` lines.
pub(crate) fn push_tail_context_lines(
    ring: &mut PrecedingRing,
    slice: &[u8],
    base_offset: u64,
    from: usize,
    to: usize,
    strip_ansi_line: bool,
) {
    let cap = ring.cap();
    if cap == 0 || from >= to {
        return;
    }
    let mut ends: Vec<(usize, usize)> = Vec::with_capacity(cap);
    let mut cur_end = to;
    while ends.len() < cap && cur_end > from {
        let search_end = cur_end - 1;
        let l_start = if search_end > from {
            memchr::memrchr(b'\n', &slice[from..search_end]).map_or(from, |r| from + r + 1)
        } else {
            from
        };
        ends.push((l_start, cur_end));
        cur_end = l_start;
    }
    if ends.len() >= cap {
        ring.clear();
    }
    for &(ls, le) in ends.iter().rev() {
        ring.push(
            &slice[ls..le],
            base_offset + ls as u64,
            base_offset + le as u64,
            AnsiState::default(),
            strip_ansi_line,
        );
    }
}

pub(super) struct RetainedLine {
    pub(super) start: u64,
    pub(super) offset: u64,
    pub(super) size: usize,
    pub(super) head_clipped: bool,
    pub(super) matched: bool,
}

pub(super) struct SelectionState<'a> {
    pub(super) params: &'a LineSelectParams,
    pub(super) encoding: StreamEncoding,
    pub(super) fallback: &'static Encoding,
    pub(super) limit: usize,
    pub(super) from_end: bool,
    pub(super) context: usize,
    pub(super) max_matches: usize,
    pub(super) start: u64,
    pub(super) visible_offset: usize,
    pub(super) aligned_start: u64,
    pub(super) output: VecDeque<String>,
    pub(super) retained: VecDeque<RetainedLine>,
    pub(super) kept_lines: Option<VecDeque<DecodedLine>>,
    pub(super) kept_matches: Vec<bool>,
    pub(super) preceding: PrecedingRing,
    pub(super) match_starts: VecDeque<u64>,
    pub(super) bytes: usize,
    pub(super) match_count: usize,
    pub(super) trailing: usize,
    pub(super) last_end: Option<u64>,
    pub(super) clipped: bool,
    pub(super) resume_at: Option<LineCursor>,
    pub(super) limited_match_start: Option<u64>,
}

impl<'a> SelectionState<'a> {
    pub(super) fn discard_first(&mut self) {
        if let Some(first) = self.retained.pop_front() {
            self.bytes = self.bytes.saturating_sub(first.size);
            self.match_count -= usize::from(first.matched);
        }
        self.output.pop_front();
        if let Some(ref mut kept) = self.kept_lines {
            kept.pop_front();
        }
        self.clipped = true;
    }

    pub(super) fn should_stop_early(&self) -> bool {
        !self.from_end
            && (self.resume_at.is_some()
                || (self.limited_match_start.is_some() && self.trailing == 0))
    }

    pub(super) fn decode_spec(&self) -> DecodeSpec {
        DecodeSpec {
            encoding: self.encoding,
            fallback: self.fallback,
        }
    }

    fn materialize_pending(&self, idx: usize) -> DecodedLine {
        let p = self.preceding.get(idx);
        if let Some(line) = &p.rendered {
            return line.clone();
        }
        let mut line = DecodedLine::from_raw(
            &p.raw,
            p.start,
            p.end,
            self.decode_spec(),
            p.strip_ansi_line,
            p.ansi_before,
        );
        line.align_to_start(self.start, self.visible_offset, p.ansi_before);
        line
    }

    fn append_line(&mut self, line: &DecodedLine, matched: bool) -> bool {
        if self.last_end.is_some_and(|le| line.end <= le) {
            return false;
        }
        let begin = line.begin;

        if self.from_end {
            self.last_end = Some(line.end);
            let (text, retained) = line.tail(self.limit, matched);
            self.clipped |= retained.head_clipped;
            while !self.retained.is_empty() && self.bytes + retained.size > self.limit {
                self.discard_first();
            }
            self.bytes += retained.size;
            self.output.push_back(text.to_owned());
            self.retained.push_back(retained);
            if let Some(ref mut kept) = self.kept_lines {
                kept.push_back(line.clone());
            }
            return true;
        }

        let span = line.forward_byte_span();
        if self.resume_at.is_some()
            || (self.bytes > 0
                && (self.bytes >= self.limit
                    || span > self.limit.saturating_sub(self.bytes) as u64))
        {
            self.resume_at.get_or_insert(LineCursor::at(begin));
            self.clipped = true;
            return false;
        }

        self.last_end = Some(line.end);
        let rem = self.limit.saturating_sub(self.bytes) as u64;
        let (slice, consumed, resume) = line.slice_forward(rem);
        if let Some(next_off) = resume {
            self.resume_at.get_or_insert(next_off);
            self.clipped = true;
        }
        self.output.push_back(slice.to_string());
        if let Some(kept) = &mut self.kept_lines {
            kept.push_back(line.clone());
            self.kept_matches.push(matched);
        }
        self.bytes += consumed;
        true
    }

    fn flush_preceding(&mut self) {
        for i in 0..self.preceding.len {
            if self
                .last_end
                .is_some_and(|le| self.preceding.get(i).end <= le)
            {
                continue;
            }
            let prev = self.materialize_pending(i);
            self.append_line(&prev, false);
        }
    }

    pub(super) fn collect_raw(
        &mut self,
        raw_slice: &[u8],
        l_start: u64,
        l_end: u64,
        matched: bool,
        strip_ansi_line: bool,
        ansi_before: AnsiState,
    ) {
        let crosses_start = l_start < self.start && l_end > self.start;
        if matched || self.trailing > 0 || crosses_start {
            let mut line = DecodedLine::from_raw(
                raw_slice,
                l_start,
                l_end,
                self.decode_spec(),
                strip_ansi_line,
                ansi_before,
            );
            line.align_to_start(self.start, self.visible_offset, ansi_before);
            self.collect_line(&line, matched);
        }
        if self.context > 0 {
            self.preceding
                .push(raw_slice, l_start, l_end, ansi_before, strip_ansi_line);
        }
    }

    /// A streamed progress line retains only the visible frame and its raw cursor range.
    pub(super) fn collect_progress(
        &mut self,
        text: String,
        start: u64,
        end: u64,
        begin: u64,
        matched: bool,
    ) {
        let visible_from = if (start..end).contains(&self.start) {
            text.floor_char_boundary(self.visible_offset)
        } else {
            0
        };
        let line = DecodedLine {
            raw: Vec::new(),
            raw_line: String::new(),
            visible: VisibleText {
                source_len: 0,
                spans: Vec::new(),
                text,
            },
            cursor_rendered: true,
            visible_from,
            start,
            end,
            from: 0,
            begin,
            spec: self.decode_spec(),
        };
        self.collect_line(&line, matched);
        if let Some(slot) = self.preceding.next_slot() {
            slot.start = start;
            slot.end = end;
            slot.rendered = Some(line);
        }
    }

    fn collect_line(&mut self, line: &DecodedLine, matched: bool) {
        if line.start <= self.start {
            self.aligned_start = line.begin;
        }

        if matched {
            if self.from_end {
                self.match_count += 1;
                if self.params.filter_regex.is_some() && self.max_matches < usize::MAX {
                    let block_start = self.preceding.front().map_or(line.start, |p| p.start);
                    self.match_starts.push_back(block_start);
                    if self.match_starts.len() > self.max_matches {
                        self.clipped = true;
                        self.match_starts.pop_front();
                        if let Some(&keep_from) = self.match_starts.front() {
                            // The oldest hit can overlap the next hit's leading context.
                            while self.retained.front().is_some_and(|r| {
                                r.start < keep_from || self.match_count > self.max_matches
                            }) {
                                self.discard_first();
                            }
                        }
                    }
                }
                self.flush_preceding();
                self.append_line(line, true);
                self.trailing = self.context;
            } else if self.params.filter_regex.is_none() || self.match_count < self.max_matches {
                self.flush_preceding();
                let first_slice = line.is_first_slice();
                if self.append_line(line, first_slice) {
                    self.match_count += usize::from(first_slice);
                    self.trailing = self.context;
                }
            } else {
                if self.limited_match_start.is_none() {
                    let lim = if let Some(front) = self.preceding.front() {
                        if front.start < self.start {
                            self.materialize_pending(0).begin
                        } else {
                            front.start
                        }
                    } else {
                        line.begin
                    };
                    self.limited_match_start = Some(lim);
                }
                self.clipped = true;
                self.trailing = 0;
            }
        } else if self.trailing > 0 {
            self.append_line(line, false);
            self.trailing -= 1;
        }
    }
}
