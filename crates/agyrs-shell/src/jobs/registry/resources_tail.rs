//! Bounded tail reading for MCP `agyrs-shell://logs/{id}?tail=1` resources.

use super::resources::{
    ChannelSlice, FittedWindow, NOTICE_RESERVE_BYTES, ResourceLogReadResult, STDERR_HEADER,
    STDOUT_HEADER, ceil_char_boundary,
};
use crate::output::{OutputChannel, StreamEncoding, read_window};
use crate::shared::limits::{MAX_RESOURCE_LOG_BYTES, OUTPUT_CAP_BYTES};

fn fit_tail_window(
    channel: &OutputChannel,
    raw_span: usize,
    max_utf8_bytes: usize,
    strip_ansi: bool,
) -> Option<FittedWindow> {
    let mut best: Option<FittedWindow> = None;
    let mut lo = 1usize;
    let mut hi = raw_span.saturating_sub(1);
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        let cand = read_window(channel, None, mid, true, strip_ansi);
        if cand.text.len() <= max_utf8_bytes {
            let better = best.as_ref().is_none_or(|b| {
                cand.offset < b.offset
                    || (cand.offset == b.offset && cand.text.len() >= b.text.len())
            });
            if better {
                best = Some(FittedWindow {
                    text: cand.text,
                    offset: cand.offset,
                    next_offset: cand.next_offset,
                    readable_bytes: cand.readable_bytes,
                    log_truncated: cand.log_truncated,
                });
            }
            lo = mid + 1;
        } else {
            hi = mid.saturating_sub(1);
        }
    }
    best
}

pub(super) fn read_channel_bounded_tail(
    channel: &OutputChannel,
    max_utf8_bytes: usize,
) -> ChannelSlice {
    let strip_ansi = channel.strip_ansi();
    let total_bytes = channel.total_bytes();
    let mut readable_bytes = channel.readable_bytes();
    let mut any_log_truncated = channel.log_truncated();

    if max_utf8_bytes == 0 || readable_bytes == 0 {
        return ChannelSlice {
            text: String::new(),
            next_offset: readable_bytes,
            total_bytes,
            truncated: readable_bytes > 0 || readable_bytes < total_bytes || any_log_truncated,
        };
    }

    let utf16 = channel.encoding() == StreamEncoding::Utf16Le;
    if (!utf16 && max_utf8_bytes <= OUTPUT_CAP_BYTES)
        || (utf16 && max_utf8_bytes <= OUTPUT_CAP_BYTES / 2)
    {
        let initial_cap = if utf16 {
            max_utf8_bytes.saturating_mul(2)
        } else {
            max_utf8_bytes
        }
        .clamp(1, OUTPUT_CAP_BYTES);
        let page = read_window(channel, None, initial_cap, true, strip_ansi);
        readable_bytes = page.readable_bytes;
        any_log_truncated |= page.log_truncated;
        if page.text.len() <= max_utf8_bytes {
            return ChannelSlice {
                text: page.text,
                next_offset: page.next_offset,
                total_bytes,
                truncated: page.offset > 0 || readable_bytes < total_bytes || any_log_truncated,
            };
        }
        let raw_span = page.next_offset.saturating_sub(page.offset) as usize;
        if let Some(fitted) = fit_tail_window(channel, raw_span, max_utf8_bytes, strip_ansi) {
            return ChannelSlice {
                text: fitted.text,
                next_offset: fitted.next_offset,
                total_bytes,
                truncated: true,
            };
        }
        let start = ceil_char_boundary(&page.text, page.text.len().saturating_sub(max_utf8_bytes));
        return ChannelSlice {
            text: page.text[start..].to_string(),
            next_offset: page.next_offset,
            total_bytes,
            truncated: true,
        };
    }

    let raw_span = if utf16 {
        (max_utf8_bytes as u64).saturating_mul(2)
    } else {
        max_utf8_bytes as u64
    };
    let mut pos = readable_bytes.saturating_sub(raw_span);
    let mut first_offset: Option<u64> = None;
    let mut out = String::new();
    let max_chunks = (MAX_RESOURCE_LOG_BYTES / OUTPUT_CAP_BYTES) * 2 + 4;
    for _ in 0..max_chunks {
        let page = read_window(channel, Some(pos), OUTPUT_CAP_BYTES, false, strip_ansi);
        readable_bytes = page.readable_bytes;
        any_log_truncated |= page.log_truncated;
        if page.next_offset <= pos {
            break;
        }
        if first_offset.is_none() {
            first_offset = Some(page.offset);
        }
        out.push_str(&page.text);
        pos = page.next_offset;
        if pos >= readable_bytes {
            break;
        }
    }
    let mut trimmed = false;
    if out.len() > max_utf8_bytes {
        let start = ceil_char_boundary(&out, out.len() - max_utf8_bytes);
        out.drain(..start);
        trimmed = true;
    }
    let start_off = first_offset.unwrap_or(pos);
    ChannelSlice {
        text: out,
        next_offset: pos,
        total_bytes,
        truncated: trimmed || start_off > 0 || readable_bytes < total_bytes || any_log_truncated,
    }
}

