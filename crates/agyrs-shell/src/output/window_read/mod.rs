//! Character-boundary window paging, cross-page ANSI state recovery, and
//! foreground head+tail previews with overlap tracking for compact formatting.

mod decoders;
mod preview;
mod rendered;

pub use preview::preview_head_and_tail;

use crate::output::ansi::{AnsiMode, AnsiState, scan_ansi};
use crate::output::channel::OutputChannel;
use crate::output::encoding::StreamEncoding;
use crate::output::line_scan::RawReader;
use crate::output::log_lines_fast::DecodeSpec;
use crate::output::sanitize::{
    BINARY_PROBE_BYTES, detect_binary_decoded_text, detect_binary_fragment, detect_binary_stream,
    format_binary_placeholder,
};
use crate::output::terminal_line::render_terminal_line_streaming;
use crate::shared::limits::OUTPUT_CAP_BYTES;
use decoders::{WindowSliceOpts, dispatch_window_read};
use encoding_rs::Encoding;
use serde::{Deserialize, Serialize};

/// Bounded look-back window used when recovering cross-page ANSI/OSC state before a random seek.
const ANSI_RECOVERY_LOOKBACK_BYTES: u64 = 2048;

/// Decoded byte-aligned page returned by `read_window`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowPage {
    pub text: String,
    pub offset: u64,
    pub next_offset: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_visible_offset: Option<usize>,
    pub total_bytes: u64,
    pub readable_bytes: u64,
    pub truncated: bool,
    pub log_truncated: bool,
    pub spill_error: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct RawWindowPage {
    pub text: String,
    pub offset: u64,
    pub next_offset: u64,
    pub tail_ansi_mode: Option<AnsiMode>,
}

impl RawWindowPage {
    pub(crate) const fn empty(offset: u64) -> Self {
        Self {
            text: String::new(),
            offset,
            next_offset: offset,
            tail_ansi_mode: None,
        }
    }
}

fn read_channel_raw_page_with_fallback(
    channel: &OutputChannel,
    offset: Option<u64>,
    max_bytes: usize,
    from_tail: bool,
    fallback: &'static Encoding,
    encoding: StreamEncoding,
) -> (RawWindowPage, u64, bool, Option<String>) {
    let (page, readable, log_trunc, err, _) = read_channel_raw_page_inner(
        channel,
        offset,
        max_bytes,
        from_tail,
        fallback,
        Some(encoding),
        false,
    );
    (page, readable, log_trunc, err)
}

