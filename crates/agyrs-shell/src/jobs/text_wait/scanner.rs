//! Streaming literal (`LiteralStreamState`, bounded sliding window, 200ms `LINE_GRACE_MS`)
//! and shared page-scanning helpers.

pub(super) use super::regex_scanner::RegexLineState;
use super::{LiteralFinder, TextMatch};
use crate::output::{
    AnsiMode, AnsiState, OutputChannel, RawReader, VisibleText, ansi_state_at_with_fallback,
    bytes_through_text_with_fallback, read_window_with_fallback, read_window_with_raw,
    strip_line_ending, visible_line_with_byte_map,
};
use crate::shared::limits::{MAX_PATTERN_LENGTH, OUTPUT_CAP_BYTES};
use encoding_rs::Encoding;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

pub(super) const CONTEXT_UTF16_UNITS: usize = 2048;
pub(super) const MAX_PATTERN_LEN: usize = MAX_PATTERN_LENGTH;
const LINE_GRACE_MS: u64 = 200;

#[derive(Clone, Copy)]
pub(super) struct PageCfg {
    pub(super) strip_ansi: bool,
    pub(super) fallback: &'static Encoding,
    pub(super) limit: Option<u64>,
}

impl PageCfg {
    pub(super) fn with_limit(self, limit: u64) -> Self {
        Self {
            limit: Some(self.limit.map_or(limit, |prev| prev.min(limit))),
            ..self
        }
    }
}

struct PendingLiteral {
    matched: TextMatch,
    remaining_utf16: usize,
    clipped_end: bool,
    resume_offset: u64,
}

pub(super) struct LiteralStreamState<'a> {
    stream: &'static str,
    channel: &'a OutputChannel,
    start: u64,
    pub(super) offset: u64,
    longest_utf16: usize,
    suffix: String,
    clipped_start: Option<bool>,
    ansi: AnsiState,
    ansi_offset: Option<u64>,
    checkpoints: VecDeque<(usize, u64)>,
    seen_utf16: usize,
    control_start: u64,
    stalled_at: Option<u64>,
    stalled_at_end: bool,
    pending: Option<PendingLiteral>,
    grace_deadline: Option<Instant>,
}

impl<'a> LiteralStreamState<'a> {
    pub(super) fn new(
        stream: &'static str,
        channel: &'a OutputChannel,
        start: u64,
        longest_utf16: usize,
    ) -> Self {
        Self {
            stream,
            channel,
            start,
            offset: start,
            longest_utf16,
            suffix: String::new(),
            clipped_start: None,
            ansi: AnsiState::default(),
            ansi_offset: None,
            checkpoints: VecDeque::new(),
            seen_utf16: 0,
            control_start: start,
            stalled_at: None,
            stalled_at_end: false,
            pending: None,
            grace_deadline: None,
        }
    }

    pub(super) fn pending_next_offset(&self) -> Option<u64> {
        self.pending.as_ref().map(|p| p.matched.next_offset)
    }

    pub(super) fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    pub(super) fn resume_offset(&self) -> u64 {
        let mut off = self.offset;
        if let Some(p) = &self.pending {
            off = off.min(p.resume_offset);
        }
        if self.ansi.mode != AnsiMode::Normal {
            off = off.min(self.control_start);
        }
        if let Some(&(_, cp_off)) = self.checkpoints.front() {
            off = off.min(cp_off);
        }
        self.start.max(off)
    }

    pub(super) fn poll_pending(
        &mut self,
        now: Instant,
        wake_at: &mut Instant,
        exited: bool,
        allow_grace: bool,
    ) -> Option<TextMatch> {
        self.pending.as_ref()?;
        if exited {
            return Some(self.take_pending(
                self.channel.log_truncated() || self.offset < self.channel.total_bytes(),
            ));
        }
        if !allow_grace {
            return None;
        }
        if let Some(gd) = self.grace_deadline {
            *wake_at = (*wake_at).min(gd);
        }
        (now >= *wake_at).then(|| self.take_pending(true))
    }

