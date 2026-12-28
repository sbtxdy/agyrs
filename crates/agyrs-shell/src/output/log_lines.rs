//! Complete-line scanner, RE2-equivalent regex filtering, context deduplication,
//! tail selection, and `clipped_line_start` tracking for `log_read` and `exec`.

use super::compact::SnapshotMeta;
pub use super::compact::TailSelectionSnapshot;
use crate::output::ansi::{AnsiState, has_ansi_introducer, strip_ansi_into};
use crate::output::channel::OutputChannel;
use crate::output::encoding::{StreamEncoding, decode_bytes_with_fallback, starts_with_utf8_bom};
use crate::output::line_scan::{
    MAX_RAW_LINE_BYTES, RawReader, exceeds_regex_limit, rewind_to_line_start, strip_line_ending,
};
pub use crate::output::log_lines_fast::{LineSelectParams, LineSelectResult, compile_log_pattern};
use crate::output::log_lines_fast::{
    PrecedingRing, SCAN_CHUNK_BYTES, SelectionState, find_tail_lines_start,
};
use crate::output::sanitize::{
    BINARY_PROBE_BYTES, detect_binary_decoded_text, detect_binary_fragment,
    format_binary_placeholder,
};
use crate::output::terminal_line::{has_terminal_cursor_control, render_terminal_line_streaming};
use crate::output::window_read::ansi_state_at_with_fallback_encoding;
use crate::shared::limits::OUTPUT_CAP_BYTES;
use crate::shared::settings::configured_preview_bytes;
use encoding_rs::{Encoding, GB18030};
mod blocks;
mod progress;
use blocks::BlockPrefilter;
use progress::ProgressLine;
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
}

impl SelectionState<'_> {
    fn match_line(&mut self, target: &str, end: u64) -> Option<bool> {
        let re = self.params.filter_regex.as_ref();
        let matched = re.is_none_or(|r| r.is_match(target));
        if end > self.start {
            return Some(matched);
        }
        if matched {
            self.trailing = self.context;
        } else {
            self.trailing = self.trailing.saturating_sub(1);
        }
        None
    }
}

impl LineScanCtx<'_> {
    fn push(&mut self, b: &[u8], s: u64, e: u64, m: bool, st: bool, an: AnsiState) -> bool {
        self.selection.collect_raw(b, s, e, m, st, an);
        self.selection.should_stop_early()
    }

    fn ansi_at(&self, start: u64) -> AnsiState {
        if self.ansi_offset == Some(start) {
            return self.ansi_state;
        }
        ansi_state_at_with_fallback_encoding(
            self.channel,
            start,
            self.selection.fallback,
            self.selection.encoding,
        )
    }

    fn emit_line(
        &mut self,
        raw: &[u8],
        l_start: u64,
        l_end: u64,
        was_skip: bool,
        progress: Option<ProgressLine>,
    ) -> bool {
        if was_skip {
            self.long_lines_skipped += 1;
            return self.selection.should_stop_early();
        }
        let strip = self.selection.params.strip_ansi;
        let has_ansi_prefix = strip && self.first_ansi_offset.is_some_and(|off| l_end > off);
        if has_ansi_prefix && progress.is_none() {
            self.ansi_state = self.ansi_at(l_start);
        }
        let (enc, fallback) = (self.selection.encoding, self.selection.fallback);
        let stream_start = l_start == 0 && progress.is_none();
        let bom = enc == StreamEncoding::Auto && stream_start && starts_with_utf8_bom(raw);
        let auto_slice = if bom { &raw[3..] } else { raw };
        let decoded: Cow<'_, str> = match enc {
            StreamEncoding::Auto if let Ok(s) = std::str::from_utf8(auto_slice) => Cow::Borrowed(s),
            StreamEncoding::Gb18030 => {
                decode_gb18030_into(raw, &mut self.gb_scratch);
                Cow::Borrowed(self.gb_scratch.as_str())
            }
            _ => Cow::Owned(decode_bytes_with_fallback(raw, enc, stream_start, fallback)),
        };
        let body = strip_line_ending(decoded.as_ref());
        if progress.is_some() || exceeds_regex_limit(body) {
            if !strip || (progress.is_none() && !body.contains('\r')) {
                self.long_lines_skipped += 1;
                return self.selection.should_stop_early();
            }
            let mut line = progress.unwrap_or_else(|| {
                ProgressLine::new(
                    self.selection.decode_spec(),
                    l_start,
                    self.selection.start,
                    self.ansi_state,
                )
            });
            if line.write(raw, &decoded)
                && let Some(ansi) = line.finish(l_start, &mut self.selection)
            {
                self.ansi_state = ansi;
                self.ansi_offset = Some(l_end);
            } else {
                self.long_lines_skipped += 1;
            }
            return self.selection.should_stop_early();
        }
        let (mut st, an, mut used_ansi) = (has_ansi_prefix, self.ansi_state, false);
        if strip {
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
        if used_ansi && exceeds_regex_limit(target) {
            self.long_lines_skipped += 1;
            return self.selection.should_stop_early();
        }
        let Some(matched) = self.selection.match_line(target, l_end) else {
            return false;
        };
        self.push(raw, l_start, l_end, matched, st, an)
    }
}