fn read_channel_raw_page_inner(
    channel: &OutputChannel,
    offset: Option<u64>,
    max_bytes: usize,
    from_tail: bool,
    fallback: &'static Encoding,
    encoding_override: Option<StreamEncoding>,
    capture_raw: bool,
) -> (RawWindowPage, u64, bool, Option<String>, Option<Vec<u8>>) {
    let cap = max_bytes.clamp(1, OUTPUT_CAP_BYTES);
    let tail = from_tail || offset.is_none();

    let mut reader = RawReader::new(channel);
    // A split BOM can finish while opening a spill reader. Resolve it after
    // establishing the readable watermark, including for a nonzero seek.
    let encoding = channel.read_encoding(encoding_override);
    let had_spill = reader.has_spill();
    let readable = reader.readable();
    let (finished, total_bytes) = channel.finish_and_total_bytes();
    let requested = if tail {
        offset.unwrap_or_else(|| readable.saturating_sub(cap as u64))
    } else {
        offset.unwrap_or(0)
    };
    let opts = WindowSliceOpts {
        tail,
        is_final: finished && readable == total_bytes && reader.error().is_none(),
        min_offset: 0,
        fallback,
    };

    let mut last_read: Option<(u64, Vec<u8>)> = None;
    let page = {
        let mut read_fn = |pos: u64, len: usize| -> Vec<u8> {
            let mut buf = Vec::new();
            reader.read_into(pos, len, &mut buf);
            if capture_raw {
                let covers_prev = last_read.as_ref().is_some_and(|(p, b)| {
                    *p <= pos && p + b.len() as u64 >= pos + buf.len() as u64
                });
                if !covers_prev {
                    last_read = Some((pos, buf.clone()));
                }
            }
            buf
        };
        dispatch_window_read(encoding, &mut read_fn, requested, readable, cap, &opts)
    };

    if had_spill && !reader.has_spill() {
        let mem_len = reader.readable();
        let fallback_req = if tail {
            offset.unwrap_or_else(|| mem_len.saturating_sub(cap as u64))
        } else {
            offset.unwrap_or(0)
        };
        let fb_opts = WindowSliceOpts {
            is_final: channel.is_finished() && !channel.is_head_truncated(),
            ..opts
        };
        let mut mem_read = |pos: u64, len: usize| channel.memory_head_range(pos as usize, len);
        let fb_page = dispatch_window_read(
            encoding,
            &mut mem_read,
            fallback_req,
            mem_len,
            cap,
            &fb_opts,
        );
        let raw_bytes = capture_raw.then(|| {
            let raw_len = fb_page.next_offset.saturating_sub(fb_page.offset) as usize;
            channel.memory_head_range(fb_page.offset as usize, raw_len)
        });
        return (
            fb_page,
            mem_len,
            true,
            channel.spill_error().or_else(|| reader.into_error()),
            raw_bytes,
        );
    }

    let raw_bytes = if capture_raw {
        let raw_len = page.next_offset.saturating_sub(page.offset) as usize;
        if raw_len == 0 {
            Some(Vec::new())
        } else if let Some((pos, buf)) = last_read
            && pos <= page.offset
            && pos + buf.len() as u64 >= page.next_offset
        {
            let start = (page.offset - pos) as usize;
            Some(buf[start..start + raw_len].to_vec())
        } else {
            let mut buf = Vec::with_capacity(raw_len);
            reader.read_into(page.offset, raw_len, &mut buf);
            if buf.len() == raw_len {
                Some(buf)
            } else if page.next_offset <= channel.head_bytes() as u64 {
                Some(channel.memory_head_range(page.offset as usize, raw_len))
            } else {
                None
            }
        }
    } else {
        None
    };

    let mut lost_spill = reader.into_error();
    let past_head =
        !had_spill && offset.is_some_and(|o| o > readable) && channel.is_head_truncated();
    let log_truncated = channel.log_truncated() || lost_spill.is_some() || past_head;
    if past_head && lost_spill.is_none() {
        lost_spill = Some("requested offset is past the retained in-memory head".to_string());
    }
    (
        page,
        readable,
        log_truncated,
        channel.spill_error().or(lost_spill),
        raw_bytes,
    )
}

fn scan_ansi_range<F>(start: u64, target: u64, mut read_page: F) -> AnsiState
where
    F: FnMut(u64, usize) -> RawWindowPage,
{
    let mut state = AnsiState::default();
    let mut pos = start;
    while pos < target {
        let chunk = (target - pos).min(OUTPUT_CAP_BYTES as u64) as usize;
        let page = read_page(pos, chunk);
        if page.next_offset <= pos || page.next_offset > target {
            break;
        }
        scan_ansi(&page.text, &mut state, |_, _| {});
        pos = page.next_offset;
    }
    state
}

/// Recover the ANSI parser state entering `target_offset` from a bounded 2 KiB look-back window.
#[cfg(test)]
pub fn ansi_state_at(channel: &OutputChannel, target_offset: u64) -> AnsiState {
    ansi_state_at_with_fallback(
        channel,
        target_offset,
        channel.encoding().fallback_encoding(),
    )
}

#[cfg(test)]
pub(crate) fn ansi_state_at_with_fallback(
    channel: &OutputChannel,
    target_offset: u64,
    fallback: &'static Encoding,
) -> AnsiState {
    ansi_state_at_with_fallback_encoding(channel, target_offset, fallback, channel.encoding())
}

pub(crate) fn ansi_state_at_with_fallback_encoding(
    channel: &OutputChannel,
    target_offset: u64,
    fallback: &'static Encoding,
    encoding: StreamEncoding,
) -> AnsiState {
    let first_ansi = if encoding == channel.encoding() {
        let Some(first) = channel
            .first_ansi_offset()
            .filter(|&first| target_offset > first)
        else {
            return AnsiState::default();
        };
        first
    } else {
        if target_offset == 0 {
            return AnsiState::default();
        }
        0
    };
    let start = target_offset
        .saturating_sub(ANSI_RECOVERY_LOOKBACK_BYTES)
        .max(first_ansi);
    scan_ansi_range(start, target_offset, |pos, chunk| {
        read_channel_raw_page_with_fallback(channel, Some(pos), chunk, false, fallback, encoding).0
    })
}