    fn take_pending(&mut self, mark_truncated: bool) -> TextMatch {
        let mut m = self.pending.take().expect("checked pending").matched;
        self.grace_deadline = None;
        if mark_truncated {
            m.line_truncated = true;
        }
        m
    }

    pub(super) fn drain_buffered(
        &mut self,
        finder: &LiteralFinder,
        cfg: PageCfg,
    ) -> Option<TextMatch> {
        let cap = cfg.limit.unwrap_or_else(|| channel_readable(self.channel));
        let capped = cfg.with_limit(cap);
        loop {
            match self.scan_page(finder, Some(false), capped) {
                (Some(hit), _) => return Some(hit),
                (None, false) => return None,
                (None, true) => {}
            }
        }
    }

    pub(super) fn scan_page(
        &mut self,
        finder: &LiteralFinder,
        line_end: Option<bool>,
        cfg: PageCfg,
    ) -> (Option<TextMatch>, bool) {
        let ch = self.channel;
        let (readable, at_end) = readable_capped(ch, cfg.limit);

        if self.pending.is_some()
            && (ch.spill_error().is_some()
                || ((at_end || ch.log_truncated()) && self.offset >= readable))
        {
            let trunc =
                ch.spill_error().is_some() || ch.log_truncated() || self.offset < ch.total_bytes();
            return (Some(self.take_pending(trunc)), false);
        }
        if self.offset >= readable
            || (self.stalled_at == Some(readable) && self.stalled_at_end == at_end)
        {
            return (None, false);
        }

        let cap = OUTPUT_CAP_BYTES
            .min(readable.saturating_sub(self.offset) as usize)
            .max(1);
        let (page, raw_opt) = read_window_with_raw(ch, self.offset, cap, cfg.fallback);
        if page.spill_error.is_some() && self.pending.is_some() {
            return (Some(self.take_pending(true)), false);
        }
        if page.next_offset <= self.offset {
            (self.stalled_at, self.stalled_at_end) = (Some(readable), at_end);
            return (None, false);
        }
        self.stalled_at = None;

        let Some(raw_bytes) = raw_opt else {
            (self.stalled_at, self.stalled_at_end) = (Some(readable), at_end);
            return (
                self.pending.is_some().then(|| self.take_pending(true)),
                false,
            );
        };

        if cfg.strip_ansi && self.ansi_offset != Some(page.offset) {
            self.ansi = ansi_state_at_with_fallback(ch, page.offset, cfg.fallback);
        }
        self.offset = page.next_offset;
        if self.clipped_start.is_none() {
            self.clipped_start = Some(!offset_starts_line(ch, page.offset));
        }

        let found =
            self.match_in_page((page.offset, &page.text, &raw_bytes), finder, line_end, cfg);
        self.ansi_offset = Some(self.offset);
        if found.is_some() {
            return (found, false);
        }
        let (cur_readable, _) = readable_capped(ch, cfg.limit);
        (None, self.offset < cur_readable)
    }