/// Select and filter complete lines from `channel` according to `params`.
pub fn select_log_lines(channel: &OutputChannel, params: &LineSelectParams) -> LineSelectResult {
    select_log_lines_with_fallback(
        channel,
        params,
        channel.read_encoding(params.encoding).fallback_encoding(),
    )
}

/// Select complete lines and also retain lines for in-memory re-fitting.
pub fn select_log_lines_with_snapshot(
    channel: &OutputChannel,
    params: &LineSelectParams,
) -> (LineSelectResult, Option<TailSelectionSnapshot>) {
    select_log_lines_inner(
        channel,
        params,
        channel.read_encoding(params.encoding).fallback_encoding(),
        0,
        true,
    )
}

pub fn select_log_lines_with_fallback(
    channel: &OutputChannel,
    params: &LineSelectParams,
    fallback: &'static Encoding,
) -> LineSelectResult {
    select_log_lines_inner(channel, params, fallback, 0, false).0
}

/// Resume a forward page at a visible UTF-8 byte boundary relative to `params.offset`.
pub(crate) fn select_log_lines_from(
    channel: &OutputChannel,
    params: &LineSelectParams,
    visible_offset: usize,
) -> LineSelectResult {
    let fallback = channel.read_encoding(params.encoding).fallback_encoding();
    select_log_lines_inner(channel, params, fallback, visible_offset, false).0
}