/// Read an unstripped forward window along with the exact raw bytes for `[page.offset..page.next_offset]`
/// using a single [`RawReader`] handle (eliminating duplicate spill opens and disk reads in stream scans).
#[cfg(test)]
pub fn read_window_with_raw(
    channel: &OutputChannel,
    offset: u64,
    max_bytes: usize,
    fallback: &'static Encoding,
) -> (WindowPage, Option<Vec<u8>>) {
    let (raw_page, readable_bytes, log_truncated, spill_error, raw_bytes) =
        read_channel_raw_page_inner(
            channel,
            Some(offset),
            max_bytes,
            false,
            fallback,
            None,
            true,
        );
    let total_bytes = channel.total_bytes();
    let truncated = raw_page.offset > 0 || raw_page.next_offset < total_bytes || log_truncated;
    let page = WindowPage {
        text: raw_page.text,
        offset: raw_page.offset,
        next_offset: raw_page.next_offset,
        next_visible_offset: None,
        total_bytes,
        readable_bytes,
        truncated,
        log_truncated,
        spill_error,
    };
    (page, raw_bytes)
}

/// Read a character-aligned window of output from `channel`.
///
/// - Explicit `offset`: aligns to a complete character start and pages forward.
/// - `from_tail == true` (or `offset == None`): reads up to `max_bytes` from the end,
///   skipping an incomplete opening character unless the window holds only one character.
/// - While running (`!channel.is_finished()`), incomplete trailing multi-byte sequences
///   are held back without advancing `next_offset`.
/// - Always returns at least one complete character when any complete character is available.
/// - Recovers unclosed ANSI state across page boundaries when `strip_ansi` is true.
pub fn read_window(
    channel: &OutputChannel,
    offset: Option<u64>,
    max_bytes: usize,
    from_tail: bool,
    strip_ansi: bool,
) -> WindowPage {
    read_window_with_encoding(channel, offset, max_bytes, from_tail, strip_ansi, None)
}

/// Read a character-aligned window of output from `channel` using an optional on-demand
/// [`StreamEncoding`] override over the retained raw bytes (still O(1)/bounded seek).
pub fn read_window_with_encoding(
    channel: &OutputChannel,
    offset: Option<u64>,
    max_bytes: usize,
    from_tail: bool,
    strip_ansi: bool,
    encoding_override: Option<StreamEncoding>,
) -> WindowPage {
    read_window_with_fallback_encoding(
        channel,
        offset,
        max_bytes,
        from_tail,
        RenderMode::Window { strip_ansi },
        channel.read_encoding(encoding_override).fallback_encoding(),
        encoding_override,
    )
}

#[cfg(test)]
pub fn read_window_with_fallback(
    channel: &OutputChannel,
    offset: Option<u64>,
    max_bytes: usize,
    from_tail: bool,
    strip_ansi: bool,
    fallback: &'static Encoding,
) -> WindowPage {
    read_window_with_fallback_encoding(
        channel,
        offset,
        max_bytes,
        from_tail,
        RenderMode::Window { strip_ansi },
        fallback,
        None,
    )
}

enum RenderMode {
    Window { strip_ansi: bool },
    ForwardLog { visible_offset: usize },
}

/// Only forward log reads can replay a cursor inside a rendered line.
pub(crate) fn read_rendered_log_window(
    channel: &OutputChannel,
    offset: u64,
    max_bytes: usize,
    encoding: Option<StreamEncoding>,
    visible_offset: usize,
) -> WindowPage {
    read_window_with_fallback_encoding(
        channel,
        Some(offset),
        max_bytes,
        false,
        RenderMode::ForwardLog { visible_offset },
        channel.read_encoding(encoding).fallback_encoding(),
        encoding,
    )
}