    fn match_in_page(
        &mut self,
        page: (u64, &str, &[u8]),
        finder: &LiteralFinder,
        line_end: Option<bool>,
        cfg: PageCfg,
    ) -> Option<TextMatch> {
        let (page_offset, page_text, page_raw) = page;
        let old_mode = self.ansi.mode;
        let view = if cfg.strip_ansi {
            visible_line_with_byte_map(page_text, &mut self.ansi)
        } else {
            VisibleText::identity(page_text)
        };
        let encoding = self.channel.encoding();
        let byte_at = |source_idx: usize| -> u64 {
            page_offset
                + bytes_through_text_with_fallback(
                    page_raw,
                    page_text,
                    source_idx,
                    page_offset == 0,
                    encoding,
                    cfg.fallback,
                ) as u64
        };
        let before_page = self.record_checkpoints(page_offset, old_mode, &view, byte_at);

        let (mut cand, remainder) = if let Some(cand) = self.pending.take() {
            (cand, view.text)
        } else {
            let suffix_len = self.suffix.len();
            let mut combined = String::with_capacity(suffix_len + view.text.len());
            combined.push_str(&self.suffix);
            combined.push_str(&view.text);
            let search_from = utf16_tail_start(&self.suffix, self.longest_utf16.saturating_sub(1));
            let Some((at, after)) = finder.find(&combined, search_from) else {
                let keep_start =
                    utf16_tail_start(&combined, CONTEXT_UTF16_UNITS + self.longest_utf16);
                if keep_start > 0 {
                    self.clipped_start = Some(!combined[..keep_start].ends_with('\n'));
                }
                self.suffix = combined[keep_start..].to_string();
                return None;
            };
            let next_offset =
                byte_at(view.source_end_for_visible(after.saturating_sub(suffix_len)));
            let line_start = combined[..at].rfind('\n').map_or(0, |p| p + 1);
            let start =
                line_start + utf16_tail_start(&combined[line_start..at], CONTEXT_UTF16_UNITS);
            let mut matched = TextMatch {
                stream: self.stream,
                next_offset,
                text: combined[at..after].to_string(),
                line: combined[start..after].to_string(),
                line_truncated: start > line_start
                    || (line_start == 0 && self.clipped_start == Some(true)),
            };
            if matched.text.ends_with('\n') {
                matched.line = strip_line_ending(&matched.line).to_string();
                return Some(matched);
            }
            (
                PendingLiteral {
                    matched,
                    remaining_utf16: CONTEXT_UTF16_UNITS,
                    clipped_end: false,
                    resume_offset: self.start.max(before_page),
                },
                combined[after..].to_string(),
            )
        };

        let mut complete = append_literal_line(&mut cand, &remainder);
        let (cur_readable, _) = readable_capped(self.channel, cfg.limit);
        if !complete && !cand.clipped_end && self.offset < cur_readable {
            let extra_cap = (4 * cand.remaining_utf16)
                .clamp(4, OUTPUT_CAP_BYTES)
                .min(cur_readable.saturating_sub(self.offset) as usize)
                .max(1);
            let extra = read_window_with_fallback(
                self.channel,
                Some(self.offset),
                extra_cap,
                false,
                false,
                cfg.fallback,
            );
            let extra_vis = if cfg.strip_ansi {
                visible_line_with_byte_map(&extra.text, &mut self.ansi).text
            } else {
                extra.text
            };
            complete = append_literal_line(&mut cand, &extra_vis);
            self.offset = extra.next_offset;
            if extra.spill_error.is_some() {
                self.grace_deadline = None;
                cand.matched.line_truncated = true;
                return Some(cand.matched);
            }
        }

        let (fin_readable, fin_at_end) = readable_capped(self.channel, cfg.limit);
        let cur_finished = fin_at_end && self.offset >= fin_readable;
        if complete || cur_finished {
            self.grace_deadline = None;
            cand.matched.line_truncated |= cur_finished
                && (self.channel.log_truncated() || self.offset < self.channel.total_bytes());
            return Some(cand.matched);
        }
        if line_end == Some(false) {
            cand.matched.line_truncated = true;
            return Some(cand.matched);
        }
        if line_end.is_none() && cand.clipped_end {
            self.grace_deadline = None;
            return Some(cand.matched);
        }
        if line_end.is_none() {
            self.grace_deadline
                .get_or_insert_with(|| Instant::now() + Duration::from_millis(LINE_GRACE_MS));
        }
        self.pending = Some(cand);
        None
    }

    fn record_checkpoints(
        &mut self,
        page_offset: u64,
        old_mode: AnsiMode,
        view: &VisibleText,
        byte_at: impl Fn(usize) -> u64,
    ) -> u64 {
        let page_start = if old_mode != AnsiMode::Normal {
            self.control_start
        } else {
            page_offset
        };
        self.control_start = page_start;
        let before_page = self.checkpoints.front().map_or(page_start, |&(_, off)| off);
        let view_units = utf16_len(&view.text);
        if view_units > 0 {
            self.seen_utf16 = self.seen_utf16.saturating_add(view_units);
            let keep_from = view_units.saturating_sub(self.longest_utf16);
            let cp_offset = if keep_from > 0 {
                byte_at(view.source_end_for_visible(utf16_head_end(&view.text, keep_from)))
            } else {
                page_start
            };
            self.checkpoints.push_back((self.seen_utf16, cp_offset));
            let min_keep = self.seen_utf16.saturating_sub(self.longest_utf16);
            while self.checkpoints.len() > 1 && self.checkpoints[0].0 <= min_keep {
                self.checkpoints.pop_front();
            }
        }
        before_page
    }
}

