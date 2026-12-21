//! Foreground head+tail previews with overlap tracking for compact formatting.

use super::rendered::{SplitLine, split_line};
use super::{RawWindowPage, read_head_preview_raw, read_retained_tail_raw};
use crate::output::ansi::{AnsiMode, AnsiState, strip_ansi_streaming};
use crate::output::channel::OutputChannel;
use crate::output::log_lines_fast::DecodeSpec;
use crate::output::sanitize::{
    BINARY_PROBE_BYTES, detect_binary_decoded_text, detect_binary_stream, format_binary_placeholder,
};
use crate::output::terminal_line::{
    has_terminal_cursor_control, render_terminal_line, render_terminal_line_streaming,
};
use crate::shared::limits::{FAILURE_TAIL_BYTES, OUTPUT_CAP_BYTES};
use encoding_rs::Encoding;
use serde::{Deserialize, Serialize};

/// Tail snippet budget attached to truncated successful foreground previews.
pub const SUCCESS_TAIL_BYTES: usize = 2 * 1024;

/// Foreground head+tail preview produced by `preview_head_and_tail`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewResult {
    pub head: String,
    pub head_next_offset: u64,
    pub tail: Option<String>,
    pub tail_offset: Option<u64>,
    /// UTF-8 byte range `(from, to)` inside `head` that overlaps with `tail`,
    /// enabling compact formatters to remove duplicate preview text while
    /// preserving the complete head in `compact: false` responses.
    pub preview_overlap: Option<(usize, usize)>,
    pub truncated: bool,
    pub total_bytes: u64,
    pub readable_bytes: u64,
    pub log_truncated: bool,
    pub spill_error: Option<String>,
}

/// A preview hint has only a raw byte offset. Leave an edited partial line for
/// log_read, which can also resume inside its final visible text.
fn defer_split_line(
    channel: &OutputChannel,
    head: &mut RawWindowPage,
    readable: u64,
    fallback: &'static Encoding,
) {
    let encoding = channel.encoding();
    if head.next_offset >= readable
        || head.text.ends_with('\n')
        || !channel.may_have_cursor_edits(encoding)
    {
        return;
    }
    let raw = channel.memory_head_range(0, head.next_offset as usize);
    let spec = DecodeSpec { encoding, fallback };
    match split_line(channel, &raw, 0, readable, spec) {
        Some(SplitLine::Edited { start, .. }) => {
            head.text
                .truncate(head.text.rfind('\n').map_or(0, |lf| lf + 1));
            head.next_offset = start as u64;
        }
        Some(SplitLine::CrLf) => {
            head.text.pop();
            head.next_offset -= encoding.unit_bytes() as u64;
        }
        None => {}
    }
}

/// Build a foreground head+tail preview for `channel`.
///
/// - Un-truncated streams return only `head` with `tail: None` and `preview_overlap: None`.
/// - Truncated successful commands attach up to `min(preview_bytes, 2 KiB)` of the true tail
///   and record `preview_overlap` when the tail overlaps the head preview.
/// - Truncated failed commands attach up to `min(preview_bytes, 8 KiB)` of the true tail
///   (preserved in `TailRing` even if disk spilling was capped or failed).
pub fn preview_head_and_tail(
    channel: &OutputChannel,
    preview_bytes: usize,
    failed: bool,
    strip_ansi: bool,
) -> PreviewResult {
    preview_head_and_tail_with_fallback(
        channel,
        preview_bytes,
        failed,
        strip_ansi,
        channel.encoding().fallback_encoding(),
    )
}