fn append_tail_truncation_notice(text: &mut String, budget: usize, notice: &str) {
    if budget == 0 {
        text.clear();
        return;
    }
    if notice.len() >= budget {
        let start = ceil_char_boundary(text, text.len().saturating_sub(budget));
        text.drain(..start);
        return;
    }
    let max_body = budget - notice.len();
    if text.len() > max_body {
        let start = ceil_char_boundary(text, text.len() - max_body);
        text.drain(..start);
    }
    text.push_str(notice);
}

pub(super) fn read_single_stream_tail_result(
    channel: &OutputChannel,
    stream_label: &str,
    effective_limit: usize,
    append_notice_on_cap: bool,
) -> ResourceLogReadResult {
    let readable = channel.readable_bytes();
    let reserve_for_notice = append_notice_on_cap
        && (readable > effective_limit as u64
            || readable < channel.total_bytes()
            || channel.log_truncated());
    let body_budget = if reserve_for_notice {
        effective_limit.saturating_sub(NOTICE_RESERVE_BYTES)
    } else {
        effective_limit
    };

    let mut slice = read_channel_bounded_tail(channel, body_budget);
    if slice.truncated && append_notice_on_cap {
        let mut notice = format!(
            "\n[truncated tail: showing last {} bytes of {}; use ?stream={stream_label}&offset=0 or log_read]",
            slice.text.len(),
            slice.total_bytes
        );
        if !reserve_for_notice
            && effective_limit > NOTICE_RESERVE_BYTES
            && slice.text.len().saturating_add(notice.len()) > effective_limit
        {
            let shrunk_budget = effective_limit.saturating_sub(NOTICE_RESERVE_BYTES);
            slice = read_channel_bounded_tail(channel, shrunk_budget);
            notice = format!(
                "\n[truncated tail: showing last {} bytes of {}; use ?stream={stream_label}&offset=0 or log_read]",
                slice.text.len(),
                slice.total_bytes
            );
        }
        append_tail_truncation_notice(&mut slice.text, effective_limit, &notice);
    } else if slice.text.len() > effective_limit {
        let start = ceil_char_boundary(&slice.text, slice.text.len() - effective_limit);
        slice.text.drain(..start);
        slice.truncated = true;
    }

    ResourceLogReadResult {
        text: slice.text,
        truncated: slice.truncated,
        next_offset: Some(slice.next_offset),
        total_bytes: slice.total_bytes,
    }
}