pub(super) fn align_readable(readable: u64, wide: bool, at_end: bool) -> u64 {
    if wide && !at_end {
        readable - (readable % 2)
    } else {
        readable
    }
}

pub(super) fn is_at_stream_end(
    channel: &OutputChannel,
    ch_readable: u64,
    capped_readable: u64,
) -> bool {
    if capped_readable != ch_readable {
        return false;
    }
    let (finished, total_bytes) = channel.finish_and_total_bytes();
    (finished && ch_readable >= total_bytes)
        || (channel.log_truncated() && ch_readable >= channel.readable_bytes())
}

fn readable_capped(channel: &OutputChannel, limit: Option<u64>) -> (u64, bool) {
    let ch_readable = channel_readable(channel);
    let readable = limit.map_or(ch_readable, |cap| cap.min(ch_readable));
    (readable, is_at_stream_end(channel, ch_readable, readable))
}

fn append_literal_line(candidate: &mut PendingLiteral, text: &str) -> bool {
    let nl = text.find('\n');
    let raw_seg = nl.map_or(text, |idx| &text[..idx]);
    let segment = if nl.is_some() {
        raw_seg.strip_suffix('\r').unwrap_or(raw_seg)
    } else {
        raw_seg
    };
    let seg_units = utf16_len(segment);
    let taken_str = &segment[..utf16_head_end(segment, candidate.remaining_utf16)];
    let taken_units = utf16_len(taken_str);
    candidate.matched.line.push_str(taken_str);
    candidate.remaining_utf16 = candidate.remaining_utf16.saturating_sub(taken_units);
    if taken_units < seg_units {
        candidate.clipped_end = true;
        candidate.matched.line_truncated = true;
    }
    if nl.is_some()
        && raw_seg.is_empty()
        && !candidate.clipped_end
        && candidate.matched.line.ends_with('\r')
    {
        candidate.matched.line.pop();
    }
    nl.is_some()
}

pub(super) fn channel_readable(channel: &OutputChannel) -> u64 {
    if channel.spill_path().is_some() {
        channel
            .probe_readable_bytes()
            .unwrap_or_else(|_| channel.head_bytes() as u64)
    } else {
        channel.readable_bytes()
    }
}

fn read_raw_exact(channel: &OutputChannel, offset: u64, len: usize) -> Option<Vec<u8>> {
    if len == 0 {
        return Some(Vec::new());
    }
    let mut reader = RawReader::new(channel);
    let mut buf = Vec::with_capacity(len);
    reader.read_into(offset, len, &mut buf);
    if buf.len() == len {
        Some(buf)
    } else if offset.saturating_add(len as u64) <= channel.head_bytes() as u64 {
        Some(channel.memory_head_range(offset as usize, len))
    } else {
        None
    }
}

pub(super) fn offset_starts_line(channel: &OutputChannel, offset: u64) -> bool {
    if offset == 0 {
        return true;
    }
    let encoding = channel.encoding();
    let unit = encoding.unit_bytes();
    offset.is_multiple_of(unit as u64)
        && read_raw_exact(channel, offset - unit as u64, unit).is_some_and(|bytes| {
            encoding.is_newline(&bytes) || (offset == unit as u64 && encoding.has_utf16_bom(&bytes))
        })
}

pub(super) fn utf16_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

pub(super) fn utf16_head_end(s: &str, max_units: usize) -> usize {
    let mut used = 0usize;
    for (idx, ch) in s.char_indices() {
        let w = ch.len_utf16();
        if used + w > max_units {
            return idx;
        }
        used += w;
    }
    s.len()
}

pub(super) fn utf16_tail_start(s: &str, max_units: usize) -> usize {
    let mut used = 0usize;
    let mut start = s.len();
    for (idx, ch) in s.char_indices().rev() {
        let w = ch.len_utf16();
        if used + w > max_units {
            break;
        }
        used += w;
        start = idx;
    }
    start
}