fn read_window_with_fallback_encoding(
    channel: &OutputChannel,
    offset: Option<u64>,
    max_bytes: usize,
    from_tail: bool,
    mode: RenderMode,
    fallback: &'static Encoding,
    encoding_override: Option<StreamEncoding>,
) -> WindowPage {
    let strip_ansi = !matches!(mode, RenderMode::Window { strip_ansi: false });
    let total_bytes = channel.total_bytes();
    if strip_ansi
        && total_bytes > 0
        && !from_tail
        && offset == Some(0)
        && let Some(report) = detect_binary_stream(
            &channel.memory_head_range(0, BINARY_PROBE_BYTES),
            channel.read_encoding(encoding_override),
        )
    {
        let readable_bytes = channel.readable_bytes();
        let total_bytes = channel.total_bytes();
        return WindowPage {
            text: format_binary_placeholder(total_bytes, report),
            offset: 0,
            next_offset: total_bytes,
            next_visible_offset: None,
            total_bytes,
            readable_bytes,
            truncated: true,
            log_truncated: channel.log_truncated(),
            spill_error: channel.spill_error(),
        };
    }

    let (raw_page, readable_bytes, log_truncated, spill_error, raw_bytes) =
        read_channel_raw_page_inner(
            channel,
            offset,
            max_bytes,
            from_tail,
            fallback,
            encoding_override,
            strip_ansi,
        );
    let encoding = channel.read_encoding(encoding_override);
    let total_bytes = channel.total_bytes();
    if strip_ansi
        && let Some(report) = raw_bytes
            .as_deref()
            .and_then(|raw| detect_binary_fragment(raw, encoding))
            .or_else(|| detect_binary_decoded_text(&raw_page.text))
    {
        return WindowPage {
            text: format_binary_placeholder(total_bytes, report),
            offset: raw_page.offset,
            next_offset: raw_page.next_offset,
            next_visible_offset: None,
            total_bytes,
            readable_bytes,
            truncated: true,
            log_truncated,
            spill_error,
        };
    }
    let mut page = WindowPage {
        text: raw_page.text,
        offset: raw_page.offset,
        next_offset: raw_page.next_offset,
        next_visible_offset: None,
        total_bytes,
        readable_bytes,
        truncated: raw_page.offset > 0 || raw_page.next_offset < total_bytes || log_truncated,
        log_truncated,
        spill_error,
    };
    if strip_ansi && !page.text.is_empty() {
        let mut state =
            ansi_state_at_with_fallback_encoding(channel, page.offset, fallback, encoding);
        if let RenderMode::ForwardLog { visible_offset } = mode
            && channel.may_have_cursor_edits(encoding)
            && let Some(raw) = raw_bytes
            && rendered::render_page(
                channel,
                &mut page,
                raw,
                DecodeSpec { encoding, fallback },
                state,
                max_bytes.clamp(1, OUTPUT_CAP_BYTES),
                visible_offset,
            )
        {
            return page;
        }
        page.text = render_terminal_line_streaming(&page.text, &mut state).into_owned();
    }
    page
}

/// Read an aligned head preview directly from the channel's in-memory head without touching disk.
pub(crate) fn read_head_preview_raw(
    channel: &OutputChannel,
    cap: usize,
    fallback: &'static Encoding,
) -> RawWindowPage {
    let mem = channel.memory_head();
    let total = mem.len() as u64;
    let (finished, total_bytes) = channel.finish_and_total_bytes();
    let is_final = finished && total == total_bytes;
    let opts = WindowSliceOpts {
        tail: false,
        is_final,
        min_offset: 0,
        fallback,
    };
    let mut read_fn = |pos: u64, len: usize| -> Vec<u8> {
        let s = (pos as usize).min(mem.len());
        let e = s.saturating_add(len).min(mem.len());
        mem[s..e].to_vec()
    };
    dispatch_window_read(
        channel.encoding(),
        &mut read_fn,
        0,
        total,
        cap.clamp(1, OUTPUT_CAP_BYTES),
        &opts,
    )
}

/// Read the true stream tail from `TailRing` (or memory head if unspilled), recovering ANSI state.
pub(crate) fn read_retained_tail_raw(
    channel: &OutputChannel,
    cap: usize,
    fallback: &'static Encoding,
) -> RawWindowPage {
    read_retained_tail_raw_with_encoding(channel, cap, fallback, None)
}

