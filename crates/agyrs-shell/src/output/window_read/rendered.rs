//! Previews and forward log pages may end before the control that overwrites their last line.

use super::WindowPage;
use crate::output::ansi::{AnsiState, strip_ansi_streaming};
use crate::output::channel::OutputChannel;
use crate::output::encoding::{
    StreamEncoding, bytes_through_text_with_fallback, decode_bytes_with_fallback,
};
use crate::output::line_scan::{MAX_RAW_LINE_BYTES, RawReader};
use crate::output::log_lines_fast::DecodeSpec;
use crate::output::sanitize::{detect_binary_decoded_text, detect_binary_fragment};
use crate::output::terminal_line::{
    clip_head_utf8_end, has_terminal_cursor_control, render_terminal_line_streaming,
};

/// Stop at the first LF or a settled EOF. An open or overlong line keeps window semantics.
fn finish_line(
    channel: &OutputChannel,
    mut pos: u64,
    readable: u64,
    fragment: &[u8],
    encoding: StreamEncoding,
) -> Option<Vec<u8>> {
    // Compact fitting probes several head sizes. Do not reopen the spill for
    // each probe when the line still fits in the retained memory head.
    let memory_end = channel.head_bytes() as u64;
    let mut reader = None;
    let mut line = fragment.to_vec();
    let mut buf = [0u8; 4096];
    while pos < readable {
        let want = (MAX_RAW_LINE_BYTES - line.len())
            .min(buf.len())
            .min((readable - pos) as usize);
        if want == 0 {
            return None;
        }
        let n = if pos + want as u64 <= memory_end {
            channel.read_memory_head_slice(pos as usize, &mut buf[..want])
        } else {
            reader
                .get_or_insert_with(|| RawReader::new(channel))
                .read_slice(pos, &mut buf[..want])
        };
        if n != want {
            return None;
        }
        if let Some(lf) = encoding.newline_forward(&buf[..want], 0) {
            line.extend_from_slice(&buf[..lf + encoding.unit_bytes()]);
            return Some(line);
        }
        line.extend_from_slice(&buf[..want]);
        pos += want as u64;
    }
    (channel.finish_and_total_bytes() == (true, pos)).then_some(line)
}

pub(super) enum SplitLine {
    Edited {
        start: usize,
        raw: Vec<u8>,
        text: String,
    },
    CrLf,
}

pub(super) fn split_line(
    channel: &OutputChannel,
    raw: &[u8],
    offset: u64,
    readable: u64,
    spec: DecodeSpec,
) -> Option<SplitLine> {
    let DecodeSpec { encoding, fallback } = spec;
    let unit = encoding.unit_bytes();
    let start = encoding
        .newline_backward(raw, raw.len().saturating_sub(unit))
        .map_or(0, |lf| lf + unit);
    let fragment = &raw[start..];
    let next = offset + raw.len() as u64;
    let line = finish_line(channel, next, readable, fragment, encoding)?;
    if detect_binary_fragment(&line, encoding).is_some() {
        return None;
    }
    let text = decode_bytes_with_fallback(&line, encoding, offset == 0 && start == 0, fallback);
    if has_terminal_cursor_control(&text) && detect_binary_decoded_text(&text).is_none() {
        Some(SplitLine::Edited {
            start,
            raw: line,
            text,
        })
    } else {
        (line.len() == fragment.len() + unit && text.ends_with("\r\n")).then_some(SplitLine::CrLf)
    }
}

pub(super) fn render_page(
    channel: &OutputChannel,
    page: &mut WindowPage,
    mut raw: Vec<u8>,
    spec: DecodeSpec,
    mut state: AnsiState,
    limit: usize,
    visible_offset: usize,
) -> bool {
    let DecodeSpec { encoding, fallback } = spec;
    let unit = encoding.unit_bytes();
    let mut split_crlf = false;
    if page.next_offset < page.readable_bytes && !page.text.ends_with('\n') {
        match split_line(channel, &raw, page.offset, page.readable_bytes, spec) {
            Some(SplitLine::Edited {
                start,
                raw: line,
                text,
            }) => {
                let last = page.text.rfind('\n').map_or(0, |lf| lf + 1);
                page.text.replace_range(last.., &text);
                raw.extend_from_slice(&line[raw.len() - start..]);
            }
            Some(SplitLine::CrLf) => split_crlf = true,
            None => {}
        }
    }
    if !has_terminal_cursor_control(&page.text) {
        return false;
    }

    let mut output = String::new();
    let mut start = 0;
    let mut remaining = limit;
    for line in page.text.split_inclusive('\n') {
        if remaining == 0 {
            break;
        }
        let end = encoding
            .newline_forward(&raw, start)
            .map_or(raw.len(), |lf| lf + unit);
        if split_crlf && end == raw.len() {
            output.push_str(&strip_ansi_streaming(line, &mut state));
            start = end;
            break;
        }
        let rendered = render_terminal_line_streaming(line, &mut state);
        if !has_terminal_cursor_control(line) {
            if start > 0 && end - start > remaining {
                break;
            }
            output.push_str(&rendered);
            remaining = remaining.saturating_sub(end - start);
            start = end;
            continue;
        }

        let from = if start == 0 {
            rendered.floor_char_boundary(visible_offset)
        } else {
            0
        };
        let slice = &rendered[from..];
        let count = clip_head_utf8_end(slice, remaining);
        if start > 0 && count > remaining {
            break;
        }
        output.push_str(&slice[..count]);
        if count < slice.len() {
            // A final CR frame is often a literal suffix. Keep its real byte cursor when
            // possible. Inserted cells and reordered text need a visible cursor instead.
            if line.ends_with(slice) {
                start += bytes_through_text_with_fallback(
                    &raw[start..end],
                    line,
                    line.len() - slice.len() + count,
                    page.offset == 0 && start == 0,
                    encoding,
                    fallback,
                );
            } else {
                page.next_visible_offset = Some(from + count);
            }
            break;
        }
        remaining = remaining.saturating_sub(count);
        start = end;
    }
    page.text = output;
    page.next_offset = page.offset + start as u64;
    page.truncated = page.offset > 0 || page.next_offset < page.total_bytes || page.log_truncated;
    true
}