pub fn preview_head_and_tail_with_fallback(
    channel: &OutputChannel,
    preview_bytes: usize,
    failed: bool,
    strip_ansi: bool,
    fallback: &'static Encoding,
) -> PreviewResult {
    let head_budget = preview_bytes.clamp(1, OUTPUT_CAP_BYTES);
    let total_bytes = channel.total_bytes();
    let readable_bytes = channel.readable_bytes();
    let log_truncated = channel.log_truncated();
    let spill_error = channel.spill_error();

    if strip_ansi
        && total_bytes > 0
        && let Some(report) = detect_binary_stream(
            &channel.memory_head_range(0, BINARY_PROBE_BYTES),
            channel.encoding(),
        )
    {
        return PreviewResult {
            head: format_binary_placeholder(total_bytes, report),
            head_next_offset: 0,
            tail: None,
            tail_offset: None,
            preview_overlap: None,
            truncated: true,
            total_bytes,
            readable_bytes,
            log_truncated,
            spill_error,
        };
    }

    let mut head_page = read_head_preview_raw(channel, head_budget, fallback);
    if strip_ansi && let Some(report) = detect_binary_decoded_text(&head_page.text) {
        return PreviewResult {
            head: format_binary_placeholder(total_bytes, report),
            head_next_offset: 0,
            tail: None,
            tail_offset: None,
            preview_overlap: None,
            truncated: true,
            total_bytes,
            readable_bytes,
            log_truncated,
            spill_error,
        };
    }
    if strip_ansi {
        defer_split_line(channel, &mut head_page, readable_bytes, fallback);
    }
    let head_had_cursor_edit = strip_ansi && has_terminal_cursor_control(&head_page.text);
    let head = if strip_ansi {
        render_terminal_line(&head_page.text).into_owned()
    } else {
        head_page.text
    };
    let head_truncated = channel.is_head_truncated() || total_bytes > head_budget as u64;

    if !head_truncated {
        return PreviewResult {
            head,
            head_next_offset: head_page.next_offset,
            tail: None,
            tail_offset: None,
            preview_overlap: None,
            truncated: log_truncated,
            total_bytes,
            readable_bytes,
            log_truncated,
            spill_error,
        };
    }

    let tail_limit = head_budget.min(if failed {
        FAILURE_TAIL_BYTES
    } else {
        SUCCESS_TAIL_BYTES
    });
    let tail_page = read_retained_tail_raw(channel, tail_limit, fallback);

    let tail_had_cursor_edit = strip_ansi && has_terminal_cursor_control(&tail_page.text);
    let mut preview_overlap = None;
    let tail_text = if strip_ansi && let Some(report) = detect_binary_decoded_text(&tail_page.text)
    {
        format_binary_placeholder(total_bytes, report)
    } else if tail_page.offset < head_page.next_offset
        && tail_page.offset <= channel.head_bytes() as u64
    {
        let mut ansi_state = AnsiState::default();
        let from = if tail_page.offset == 0 {
            0
        } else {
            let prefix = read_head_preview_raw(channel, tail_page.offset as usize, fallback);
            if prefix.next_offset <= tail_page.offset {
                if strip_ansi {
                    strip_ansi_streaming(&prefix.text, &mut ansi_state).len()
                } else {
                    prefix.text.len()
                }
            } else {
                0
            }
        };
        let cleaned_tail = if strip_ansi {
            render_terminal_line_streaming(&tail_page.text, &mut ansi_state).into_owned()
        } else {
            tail_page.text
        };
        let to = head.len();
        if !head_had_cursor_edit
            && !tail_had_cursor_edit
            && from < to
            && head.is_char_boundary(from)
        {
            preview_overlap = Some((from, to));
        }
        cleaned_tail
    } else if strip_ansi {
        let mut state = AnsiState {
            mode: tail_page.tail_ansi_mode.unwrap_or(AnsiMode::Normal),
        };
        render_terminal_line_streaming(&tail_page.text, &mut state).into_owned()
    } else {
        tail_page.text
    };

    PreviewResult {
        head,
        head_next_offset: head_page.next_offset,
        tail: Some(tail_text),
        tail_offset: Some(tail_page.offset),
        preview_overlap,
        truncated: true,
        total_bytes,
        // Completing the last line may have uncovered an unavailable spill.
        readable_bytes: readable_bytes.min(channel.readable_bytes()),
        log_truncated: channel.log_truncated(),
        spill_error: channel.spill_error(),
    }
}
