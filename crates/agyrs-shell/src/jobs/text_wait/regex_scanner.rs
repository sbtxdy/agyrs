//! Complete-line RE2 regex scanner (`RegexLineState`, `MAX_REGEX_LINE` skipping).

use super::TextMatch;
use super::scanner::{
    CONTEXT_UTF16_UNITS, MAX_PATTERN_LEN, PageCfg, align_readable, channel_readable,
    is_at_stream_end, utf16_head_end, utf16_len, utf16_tail_start,
};
use crate::output::{
    AnsiState, OutputChannel, RawReader, StreamEncoding, VisibleText, ansi_state_at_with_fallback,
    bytes_through_text_with_fallback, decode_bytes_with_fallback, index_at_byte,
    rewind_to_line_start, starts_with_utf8_bom, strip_line_ending, visible_line_with_byte_map,
};
use crate::shared::limits::{MAX_REGEX_LINE, OUTPUT_CAP_BYTES};
use regex::Regex;

pub(super) struct RegexLineState<'a> {
    stream: &'static str,
    pub(super) channel: &'a OutputChannel,
    start: u64,
    pub(super) line_start: u64,
    pub(super) cursor: u64,
    pub(super) skipping: bool,
    pub(super) line_buf: Vec<u8>,
    pub(super) line_raw_len: usize,
    pub(super) skipped: usize,
    initialized: bool,
    ansi: AnsiState,
    ansi_offset: Option<u64>,
}

impl<'a> RegexLineState<'a> {
    pub(super) fn new(stream: &'static str, channel: &'a OutputChannel, start: u64) -> Self {
        Self {
            stream,
            channel,
            start,
            line_start: start,
            cursor: start,
            skipping: false,
            line_buf: Vec::new(),
            line_raw_len: 0,
            skipped: 0,
            initialized: false,
            ansi: AnsiState::default(),
            ansi_offset: None,
        }
    }

    pub(super) fn resume_offset(&self) -> u64 {
        self.start.max(if self.skipping {
            self.cursor
        } else {
            self.line_start
        })
    }

    pub(super) fn scan_page(&mut self, re: &Regex, cfg: PageCfg) -> (Option<TextMatch>, bool) {
        let mut reader = RawReader::new(self.channel);
        let encoding = self.channel.encoding();
        let wide = encoding.is_utf16();
        let unit = encoding.unit_bytes();
        let mut readable = cfg
            .limit
            .map_or(reader.readable(), |cap| cap.min(reader.readable()));
        let mut at_end = is_at_stream_end(self.channel, reader.readable(), readable);

        // Do not advance to an odd cursor before the second BOM byte arrives.
        if readable == 1
            && !at_end
            && encoding == StreamEncoding::Auto
            && matches!(
                self.channel.memory_head_range(0, 1).as_slice(),
                [0xff | 0xfe]
            )
        {
            return (None, false);
        }

        if !self.initialized {
            if self.start == 0 {
                self.initialized = true;
            } else if self.start <= readable {
                let (ls, cur, skip) = rewind_to_line_start(&mut reader, self.start, encoding);
                (
                    self.line_start,
                    self.cursor,
                    self.skipping,
                    self.initialized,
                ) = (ls, cur, skip, true);
            } else {
                return (None, false);
            }
        }

        let max_raw_line = 4 * MAX_REGEX_LINE + 8;
        let usable_readable = align_readable(readable, wide, at_end);
        if self.cursor < usable_readable {
            let want = (usable_readable - self.cursor).min(OUTPUT_CAP_BYTES as u64) as usize;
            let mut raw_chunk = Vec::new();
            reader.read_into(self.cursor, want, &mut raw_chunk);
            readable = cfg
                .limit
                .map_or(reader.readable(), |cap| cap.min(reader.readable()));
            at_end = is_at_stream_end(self.channel, reader.readable(), readable);
            if !raw_chunk.is_empty() {
                let mut len = raw_chunk
                    .len()
                    .min(readable.saturating_sub(self.cursor) as usize);
                if wide && !(at_end && self.cursor + len as u64 == readable) {
                    len -= len % 2;
                }
                let bytes = &raw_chunk[..len];
                let mut pos = 0usize;
                while pos < len {
                    let lf = encoding.newline_forward(bytes, pos);
                    let next = lf.map_or(len, |idx| idx + unit);
                    self.line_raw_len += next - pos;
                    if self.line_raw_len > max_raw_line {
                        self.skipping = true;
                        self.line_buf.clear();
                    } else if !self.skipping {
                        self.line_buf.extend_from_slice(&bytes[pos..next]);
                    }
                    self.cursor += (next - pos) as u64;
                    pos = next;
                    if lf.is_some()
                        && let Some(hit) = self.flush_sealed_line(false, re, cfg)
                    {
                        return (Some(hit), false);
                    }
                }
            }
        }

        if at_end && self.cursor >= align_readable(readable, wide, at_end) && self.line_raw_len > 0
        {
            let truncated_eof =
                self.channel.log_truncated() || readable < self.channel.total_bytes();
            if let Some(hit) = self.flush_sealed_line(truncated_eof, re, cfg) {
                return (Some(hit), false);
            }
        }

        let cur_readable = if reader.error().is_some() {
            reader.readable()
        } else {
            channel_readable(self.channel)
        };
        let eff_readable = cfg.limit.map_or(cur_readable, |cap| cap.min(cur_readable));
        let eff_at_end = is_at_stream_end(self.channel, cur_readable, eff_readable);
        let backlog = self.cursor < align_readable(eff_readable, wide, eff_at_end)
            || (eff_at_end && self.line_raw_len > 0);
        (None, backlog)
    }

