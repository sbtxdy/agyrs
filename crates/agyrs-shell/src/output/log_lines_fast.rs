//! Block-level SIMD regex prefilter and zero-allocation preceding-context ring
//! primitives used by `log_lines`.

use crate::output::ansi::{
    AnsiState, VisibleText, has_ansi_introducer, visible_line_with_byte_map,
};
pub use crate::output::compact::{LineSelectParams, LineSelectResult, compile_log_pattern};
use crate::output::encoding::{
    StreamEncoding, bytes_through_text_with_fallback, decode_bytes_with_fallback,
    starts_with_utf8_bom, starts_with_utf16_bom,
};
use crate::output::line_scan::{RawReader, index_at_byte, newline_backward};
use crate::output::sanitize::detect_binary_decoded_text;
use crate::output::terminal_line::{
    clip_head_utf8_end, clip_tail_utf8_start, has_terminal_cursor_control,
    render_terminal_line_streaming,
};
use crate::shared::limits::MAX_REGEX_LINE;
use encoding_rs::Encoding;
use regex::{Regex, RegexBuilder};
use std::collections::VecDeque;

pub(crate) const SCAN_CHUNK_BYTES: usize = 1024 * 1024;
const OVERLONG_STEP_BYTES: usize = MAX_REGEX_LINE / 2;

