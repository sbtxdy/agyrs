//! Complete-line scanner, RE2-equivalent regex filtering, context deduplication,
//! tail selection, and `clipped_line_start` tracking for `log_read` and `exec`.

use super::compact::SnapshotMeta;
pub use super::compact::TailSelectionSnapshot;
use crate::output::ansi::{
    AnsiState, has_ansi_introducer, strip_ansi_block_line_aligned, strip_ansi_into,
};
use crate::output::channel::OutputChannel;
use crate::output::encoding::{
    StreamEncoding, decode_bytes_with_fallback, legacy_fallback_encoding, starts_with_utf8_bom,
};
use crate::output::line_scan::{
    RawReader, newline_forward, rewind_to_line_start, strip_line_ending,
};
use crate::output::log_lines_fast::{
    BlockPrefilter, DecodeSpec, DecodedLine, PrecedingRing, SCAN_CHUNK_BYTES, SelectionState,
    find_tail_lines_start, no_overlong_lines, push_tail_context_lines,
};
pub use crate::output::log_lines_fast::{LineSelectParams, LineSelectResult, compile_log_pattern};
use crate::output::sanitize::{
    BINARY_PROBE_BYTES, detect_binary_decoded_text, detect_binary_stream, format_binary_placeholder,
};
use crate::output::terminal_line::{has_terminal_cursor_control, render_terminal_line_streaming};
use crate::output::window_read::ansi_state_at_with_fallback_encoding;
use crate::shared::limits::{MAX_REGEX_LINE, OUTPUT_CAP_BYTES};
use crate::shared::settings::configured_preview_bytes;
use encoding_rs::{Encoding, GB18030};
use regex::Regex;
use std::borrow::Cow;
use std::collections::VecDeque;

fn decode_gb18030_into(raw: &[u8], out: &mut String) {
    out.clear();
    let mut dec = GB18030.new_decoder_without_bom_handling();
    out.reserve(
        dec.max_utf8_buffer_length(raw.len())
            .unwrap_or(raw.len().saturating_mul(3)),
    );
    let _ = dec.decode_to_string(raw, out, true);
}

struct LineScanCtx<'a> {
    channel: &'a OutputChannel,
    selection: SelectionState<'a>,
    long_lines_skipped: usize,
    ansi_state: AnsiState,
    ansi_offset: Option<u64>,
    first_ansi_offset: Option<u64>,
    ansi_scratch: String,
    ansi_block_buf: String,
    gb_scratch: String,
    gb_block_decoded: String,
    forward_kept: Option<Vec<(DecodedLine, bool)>>,
}

impl<'a> LineScanCtx<'a> {
    fn push(&mut self, b: &[u8], s: u64, e: u64, m: bool, st: bool, an: AnsiState) -> bool {
        if self.forward_kept.is_none() {
            self.selection.collect_raw(b, s, e, m, st, an);
            return self.selection.should_stop_early();
        }
        let (prev_len, prev_end) = (self.selection.output.len(), self.selection.last_end);
        let mut cand = Vec::new();
        if m && self.selection.context > 0 {
            for i in 0..self.selection.preceding.len {
                let p = self.selection.preceding.get(i);
                if prev_end.is_none_or(|le| p.end > le) {
                    cand.push((
                        p.raw.clone(),
                        p.start,
                        p.end,
                        p.strip_ansi_line,
                        p.ansi_before,
                    ));
                }
            }
        }
        self.selection.collect_raw(b, s, e, m, st, an);
        let added = self.selection.output.len() - prev_len;
        if added > 0
            && let Some(ref mut fwd) = self.forward_kept
        {
            let cur_added = self.selection.last_end == Some(e) && prev_end != Some(e);
            let spec = DecodeSpec {
                encoding: self.selection.encoding,
                fallback: self.selection.fallback,
                wide: self.selection.wide,
            };
            let start = self.selection.start;
            let mut add = |raw: &[u8], ls: u64, le: u64, sa: bool, ast: AnsiState, im: bool| {
                let mut dl = DecodedLine::from_raw(raw, ls, le, spec, sa, ast);
                dl.align_to_start(start);
                fwd.push((dl, im));
            };
            for (pr, ps, pe, pst, pan) in cand.into_iter().take(added - usize::from(cur_added)) {
                add(&pr, ps, pe, pst, pan, false);
            }
            if cur_added {
                add(b, s, e, st, an, m);
            }
        }
        self.selection.should_stop_early()
    }