fn read_retained_tail_raw_with_encoding(
    channel: &OutputChannel,
    cap: usize,
    fallback: &'static Encoding,
    encoding_override: Option<StreamEncoding>,
) -> RawWindowPage {
    let effective_cap = cap.clamp(1, OUTPUT_CAP_BYTES);
    // Request the whole retained ring/head so we have look-behind bytes for encoding and ANSI recovery.
    let (mut base, raw_bytes) = channel.tail_raw_with_offset(usize::MAX);
    let encoding = channel.read_encoding(encoding_override);
    if raw_bytes.is_empty() {
        let mut page = RawWindowPage::empty(base);
        page.tail_ansi_mode = Some(AnsiMode::Normal);
        return page;
    }
    let tail_end = base.saturating_add(raw_bytes.len() as u64);
    let (finished, total_bytes) = channel.finish_and_total_bytes();
    let skip = if encoding.is_utf16() && base % 2 == 1 {
        if raw_bytes.len() < 2 {
            let mut page = RawWindowPage::empty(tail_end);
            page.tail_ansi_mode = Some(AnsiMode::Normal);
            return page;
        }
        base += 1;
        1usize
    } else {
        0usize
    };
    let raw_tail = &raw_bytes[skip..];
    let requested = tail_end.saturating_sub(effective_cap as u64).max(base);
    let opts = WindowSliceOpts {
        tail: true,
        is_final: finished && tail_end == total_bytes,
        min_offset: base,
        fallback,
    };
    let mut read_fn = |pos: u64, len: usize| -> Vec<u8> {
        let s = pos.saturating_sub(base) as usize;
        let s = s.min(raw_tail.len());
        let e = s.saturating_add(len).min(raw_tail.len());
        raw_tail[s..e].to_vec()
    };
    let mut page = dispatch_window_read(
        encoding,
        &mut read_fn,
        requested,
        tail_end,
        effective_cap,
        &opts,
    );

    let first_ansi = if encoding == channel.encoding() {
        channel.first_ansi_offset()
    } else {
        (page.offset > 0).then_some(0)
    };
    let mode = match first_ansi {
        Some(first) if page.offset > first && page.offset <= channel.readable_bytes() => {
            ansi_state_at_with_fallback_encoding(channel, page.offset, fallback, encoding).mode
        }
        Some(first) if page.offset > first => {
            // Spill is capped or lost behind the live tail: scan available ring prefix before `page.offset`.
            let prefix_opts = WindowSliceOpts {
                tail: false,
                ..opts
            };
            scan_ansi_range(base.max(first), page.offset, |pos, chunk| {
                dispatch_window_read(encoding, &mut read_fn, pos, tail_end, chunk, &prefix_opts)
            })
            .mode
        }
        _ => AnsiMode::Normal,
    };
    page.tail_ansi_mode = Some(mode);
    page
}

/// Read the real retained tail as visible text (for silence detection and failure diagnostics).
pub fn read_retained_tail_text(
    channel: &OutputChannel,
    max_bytes: usize,
    strip_ansi: bool,
) -> Option<String> {
    read_retained_tail_text_with_encoding(channel, max_bytes, strip_ansi, None)
}

/// Read the real retained tail as visible text using an optional on-demand encoding override.
pub fn read_retained_tail_text_with_encoding(
    channel: &OutputChannel,
    max_bytes: usize,
    strip_ansi: bool,
    encoding_override: Option<StreamEncoding>,
) -> Option<String> {
    if channel.total_bytes() == 0 {
        return None;
    }
    let page = read_retained_tail_raw_with_encoding(
        channel,
        max_bytes,
        channel.read_encoding(encoding_override).fallback_encoding(),
        encoding_override,
    );
    if !strip_ansi {
        return Some(page.text);
    }
    if let Some(report) = detect_binary_decoded_text(&page.text) {
        return Some(format_binary_placeholder(channel.total_bytes(), report));
    }
    let mut state = AnsiState {
        mode: page.tail_ansi_mode.unwrap_or(AnsiMode::Normal),
    };
    Some(render_terminal_line_streaming(&page.text, &mut state).into_owned())
}

#[cfg(test)]
use preview::SUCCESS_TAIL_BYTES;

#[cfg(test)]
#[path = "window_read_tests.rs"]
mod tests;