    fn flush_sealed_line(
        &mut self,
        truncated_tail: bool,
        re: &Regex,
        cfg: PageCfg,
    ) -> Option<TextMatch> {
        let raw_taken = std::mem::take(&mut self.line_buf);
        let (l_start, l_end, was_skipping) = (self.line_start, self.cursor, self.skipping);
        (self.line_start, self.line_raw_len, self.skipping) = (l_end, 0, false);
        if was_skipping {
            self.skipped += 1;
            return None;
        }
        self.eval_line(&raw_taken, (l_start, l_end, truncated_tail), re, cfg)
    }

    pub(super) fn eval_line(
        &mut self,
        raw: &[u8],
        span: (u64, u64, bool),
        re: &Regex,
        cfg: PageCfg,
    ) -> Option<TextMatch> {
        let (l_start, l_end, truncated_tail) = span;
        let encoding = self.channel.encoding();
        let raw_line = decode_bytes_with_fallback(raw, encoding, l_start == 0, cfg.fallback);
        let body = strip_line_ending(&raw_line);
        if body.len() > MAX_REGEX_LINE && utf16_len(body) > MAX_REGEX_LINE {
            self.skipped += 1;
            return None;
        }
        let visible =
            if cfg.strip_ansi && self.channel.first_ansi_offset().is_some_and(|o| l_end > o) {
                if self.ansi_offset != Some(l_start) {
                    self.ansi = ansi_state_at_with_fallback(self.channel, l_start, cfg.fallback);
                }
                let view = visible_line_with_byte_map(&raw_line, &mut self.ansi);
                self.ansi_offset = Some(l_end);
                view
            } else {
                if cfg.strip_ansi {
                    self.ansi_offset = Some(l_end);
                }
                VisibleText::identity(&raw_line)
            };
        let signature = if l_start == 0 && encoding.has_utf16_bom(raw) {
            2u64
        } else if l_start == 0 && encoding == StreamEncoding::Auto && starts_with_utf8_bom(raw) {
            3u64
        } else {
            0u64
        };
        let byte_at = |text_idx: usize| -> u64 {
            if text_idx == 0 {
                l_start + signature
            } else {
                l_start
                    + bytes_through_text_with_fallback(
                        raw,
                        &raw_line,
                        text_idx,
                        l_start == 0,
                        encoding,
                        cfg.fallback,
                    ) as u64
            }
        };
        let from_raw = if self.start > l_start {
            index_at_byte(&raw_line, l_end, self.start, &byte_at)
        } else {
            0
        };
        let text = strip_line_ending(&visible.text);
        let from_vis = visible.visible_at_source(from_raw);
        if from_vis > text.len() {
            return None;
        }
        let m = re.find_at(text, from_vis)?;
        let (start, end) = (m.start(), m.end());
        if start == end && l_end <= self.start {
            return None;
        }
        let first = utf16_tail_start(&text[..start], CONTEXT_UTF16_UNITS);
        let after_ctx_end = end + utf16_head_end(&text[end..], CONTEXT_UTF16_UNITS);
        let last = after_ctx_end.min(first + utf16_head_end(&text[first..], 3 * MAX_PATTERN_LEN));
        let match_end = start + utf16_head_end(&text[start..end], MAX_PATTERN_LEN);
        let next_offset = if start == end {
            l_end
        } else {
            byte_at(visible.source_end_for_visible(end))
        };
        Some(TextMatch {
            stream: self.stream,
            next_offset,
            text: text[start..match_end].to_string(),
            line: text[first..last].to_string(),
            line_truncated: truncated_tail || first > 0 || last < text.len(),
        })
    }
}