fn select_log_lines_inner(
    channel: &OutputChannel,
    params: &LineSelectParams,
    fallback: &'static Encoding,
    visible_offset: usize,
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

    let state = channel.read_state(params.encoding);
    let (finished, total_bytes) = (state.finished, state.total_bytes);
    let encoding = state.encoding;
    let wide = encoding.is_utf16();
    let unit = encoding.unit_bytes();
    let mut reader = RawReader::new(channel);
    let end = reader.readable().min(total_bytes);
    let is_eof = finished && end == total_bytes;
    // A spill reader flushes and verifies its length before returning. Only this
    // verified boundary can expose a cap reached while the first spill was opening.
    let truncated = |reader: &RawReader<'_>| {
        state.capture_truncated
            || reader.error().is_some()
            || ((finished || reader.has_spill()) && reader.readable() < total_bytes)
    };

    let start = match params.tail_lines {
        Some(n) => find_tail_lines_start(&mut reader, end, n, encoding, 0),
        None => params.offset.unwrap_or(0),
    };
    if params.strip_ansi && total_bytes > 0 && start < end {
        let probe_bytes = if start == 0 {
            channel.memory_head_range(0, end.min(BINARY_PROBE_BYTES as u64) as usize)
        } else {
            let probe_pos = if wide {
                start - (start % 2)
            } else {
                rewind_to_line_start(&mut reader, start, encoding).0
            };
            let mut buf = Vec::new();
            let probe_len = (end - probe_pos).min(BINARY_PROBE_BYTES as u64) as usize;
            reader.read_into(probe_pos, probe_len, &mut buf);
            buf
        };
        if let Some(report) = detect_binary_fragment(&probe_bytes, encoding) {
            let res = LineSelectResult {
                text: format_binary_placeholder(total_bytes, report),
                offset: params.offset.unwrap_or(0).min(total_bytes),
                next_offset: total_bytes,
                next_visible_offset: None,
                match_count: 0,
                selection_truncated: true,
                long_lines_skipped: 0,
                clipped_line_start: None,
                total_bytes,
                readable_bytes: end.min(reader.readable()),
                log_truncated: truncated(&reader),
                spill_error: reader.into_error(),
            };
            let snap = capture_snapshot.then(|| {
                TailSelectionSnapshot::new(
                    Vec::new(),
                    Vec::new(),
                    SnapshotMeta {
                        base: res.clone(),
                        tail_lines_start: None,
                        binary_override: true,
                        from_end,
                        has_filter,
                        strip_ansi: params.strip_ansi,
                    },
                )
            });
            return (res, snap);
        }
    }
    let scan_start = if context > 0 && start > 0 && start < end && params.tail_lines.is_none() {
        // A random cursor must not walk an arbitrarily long newline-free prefix for context.
        let lookback = (context + 1).saturating_mul(MAX_RAW_LINE_BYTES) as u64;
        let aligned = start - start % unit as u64;
        let floor = aligned.saturating_sub(lookback);
        find_tail_lines_start(&mut reader, start, context + 1, encoding, floor)
    } else {
        start
    };

    let (mut line_start, mut cursor, mut skipping) = if scan_start > 0 && scan_start <= end {
        rewind_to_line_start(&mut reader, scan_start, encoding)
    } else {
        (scan_start, scan_start, false)
    };
    if skipping && params.strip_ansi && scan_start < end {
        // No LF within the rewind limit. Only replay that bounded prefix to recover
        // progress frames and ANSI state at the requested offset.
        cursor = line_start;
        skipping = false;
    }

    let block_prefilter = params
        .filter_regex
        .as_ref()
        .filter(|_| !wide)
        .and_then(BlockPrefilter::from_regex);
    let mut ctx = LineScanCtx {
        channel,
        selection: SelectionState {
            params,
            encoding,
            fallback,
            limit,
            from_end,
            context,
            max_matches,
            start,
            visible_offset,
            aligned_start: start,
            output: VecDeque::new(),
            retained: VecDeque::new(),
            kept_lines: capture_snapshot.then(VecDeque::new),
            kept_matches: Vec::new(),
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
    };

    let mut line_buf: Vec<u8> = Vec::new();
    let mut progress = None;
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

        // A chunk can begin in a split line or pending context. Finish that prefix normally,
        // then try the remaining complete lines once, even if the fast path declines the block.
        let mut block = params.filter_regex.as_ref().zip(block_prefilter.as_ref());
        while pos < len {
            let remaining = &bytes[pos..];
            if let Some((re, pf)) = block.take_if(|_| {
                !skipping
                    && line_raw_len == 0
                    && line_start >= ctx.selection.start
                    && ctx.selection.trailing == 0
                    && !(line_start == 0
                        && encoding == StreamEncoding::Auto
                        && starts_with_utf8_bom(remaining))
            }) && let Some(last_nl) = memchr::memrchr(b'\n', remaining)
                && let Some((consumed, stopped)) =
                    ctx.try_scan_block_fast(&remaining[..=last_nl], cursor, re, pf)
            {
                pos += consumed;
                cursor += consumed as u64;
                line_start = cursor;
                if stopped {
                    stop_early = true;
                    break 'scan;
                }
                continue;
            }
            let lf = encoding.newline_forward(bytes, pos);
            let next = lf.map_or(len, |idx| idx + unit);
            let seg = &bytes[pos..next];
            line_raw_len += seg.len();
            cursor += seg.len() as u64;
            pos = next;
            if !skipping
                && (lf.is_none() || !line_buf.is_empty())
                && !ctx.buffer_segment(&mut line_buf, seg, line_start, &mut progress)
            {
                skipping = true;
                line_buf.clear();
                progress = None;
            }
            if lf.is_some() {
                let (l_start, l_end, was_skipping) = (line_start, cursor, skipping);
                (line_start, line_raw_len, skipping) = (l_end, 0, false);
                let slice = if !was_skipping && line_buf.is_empty() {
                    seg
                } else {
                    &line_buf
                };
                stop_early = ctx.emit_line(slice, l_start, l_end, was_skipping, progress.take());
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
        let _ = ctx.emit_line(&line_buf, l_start, l_end, was_skipping, progress);
        line_buf.clear();
    }

    let LineScanCtx {
        selection: sel,
        long_lines_skipped,
        ..
    } = ctx;
    let next = sel.resume_at.map(|cursor| cursor.raw).unwrap_or_else(|| {
        sel.limited_match_start
            .map_or(line_start, |lim| sel.last_end.unwrap_or(0).max(lim))
    });
    let log_truncated = truncated(&reader);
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
    let mut selection_truncated = sel.clipped || log_truncated || long_lines_skipped > 0;
    if params.strip_ansi
        && let Some(report) = detect_binary_decoded_text(&text)
    {
        text = format_binary_placeholder(total_bytes, report);
        selection_truncated = true;
    }

    let offset = sel
        .retained
        .front()
        .map_or(sel.aligned_start, |line| line.offset);
    let res = LineSelectResult {
        text,
        offset,
        next_offset: offset.max(next),
        next_visible_offset: sel.resume_at.and_then(|cursor| cursor.visible),
        match_count,
        selection_truncated,
        long_lines_skipped,
        clipped_line_start,
        total_bytes,
        readable_bytes: end.min(reader.readable()),
        log_truncated,
        spill_error: reader.into_error(),
    };
    let snapshot = capture_snapshot.then(|| {
        TailSelectionSnapshot::new(
            sel.kept_lines.unwrap_or_default().into(),
            if from_end {
                sel.retained.iter().map(|line| line.matched).collect()
            } else {
                sel.kept_matches
            },
            SnapshotMeta {
                base: LineSelectResult {
                    text: String::new(),
                    ..res.clone()
                },
                tail_lines_start: params.tail_lines.map(|_| start),
                binary_override: false,
                from_end,
                has_filter,
                strip_ansi: params.strip_ansi,
            },
        )
    });
    (res, snapshot)
}

#[cfg(test)]
#[path = "log_lines_tests.rs"]
mod tests;