pub(crate) fn find_tail_lines_start(
    reader: &mut RawReader<'_>,
    snapshot_end: u64,
    mut lines: usize,
    wide: bool,
) -> u64 {
    if lines == 0 || snapshot_end == 0 {
        return snapshot_end;
    }
    let unit = if wide { 2u64 } else { 1u64 };
    let mut end = snapshot_end - if wide { snapshot_end % 2 } else { 0 };
    let mut chunk_size: u64 = 16 * 1024;
    let mut raw = Vec::new();
    while end > 0 {
        let begin = end.saturating_sub(chunk_size);
        reader.read_into(begin, (end - begin) as usize, &mut raw);
        if raw.len() as u64 != end - begin {
            return 0;
        }
        if raw.len() < unit as usize {
            end = begin;
            chunk_size = (chunk_size.saturating_mul(4)).min(256 * 1024);
            continue;
        }
        let mut pos = raw.len() - unit as usize;
        while let Some(lf) = newline_backward(&raw, pos, wide) {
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
    0
}

#[derive(Clone, Copy)]
pub(crate) struct DecodeSpec {
    pub encoding: StreamEncoding,
    pub fallback: &'static Encoding,
    pub wide: bool,
}

#[derive(Clone)]
pub(crate) struct DecodedLine {
    raw: Vec<u8>,
    pub raw_line: String,
    pub visible: VisibleText,
    cursor_rendered: bool,
    pub start: u64,
    pub end: u64,
    pub from: usize,
    pub begin: u64,
    encoding: StreamEncoding,
    fallback: &'static Encoding,
    signature: u64,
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
        let wide = spec.wide;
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
        let signature = if start == 0 && wide && starts_with_utf16_bom(raw_slice) {
            2
        } else if start == 0 && encoding == StreamEncoding::Auto && starts_with_utf8_bom(raw_slice)
        {
            3
        } else {
            0
        };
        Self {
            raw: raw_slice.to_vec(),
            raw_line,
            visible,
            cursor_rendered,
            start,
            end,
            from: 0,
            begin: start,
            encoding,
            fallback,
            signature,
        }
    }

    pub fn align_to_start(&mut self, sel_start: u64) {
        self.from = if sel_start > self.start {
            self.index_at_byte(sel_start)
        } else {
            0
        };
        self.begin = if sel_start > self.start && sel_start >= self.byte_at(0) {
            self.byte_at(self.from)
        } else {
            self.start
        };
        if self.cursor_rendered && self.from > 0 {
            let mut st = AnsiState::default();
            self.visible.text =
                render_terminal_line_streaming(&self.raw_line[self.from..], &mut st).into_owned();
        }
    }

    pub fn byte_at(&self, text_idx: usize) -> u64 {
        if text_idx == 0 {
            self.start + self.signature
        } else {
            self.start
                + bytes_through_text_with_fallback(
                    &self.raw,
                    &self.raw_line,
                    text_idx,
                    self.start == 0,
                    self.encoding,
                    self.fallback,
                ) as u64
        }
    }

    /// Clip this line's head if its span exceeds `limit`, returning `(vis_from, size, head_clipped)`.
    pub fn clip_tail_to_limit(&self, limit: usize) -> (usize, usize, bool) {
        if self.cursor_rendered {
            let vf = clip_tail_utf8_start(&self.visible.text, limit);
            return (vf, self.visible.text.len() - vf, vf > 0);
        }
        let (mut from, mut begin, mut head_clipped) = (self.from, self.begin, false);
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
            head_clipped = begin > self.begin;
        }
        (
            self.visible.visible_at_source(from),
            self.end.saturating_sub(begin) as usize,
            head_clipped,
        )
    }

    pub fn forward_byte_span(&self) -> u64 {
        if self.cursor_rendered {
            self.visible.text.len() as u64
        } else {
            self.end.saturating_sub(self.begin)
        }
    }

    pub fn slice_forward(&self, rem: u64) -> (&str, usize, Option<u64>) {
        if self.cursor_rendered {
            let to = clip_head_utf8_end(&self.visible.text, rem.min(usize::MAX as u64) as usize);
            let resume = (to < self.visible.text.len()).then_some(self.end);
            return (&self.visible.text[..to], to, resume);
        }
        let to = if self.end.saturating_sub(self.begin) > rem {
            next_char_index(&self.raw_line, self.from).max(self.index_at_byte(self.begin + rem))
        } else {
            self.raw_line.len()
        };
        let vf = self.visible.visible_at_source(self.from);
        let vt = self.visible.visible_at_source(to);
        let consumed = self.byte_at(to).saturating_sub(self.begin) as usize;
        let resume = (to < self.raw_line.len()).then_some(self.byte_at(to));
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

pub(crate) struct BlockPrefilter {
    ml_re: Regex,
    crlf_re: Option<Regex>,
    has_dollar: bool,
}

/// Returns `true` if `pat` contains an inline flag group (e.g. `(?-m)`, `(?i-m)`, `(?m)`)
/// that explicitly mentions `m` or disables any flag via `-`, which could override `.multi_line(true)`.
fn has_inline_multiline_or_negated_flag(pat: &str) -> bool {
    let bytes = pat.as_bytes();
    let mut i = 0usize;
    while i + 1 < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == b'(' && bytes[i + 1] == b'?' {
            let mut j = i + 2;
            while j < bytes.len() {
                match bytes[j] {
                    b':' | b')' => break,
                    b'm' | b'-' => return true,
                    b'i' | b's' | b'U' | b'u' | b'x' | b'R' => j += 1,
                    _ => break,
                }
            }
        }
        i += 1;
    }
    false
}

impl BlockPrefilter {
    pub fn from_regex(re: &Regex) -> Option<Self> {
        let pat = re.as_str();
        if pat.contains(r"\A")
            || pat.contains(r"\z")
            || pat.contains(r"\Z")
            || has_inline_multiline_or_negated_flag(pat)
        {
            return None;
        }
        let ml_re = RegexBuilder::new(pat).multi_line(true).build().ok()?;
        let has_dollar = pat.contains('$');
        let crlf_re = if has_dollar && !pat.contains('.') {
            RegexBuilder::new(pat)
                .multi_line(true)
                .crlf(true)
                .build()
                .ok()
        } else {
            None
        };
        Some(Self {
            ml_re,
            crlf_re,
            has_dollar,
        })
    }

    pub fn pick_for_bytes(&self, bytes: &[u8]) -> Option<&Regex> {
        if !self.has_dollar || memchr::memchr(b'\r', bytes).is_none() {
            Some(&self.ml_re)
        } else {
            self.crlf_re.as_ref()
        }
    }
}

/// Sound O(len / 8192) step check proving no `\n`-delimited line in `bytes` exceeds `MAX_REGEX_LINE`.
/// Any span > `2 * OVERLONG_STEP_BYTES` without `\n` must completely cover at least one aligned window.
pub(crate) fn no_overlong_lines(bytes: &[u8]) -> bool {
    let mut pos = 0usize;
    while pos + OVERLONG_STEP_BYTES <= bytes.len() {
        if memchr::memchr(b'\n', &bytes[pos..pos + OVERLONG_STEP_BYTES]).is_none() {
            return false;
        }
        pos += OVERLONG_STEP_BYTES;
    }
    true
}

pub(crate) struct PendingLine {
    pub raw: Vec<u8>,
    pub start: u64,
    pub end: u64,
    pub ansi_before: AnsiState,
    pub strip_ansi_line: bool,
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

    pub fn push(
        &mut self,
        raw: &[u8],
        start: u64,
        end: u64,
        ansi_before: AnsiState,
        strip_ansi_line: bool,
    ) {
        let cap = self.slots.len();
        if cap == 0 {
            return;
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
        let slot = &mut self.slots[idx];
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
    pub(super) size: usize,
    pub(super) head_clipped: bool,
}

pub(super) struct SelectionState<'a> {
    pub(super) params: &'a LineSelectParams,
    pub(super) encoding: StreamEncoding,
    pub(super) fallback: &'static Encoding,
    pub(super) wide: bool,
    pub(super) limit: usize,
    pub(super) from_end: bool,
    pub(super) context: usize,
    pub(super) max_matches: usize,
    pub(super) start: u64,
    pub(super) aligned_start: u64,
    pub(super) output: VecDeque<String>,
    pub(super) retained: VecDeque<RetainedLine>,
    pub(super) kept_lines: Option<VecDeque<DecodedLine>>,
    pub(super) preceding: PrecedingRing,
    pub(super) match_starts: VecDeque<u64>,
    pub(super) bytes: usize,
    pub(super) match_count: usize,
    pub(super) trailing: usize,
    pub(super) last_end: Option<u64>,
    pub(super) clipped: bool,
    pub(super) resume_at: Option<u64>,
    pub(super) limited_match_start: Option<u64>,
}

impl<'a> SelectionState<'a> {
    pub(super) fn discard_first(&mut self) {
        if let Some(first) = self.retained.pop_front() {
            self.bytes = self.bytes.saturating_sub(first.size);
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

    fn decode_spec(&self) -> DecodeSpec {
        DecodeSpec {
            encoding: self.encoding,
            fallback: self.fallback,
            wide: self.wide,
        }
    }

    fn materialize_pending(&self, idx: usize) -> DecodedLine {
        let p = self.preceding.get(idx);
        let mut line = DecodedLine::from_raw(
            &p.raw,
            p.start,
            p.end,
            self.decode_spec(),
            p.strip_ansi_line,
            p.ansi_before,
        );
        line.align_to_start(self.start);
        line
    }

    fn append_line(&mut self, line: &DecodedLine) -> bool {
        if self.last_end.is_some_and(|le| line.end <= le) {
            return false;
        }
        let begin = line.begin;

        if self.from_end {
            self.last_end = Some(line.end);
            let (vis_from, size, head_clipped) = line.clip_tail_to_limit(self.limit);
            if head_clipped {
                self.clipped = true;
            }
            while !self.retained.is_empty() && self.bytes + size > self.limit {
                self.discard_first();
            }
            self.output
                .push_back(line.visible.text[vis_from..].to_string());
            self.retained.push_back(RetainedLine {
                start: line.start,
                size,
                head_clipped,
            });
            if let Some(ref mut kept) = self.kept_lines {
                kept.push_back(line.clone());
            }
            self.bytes += size;
            return true;
        }

        let span = line.forward_byte_span();
        if self.resume_at.is_some()
            || (self.bytes > 0
                && (self.bytes >= self.limit
                    || span > self.limit.saturating_sub(self.bytes) as u64))
        {
            self.resume_at.get_or_insert(begin);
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
            self.append_line(&prev);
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
        if !matched && self.trailing == 0 && !crosses_start {
            if self.context > 0 {
                self.preceding
                    .push(raw_slice, l_start, l_end, ansi_before, strip_ansi_line);
            }
            return;
        }

        let mut line = DecodedLine::from_raw(
            raw_slice,
            l_start,
            l_end,
            self.decode_spec(),
            strip_ansi_line,
            ansi_before,
        );
        line.align_to_start(self.start);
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
                            while self.retained.front().is_some_and(|r| r.start < keep_from) {
                                self.discard_first();
                            }
                        }
                    }
                }
                self.flush_preceding();
                self.append_line(&line);
                self.trailing = self.context;
            } else if self.params.filter_regex.is_none() || self.match_count < self.max_matches {
                self.flush_preceding();
                if self.append_line(&line) {
                    self.match_count += 1;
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
                return;
            }
        } else if self.trailing > 0 {
            self.append_line(&line);
            self.trailing -= 1;
        }

        if self.context > 0 {
            self.preceding
                .push(raw_slice, l_start, l_end, ansi_before, strip_ansi_line);
        }
    }
}