fn collect_both_streams_tail(
    stdout: &OutputChannel,
    stderr: &OutputChannel,
    body_budget: usize,
) -> (String, bool, u64) {
    let stdout_readable = stdout.readable_bytes();
    let stderr_readable = stderr.readable_bytes();
    let header_overhead = STDOUT_HEADER.len() + 1 + STDERR_HEADER.len();
    if body_budget <= header_overhead {
        let err_slice = read_channel_bounded_tail(stderr, body_budget);
        return (
            err_slice.text,
            true,
            stdout_readable.saturating_add(err_slice.next_offset),
        );
    }

    let avail = body_budget - header_overhead;
    let half = avail / 2;
    let (out_slice, err_slice) = if stderr_readable <= half as u64 {
        let err = read_channel_bounded_tail(stderr, half);
        let out = read_channel_bounded_tail(stdout, avail.saturating_sub(err.text.len()));
        (out, err)
    } else if stdout_readable <= half as u64 {
        let out = read_channel_bounded_tail(stdout, half);
        let err = read_channel_bounded_tail(stderr, avail.saturating_sub(out.text.len()));
        (out, err)
    } else {
        let err = read_channel_bounded_tail(stderr, avail - half);
        let out = read_channel_bounded_tail(stdout, avail.saturating_sub(err.text.len()));
        (out, err)
    };

    let mut out = String::with_capacity(body_budget.min(OUTPUT_CAP_BYTES));
    out.push_str(STDOUT_HEADER);
    out.push_str(&out_slice.text);
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(STDERR_HEADER);
    out.push_str(&err_slice.text);
    let truncated = out_slice.truncated || err_slice.truncated;
    (
        out,
        truncated,
        stdout_readable.saturating_add(err_slice.next_offset),
    )
}

pub(super) fn read_both_streams_tail_result(
    stdout: &OutputChannel,
    stderr: &OutputChannel,
    merged: bool,
    effective_limit: usize,
    append_notice_on_cap: bool,
) -> ResourceLogReadResult {
    let stdout_total = stdout.total_bytes();
    let stderr_total = stderr.total_bytes();

    if merged || stderr_total == 0 {
        return read_single_stream_tail_result(
            stdout,
            "stdout",
            effective_limit,
            append_notice_on_cap,
        );
    }
    if stdout_total == 0 {
        let has_header_room = effective_limit > STDERR_HEADER.len();
        let inner_limit = if has_header_room {
            effective_limit - STDERR_HEADER.len()
        } else {
            effective_limit
        };
        let mut res =
            read_single_stream_tail_result(stderr, "stderr", inner_limit, append_notice_on_cap);
        if !res.text.is_empty() && has_header_room {
            res.text.insert_str(0, STDERR_HEADER);
        }
        return res;
    }

    let combined_total = stdout_total.saturating_add(stderr_total);
    let estimated_total = stdout
        .readable_bytes()
        .saturating_add(stderr.readable_bytes())
        .saturating_add((STDOUT_HEADER.len() + STDERR_HEADER.len() + 1) as u64);
    let reserve = if append_notice_on_cap
        && (estimated_total > effective_limit as u64
            || stdout.log_truncated()
            || stderr.log_truncated())
    {
        NOTICE_RESERVE_BYTES
    } else {
        0
    };
    let body_budget = effective_limit.saturating_sub(reserve);
    let (mut out, mut truncated, mut next_combined) =
        collect_both_streams_tail(stdout, stderr, body_budget);

    if truncated && append_notice_on_cap {
        let notice = "\n[truncated tail; use ?stream=stdout|stderr&offset=0 or log_read]";
        if reserve == 0
            && effective_limit > NOTICE_RESERVE_BYTES
            && out.len().saturating_add(notice.len()) > effective_limit
        {
            let shrunk_budget = effective_limit.saturating_sub(NOTICE_RESERVE_BYTES);
            (out, truncated, next_combined) =
                collect_both_streams_tail(stdout, stderr, shrunk_budget);
        }
        append_tail_truncation_notice(&mut out, effective_limit, notice);
    } else if out.len() > effective_limit {
        let start = ceil_char_boundary(&out, out.len() - effective_limit);
        out.drain(..start);
        truncated = true;
    }

    ResourceLogReadResult {
        text: out,
        truncated,
        next_offset: Some(next_combined),
        total_bytes: combined_total,
    }
}