    fn emit_line(&mut self, raw: &[u8], l_start: u64, l_end: u64, was_skip: bool) -> bool {
        if was_skip {
            self.long_lines_skipped += 1;
            return self.selection.should_stop_early();
        }
        let (enc, fallback) = (self.selection.encoding, self.selection.fallback);
        let bom = enc == StreamEncoding::Auto && l_start == 0 && starts_with_utf8_bom(raw);
        let auto_slice = if bom { &raw[3..] } else { raw };
        let decoded: Cow<'_, str> = match enc {
            StreamEncoding::Auto if let Ok(s) = std::str::from_utf8(auto_slice) => Cow::Borrowed(s),
            StreamEncoding::Gb18030 => {
                decode_gb18030_into(raw, &mut self.gb_scratch);
                Cow::Borrowed(self.gb_scratch.as_str())
            }
            _ => Cow::Owned(decode_bytes_with_fallback(raw, enc, l_start == 0, fallback)),
        };
        let body = strip_line_ending(decoded.as_ref());
        if body.len() > MAX_REGEX_LINE && body.encode_utf16().count() > MAX_REGEX_LINE {
            self.long_lines_skipped += 1;
            return self.selection.should_stop_early();
        }
        let (mut st, mut an, mut used_ansi) = (false, AnsiState::default(), false);
        if self.selection.params.strip_ansi {
            let has_ansi_prefix = self.first_ansi_offset.is_some_and(|off| l_end > off);
            if has_ansi_prefix {
                if self.ansi_offset != Some(l_start) {
                    self.ansi_state = ansi_state_at_with_fallback_encoding(
                        self.channel,
                        l_start,
                        fallback,
                        self.selection.encoding,
                    );
                }
                (an, st) = (self.ansi_state, true);
            }
            if has_terminal_cursor_control(decoded.as_ref())
                && !decoded.contains('\0')
                && detect_binary_decoded_text(decoded.as_ref()).is_none()
            {
                st = true;
                let rendered =
                    render_terminal_line_streaming(decoded.as_ref(), &mut self.ansi_state);
                self.ansi_scratch.clear();
                self.ansi_scratch.push_str(rendered.as_ref());
                used_ansi = true;
            } else if has_ansi_prefix
                && (!self.ansi_state.is_normal() || has_ansi_introducer(decoded.as_ref()))
            {
                strip_ansi_into(
                    decoded.as_ref(),
                    &mut self.ansi_state,
                    &mut self.ansi_scratch,
                );
                used_ansi = true;
            }
            self.ansi_offset = Some(l_end);
        }
        let target = if used_ansi {
            strip_line_ending(&self.ansi_scratch)
        } else {
            body
        };
        let re = self.selection.params.filter_regex.as_ref();
        let matched = re.is_none_or(|r| r.is_match(target));
        if l_end <= self.selection.start {
            if matched {
                self.selection.trailing = self.selection.context;
            } else if self.selection.trailing > 0 {
                self.selection.trailing -= 1;
            }
            return false;
        }
        self.push(raw, l_start, l_end, matched, st, an)
    }

    /// Block-level SIMD regex fast path over complete LF-terminated bytes.
    fn try_scan_block_fast(
        &mut self,
        complete: &[u8],
        block_base: u64,
        re: &Regex,
        pf: &BlockPrefilter,
    ) -> Option<(usize, bool)> {
        let complete_len = complete.len();
        let block_end = block_base + complete_len as u64;
        if !no_overlong_lines(complete) {
            return None;
        }
        let ansi_free = !self.selection.params.strip_ansi
            || self.first_ansi_offset.is_none_or(|off| block_end <= off);

        match self.selection.encoding {
            StreamEncoding::Auto => {
                let block_str = std::str::from_utf8(complete).ok()?;
                if self.selection.params.strip_ansi && has_terminal_cursor_control(block_str) {
                    return None;
                }
                if ansi_free {
                    let prefilter = pf.pick_for_bytes(complete)?;
                    return self.scan_utf8_block(complete, None, block_base, re, prefilter);
                }
                if !self.ensure_normal_ansi_at(block_base)
                    || !strip_ansi_block_line_aligned(block_str, &mut self.ansi_block_buf)
                {
                    return None;
                }
                let stripped = std::mem::take(&mut self.ansi_block_buf);
                let res = pf.pick_for_bytes(stripped.as_bytes()).and_then(|pf_re| {
                    self.scan_utf8_block(complete, Some(stripped.as_str()), block_base, re, pf_re)
                });
                self.ansi_block_buf = stripped;
                res
            }
            StreamEncoding::Gb18030 => {
                if !ansi_free && !self.ensure_normal_ansi_at(block_base) {
                    return None;
                }
                decode_gb18030_into(complete, &mut self.gb_block_decoded);
                if self.selection.params.strip_ansi
                    && has_terminal_cursor_control(&self.gb_block_decoded)
                {
                    return None;
                }
                let search_text = if ansi_free {
                    self.gb_block_decoded.as_str()
                } else {
                    if !strip_ansi_block_line_aligned(
                        &self.gb_block_decoded,
                        &mut self.ansi_block_buf,
                    ) {
                        return None;
                    }
                    self.ansi_block_buf.as_str()
                };
                let prefilter = pf.pick_for_bytes(search_text.as_bytes())?;
                if prefilter.is_match(search_text) {
                    return None;
                }
                push_tail_context_lines(
                    &mut self.selection.preceding,
                    complete,
                    block_base,
                    0,
                    complete_len,
                    !ansi_free,
                );
                self.finish_block_ansi(block_end);
                Some((complete_len, false))
            }
            StreamEncoding::Utf16Le => None,
        }
    }

    fn finish_block_ansi(&mut self, offset: u64) {
        if self.selection.params.strip_ansi {
            self.ansi_state = AnsiState::default();
            self.ansi_offset = Some(offset);
        }
    }

    fn ensure_normal_ansi_at(&mut self, block_base: u64) -> bool {
        if self.ansi_offset != Some(block_base) {
            self.ansi_state = ansi_state_at_with_fallback_encoding(
                self.channel,
                block_base,
                self.selection.fallback,
                self.selection.encoding,
            );
            self.ansi_offset = Some(block_base);
        }
        self.ansi_state.is_normal()
    }

    fn flush_block_gap(
        &mut self,
        complete: &[u8],
        block_base: u64,
        emitted: &mut usize,
        until: usize,
        strip_ansi: bool,
    ) -> bool {
        while self.selection.trailing > 0 && *emitted < until {
            let t_end = memchr::memchr(b'\n', &complete[*emitted..until])
                .map_or(until, |r| *emitted + r + 1);
            let stopped = self.push(
                &complete[*emitted..t_end],
                block_base + *emitted as u64,
                block_base + t_end as u64,
                false,
                strip_ansi,
                AnsiState::default(),
            );
            *emitted = t_end;
            if stopped {
                self.finish_block_ansi(block_base + *emitted as u64);
                return true;
            }
        }
        push_tail_context_lines(
            &mut self.selection.preceding,
            complete,
            block_base,
            *emitted,
            until,
            strip_ansi,
        );
        false
    }

    fn scan_utf8_block(
        &mut self,
        complete: &[u8],
        stripped: Option<&str>,
        block_base: u64,
        re: &Regex,
        prefilter: &Regex,
    ) -> Option<(usize, bool)> {
        let complete_len = complete.len();
        let strip_ansi = stripped.is_some();
        let search_str = match stripped {
            Some(s) => s,
            None => std::str::from_utf8(complete).ok()?,
        };
        let search_bytes = search_str.as_bytes();
        let search_len = search_bytes.len();
        let (mut search_pos, mut mapped_s, mut mapped_r, mut emitted) = (0, 0, 0, 0);

        while search_pos < search_len
            && let Some(m) = prefilter.find_at(search_str, search_pos)
        {
            if m.start() >= search_len {
                break;
            }
            let s_start = memchr::memrchr(b'\n', &search_bytes[..m.start()]).map_or(0, |i| i + 1);
            let s_end = memchr::memchr(b'\n', &search_bytes[m.start()..])
                .map_or(search_len, |r| m.start() + r + 1);
            search_pos = s_end;
            if !re.is_match(strip_line_ending(&search_str[s_start..s_end])) {
                continue;
            }
            let (l_rel_start, l_rel_end) = if strip_ansi {
                let skip = memchr::memchr_iter(b'\n', &search_bytes[mapped_s..s_start]).count();
                if skip > 0 {
                    mapped_r +=
                        memchr::memchr_iter(b'\n', &complete[mapped_r..]).nth(skip - 1)? + 1;
                }
                let r_end = memchr::memchr(b'\n', &complete[mapped_r..])
                    .map_or(complete_len, |r| mapped_r + r + 1);
                let pair = (mapped_r, r_end);
                (mapped_s, mapped_r) = (s_end, r_end);
                pair
            } else {
                (s_start, s_end)
            };

            if self.flush_block_gap(complete, block_base, &mut emitted, l_rel_start, strip_ansi) {
                return Some((emitted, true));
            }
            let stopped = self.push(
                &complete[l_rel_start..l_rel_end],
                block_base + l_rel_start as u64,
                block_base + l_rel_end as u64,
                true,
                strip_ansi,
                AnsiState::default(),
            );
            emitted = l_rel_end;
            if stopped {
                self.finish_block_ansi(block_base + emitted as u64);
                return Some((emitted, true));
            }
        }
        if self.flush_block_gap(complete, block_base, &mut emitted, complete_len, strip_ansi) {
            return Some((emitted, true));
        }
        self.finish_block_ansi(block_base + complete_len as u64);
        Some((complete_len, false))
    }
}

/// Select and filter complete lines from `channel` according to `params`.
pub fn select_log_lines(channel: &OutputChannel, params: &LineSelectParams) -> LineSelectResult {
    select_log_lines_with_fallback(channel, params, legacy_fallback_encoding())
}

/// Select complete lines and also retain lines for in-memory re-fitting.
pub fn select_log_lines_with_snapshot(
    channel: &OutputChannel,
    params: &LineSelectParams,
) -> (LineSelectResult, Option<TailSelectionSnapshot>) {
    select_log_lines_inner(channel, params, legacy_fallback_encoding(), true)
}

pub fn select_log_lines_with_fallback(
    channel: &OutputChannel,
    params: &LineSelectParams,
    fallback: &'static Encoding,
) -> LineSelectResult {
    select_log_lines_inner(channel, params, fallback, false).0
}

fn select_log_lines_inner(
    channel: &OutputChannel,
    params: &LineSelectParams,
    fallback: &'static Encoding,
    capture_snapshot: bool,
) -> (LineSelectResult, Option<TailSelectionSnapshot>) {
    let limit = params
        .tail_bytes
        .unwrap_or_else(configured_preview_bytes)
        .clamp(1, OUTPUT_CAP_BYTES);
    let from_end =
        params.tail_lines.is_some() || (params.tail_bytes.is_some() && params.offset.is_none());
    let has_filter = params.filter_regex.is_some();
    let context = if has_filter { params.context_lines } else { 0 };
    let max_matches = if has_filter && params.max_matches > 0 {
        params.max_matches
    } else {
        usize::MAX
    };

    let encoding = params.encoding.unwrap_or_else(|| channel.encoding());
    let wide = encoding == StreamEncoding::Utf16Le;
    let unit = if wide { 2usize } else { 1usize };

    let (finished, total_bytes) = channel.finish_and_total_bytes();
    let mut reader = RawReader::new(channel);
    let end = reader.readable().min(total_bytes);
    let is_eof = finished && end == total_bytes;

    let start = match params.tail_lines {
        Some(n) => find_tail_lines_start(&mut reader, end, n, wide),
        None => params.offset.unwrap_or(0),
    };
    if params.strip_ansi && total_bytes > 0 && start < end {
        let probe_bytes = if start == 0 {
            channel.memory_head_range(0, end.min(BINARY_PROBE_BYTES as u64) as usize)
        } else {
            let probe_pos = if wide {
                start - (start % 2)
            } else {
                rewind_to_line_start(&mut reader, start, false).0
            };
            let mut buf = Vec::new();
            let probe_len = (end - probe_pos).min(BINARY_PROBE_BYTES as u64) as usize;
            reader.read_into(probe_pos, probe_len, &mut buf);
            buf
        };
        if let Some(report) = detect_binary_stream(&probe_bytes, encoding) {
            let res = LineSelectResult {
                text: format_binary_placeholder(total_bytes, report),
                offset: params.offset.unwrap_or(0).min(total_bytes),
                next_offset: total_bytes,
                match_count: 0,
                selection_truncated: true,
                long_lines_skipped: 0,
                clipped_line_start: None,
                spill_error: channel.spill_error(),
            };
            let snap = capture_snapshot.then(|| {
                TailSelectionSnapshot::new(
                    Vec::new(),
                    Vec::new(),
                    SnapshotMeta {
                        base: res.clone(),
                        binary_override: true,
                        from_end,
                        has_filter,
                        strip_ansi: params.strip_ansi,
                        total_bytes,
                    },
                )
            });
            return (res, snap);
        }
    }
    let scan_start = if context > 0 && start > 0 && start < end && params.tail_lines.is_none() {
        find_tail_lines_start(&mut reader, start, context + 1, wide)
    } else {
        start
    };

    let (mut line_start, mut cursor, mut skipping) = if scan_start > 0 && scan_start <= end {
        rewind_to_line_start(&mut reader, scan_start, wide)
    } else {
        (scan_start, scan_start, false)
    };

    let block_prefilter = params
        .filter_regex
        .as_ref()
        .and_then(BlockPrefilter::from_regex);
    let mut ctx = LineScanCtx {
        channel,
        selection: SelectionState {
            params,
            encoding,
            fallback,
            wide,
            limit,
            from_end,
            context,
            max_matches,
            start,
            aligned_start: start,
            output: VecDeque::new(),
            retained: VecDeque::new(),
            kept_lines: (capture_snapshot && from_end).then(VecDeque::new),
            preceding: PrecedingRing::new(context),
            match_starts: VecDeque::new(),
            bytes: 0,
            match_count: 0,
            trailing: 0,
            last_end: None,
            clipped: false,
            resume_at: None,
            limited_match_start: None,
        },
        long_lines_skipped: 0,
        ansi_state: AnsiState::default(),
        ansi_offset: None,
        first_ansi_offset: if encoding == channel.encoding() {
            channel.first_ansi_offset()
        } else {
            Some(0)
        },
        ansi_scratch: String::new(),
        ansi_block_buf: String::new(),
        gb_scratch: String::new(),
        gb_block_decoded: String::new(),
        forward_kept: (capture_snapshot && !from_end).then(Vec::new),
    };

    let max_raw_line = 4 * MAX_REGEX_LINE + 8;
    let mut line_buf: Vec<u8> = Vec::new();
    let mut line_raw_len = 0usize;
    let mut stop_early = false;
    let chunk_cap = (end.saturating_sub(cursor) as usize).clamp(1, SCAN_CHUNK_BYTES);
    let mut raw_chunk = vec![0u8; chunk_cap];

    'scan: while cursor < end {
        let want = (end - cursor).min(raw_chunk.len() as u64) as usize;
        let got = reader.read_slice(cursor, &mut raw_chunk[..want]);
        let effective_end = end.min(reader.readable());
        if got == 0 {
            break;
        }
        let mut len = got.min(effective_end.saturating_sub(cursor) as usize);
        if wide && !(is_eof && cursor + len as u64 == total_bytes) {
            len -= len % 2;
        }
        if len == 0 {
            break;
        }
        let bytes = &raw_chunk[..len];
        let mut pos = 0usize;

        if let (Some(re), Some(pf)) = (params.filter_regex.as_ref(), block_prefilter.as_ref())
            && !wide
            && !skipping
            && line_buf.is_empty()
            && line_start >= ctx.selection.start
            && ctx.selection.trailing == 0
            && !(line_start == 0 && encoding == StreamEncoding::Auto && starts_with_utf8_bom(bytes))
            && let Some(last_nl) = memchr::memrchr(b'\n', bytes)
            && let Some((consumed, stopped)) =
                ctx.try_scan_block_fast(&bytes[..last_nl + 1], cursor, re, pf)
        {
            pos = consumed;
            cursor += consumed as u64;
            line_start = cursor;
            if stopped {
                stop_early = true;
                break 'scan;
            }
        }

        while pos < len {
            let lf = newline_forward(bytes, pos, wide);
            let next = lf.map_or(len, |idx| idx + unit);
            let seg = &bytes[pos..next];
            line_raw_len += seg.len();
            cursor += seg.len() as u64;
            pos = next;
            if line_raw_len > max_raw_line {
                skipping = true;
                line_buf.clear();
            } else if !skipping && !(lf.is_some() && line_buf.is_empty()) {
                line_buf.extend_from_slice(seg);
            }
            if lf.is_some() {
                let (l_start, l_end, was_skipping) = (line_start, cursor, skipping);
                (line_start, line_raw_len, skipping) = (l_end, 0, false);
                let slice = if !was_skipping && line_buf.is_empty() {
                    seg
                } else {
                    &line_buf
                };
                stop_early = ctx.emit_line(slice, l_start, l_end, was_skipping);
                line_buf.clear();
                if stop_early {
                    break 'scan;
                }
            }
        }
        if cursor >= effective_end {
            break;
        }
    }

    if !stop_early && is_eof && cursor == total_bytes && line_raw_len > 0 {
        let (l_start, l_end, was_skipping) = (line_start, cursor, skipping);
        line_start = l_end;
        let _ = ctx.emit_line(&line_buf, l_start, l_end, was_skipping);
        line_buf.clear();
    }

    let LineScanCtx {
        selection: sel,
        forward_kept,
        long_lines_skipped,
        ..
    } = ctx;
    let next = sel.resume_at.unwrap_or_else(|| {
        sel.limited_match_start
            .map_or(line_start, |lim| sel.last_end.unwrap_or(0).max(lim))
    });
    let missing_bytes = finished && reader.readable() < total_bytes;
    let clipped_line_start = sel
        .retained
        .front()
        .and_then(|r| r.head_clipped.then_some(r.start));
    let match_count = if params.filter_regex.is_some() {
        sel.match_count
    } else {
        0
    };
    let mut text: String = sel.output.into_iter().collect();
    let mut selection_truncated = sel.clipped
        || missing_bytes
        || channel.log_truncated()
        || long_lines_skipped > 0
        || reader.error().is_some();
    if params.strip_ansi
        && let Some(report) = detect_binary_decoded_text(&text)
    {
        text = format_binary_placeholder(total_bytes, report);
        selection_truncated = true;
    }

    let offset = sel.aligned_start;
    let res = LineSelectResult {
        text,
        offset,
        next_offset: offset.max(next),
        match_count,
        selection_truncated,
        long_lines_skipped,
        clipped_line_start,
        spill_error: reader.into_error(),
    };
    let snapshot = capture_snapshot.then(|| {
        let (kept_lines, kept_matches) = match sel.kept_lines {
            Some(kept) => (kept.into_iter().collect(), Vec::new()),
            None => forward_kept.unwrap_or_default().into_iter().unzip(),
        };
        TailSelectionSnapshot::new(
            kept_lines,
            kept_matches,
            SnapshotMeta {
                base: LineSelectResult {
                    text: String::new(),
                    ..res.clone()
                },
                binary_override: false,
                from_end,
                has_filter,
                strip_ansi: params.strip_ansi,
                total_bytes,
            },
        )
    });
    (res, snapshot)
}

#[cfg(test)]
#[path = "log_lines_tests.rs"]
mod tests;
