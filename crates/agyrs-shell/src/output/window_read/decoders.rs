//! Raw window slicing and character-boundary alignment for UTF-16, GB18030 and Auto streams.

use super::RawWindowPage;
use crate::output::encoding::{
    StreamEncoding, auto_line_fallback, auto_prefix_end, complete_utf8_end, complete_utf16_end,
    decode_auto_lines, decode_bytes_with_fallback, decode_gb_page, decode_legacy_fragment_with,
    decode_utf16, gb_char_width, is_gb_encoding, is_single_byte_encoding, starts_with_utf8_bom,
};
use crate::shared::limits::OUTPUT_CAP_BYTES;
use encoding_rs::{Encoding, UTF_8};

const GB_LINE_LOOKAHEAD: u64 = 4 * 1024;

#[derive(Clone, Copy)]
pub(super) struct WindowSliceOpts {
    pub(super) tail: bool,
    pub(super) is_final: bool,
    pub(super) min_offset: u64,
    pub(super) fallback: &'static Encoding,
}

fn utf8_floor(buf: &[u8], start: usize, offset: usize) -> usize {
    let mut k = offset.min(buf.len());
    while k > start && k < buf.len() && (buf[k] & 0xC0) == 0x80 {
        k -= 1;
    }
    k
}

fn utf8_next(buf: &[u8], start: usize, end: usize) -> usize {
    let mut next = (start + 1).min(end);
    while next < end && (buf[next] & 0xC0) == 0x80 {
        next += 1;
    }
    next
}

fn read_utf16_window<F>(
    encoding: StreamEncoding,
    read_at: &mut F,
    requested: u64,
    total: u64,
    cap: usize,
    opts: &WindowSliceOpts,
) -> RawWindowPage
where
    F: FnMut(u64, usize) -> Vec<u8>,
{
    if requested >= total {
        return RawWindowPage::empty(requested);
    }
    let min_offset = opts.min_offset.saturating_add(opts.min_offset % 2);
    let effective_req = requested.max(min_offset);
    if effective_req >= total {
        return RawWindowPage::empty(effective_req);
    }
    let base = effective_req
        .saturating_sub((effective_req % 2) + 6)
        .max(min_offset);
    let read_end = total.min(effective_req.saturating_add(cap as u64).saturating_add(6));
    let view = read_at(base, read_end.saturating_sub(base) as usize);
    let limit = if opts.is_final && base + view.len() as u64 == total {
        view.len()
    } else {
        complete_utf16_end(&view, encoding)
    };
    let high_byte = encoding.high_byte();

    let floor = |pos: usize| -> usize {
        if pos >= limit {
            return limit;
        }
        let even = pos - (pos % 2);
        let low = view.get(even + high_byte).copied();
        let prev = even
            .checked_sub(2)
            .and_then(|i| view.get(i + high_byte).copied());
        let is_low_or_odd = low.is_none_or(|b| (0xDC..=0xDF).contains(&b));
        if is_low_or_odd && prev.is_some_and(|b| (0xD8..=0xDB).contains(&b)) && even >= 2 {
            even - 2
        } else {
            even
        }
    };
    let next = |pos: usize| -> usize {
        let high = view.get(pos + high_byte).copied();
        let low = view.get(pos + 2 + high_byte).copied();
        let pair = high.is_some_and(|b| (0xD8..=0xDB).contains(&b))
            && low.is_none_or(|b| (0xDC..=0xDF).contains(&b));
        (pos + if pair { 4 } else { 2 }).min(limit)
    };

    // When `min_offset` cuts mid-surrogate-pair, `base` cannot look back before `min_offset`,
    // leaving an orphaned low surrogate at `view[0..2]`. Skip it so valid UTF-16 never emits U+FFFD.
    let floor_min =
        if base > 0 && base == min_offset && limit >= 2 && (0xDC..=0xDF).contains(&view[high_byte])
        {
            2
        } else {
            0
        };

    let seek = (effective_req - base) as usize;
    let mut start = floor(seek).max(floor_min);
    let mut end = limit;
    let signature = if base == 0 && encoding.has_utf16_bom(&view) {
        2
    } else {
        0
    };

    if opts.tail {
        if start < seek && next(start) < limit {
            start = next(start);
        }
        if start == limit && limit > floor_min {
            start = floor(limit - 1).max(floor_min);
        }
    } else if start < limit {
        end = floor((start + cap).min(limit)).max(start);
        if end == start {
            end = next(start);
        }
        if start == 0 && signature == 2 && end == 2 && limit > end {
            end = next(end);
        }
    }

    let slice = &view[start..end];
    RawWindowPage {
        text: decode_utf16(slice, encoding, base + start as u64 == 0),
        offset: base + start as u64,
        next_offset: base + end as u64,
        tail_ansi_mode: None,
    }
}

fn read_gb_window<F>(
    read_at: &mut F,
    requested: u64,
    total: u64,
    cap: usize,
    opts: &WindowSliceOpts,
) -> RawWindowPage
where
    F: FnMut(u64, usize) -> Vec<u8>,
{
    if requested >= total {
        return RawWindowPage::empty(requested);
    }
    let requested = requested.max(opts.min_offset);
    if requested >= total {
        return RawWindowPage::empty(requested);
    }

    let mut base = requested;
    let mut anchored = base == 0;
    if requested > opts.min_offset {
        let scan_start = requested
            .saturating_sub(OUTPUT_CAP_BYTES as u64)
            .max(opts.min_offset);
        let back = read_at(scan_start, (requested - scan_start) as usize);
        if let Some(lf) = back.iter().rposition(|&b| b == b'\n') {
            base = scan_start + lf as u64 + 1;
            anchored = true;
        } else if opts.min_offset == 0 && requested <= 128 * 1024 {
            base = 0;
            anchored = true;
        } else {
            base = requested
                .saturating_sub(if opts.tail { 4 } else { 0 })
                .max(opts.min_offset);
        }
    }

    let read_end = total.min(requested.saturating_add(cap as u64).saturating_add(4));
    let view = read_at(base, read_end.saturating_sub(base) as usize);
    let eof = opts.is_final && base + view.len() as u64 == total;
    let width_at = |pos: usize| -> usize {
        let w = gb_char_width(&view, pos);
        if w > 0 {
            w
        } else if eof {
            view.len().saturating_sub(pos)
        } else {
            0
        }
    };

    let seek = (requested - base) as usize;
    let mut start = 0usize;
    let mut previous = 0usize;
    while start < seek {
        let w = width_at(start);
        if w == 0 || start + w > seek {
            break;
        }
        previous = start;
        start += w;
    }
    let mut end = start;
    while end < view.len() {
        let w = width_at(end);
        if w == 0 || (!opts.tail && end > start && end + w > start + cap) {
            break;
        }
        end += w;
    }
    if opts.tail && !anchored {
        if let Some(rel_nl) = view[start..].iter().position(|&b| b == b'\n') {
            let nl = start + rel_nl;
            if nl + 1 < end {
                start = nl + 1;
            }
        }
    } else if opts.tail && start < seek {
        let w = width_at(start);
        if w > 0 && start + w < end {
            start += w;
        }
    }
    if opts.tail && start == end {
        start = previous;
    }

    let slice = &view[start..end];
    RawWindowPage {
        text: decode_gb_page(slice, eof && end == view.len()),
        offset: base + start as u64,
        next_offset: base + end as u64,
        tail_ansi_mode: None,
    }
}

fn line_bounds(view: &[u8], head: usize, limit: usize, pos: usize) -> (usize, usize) {
    let clamped = pos.clamp(head, limit);
    let start = memchr::memrchr(b'\n', &view[head..clamped]).map_or(head, |i| head + i + 1);
    let end = memchr::memchr(b'\n', &view[clamped..limit]).map_or(limit, |i| clamped + i);
    (start, end)
}

fn gb_line_boundary(
    view: &[u8],
    line_start: usize,
    pos: usize,
    limit: usize,
    allow_incomplete: bool,
) -> (usize, usize) {
    let mut i = line_start;
    while i < limit {
        let mut w = gb_char_width(view, i);
        if w == 0 && allow_incomplete {
            w = 1;
        }
        if w == 0 {
            return (i, i);
        }
        if pos <= i {
            return (i, i);
        }
        if pos < i + w {
            return (i, (i + w).min(limit));
        }
        i += w;
    }
    (limit, limit)
}

fn multibyte_line_boundary(
    view: &[u8],
    line_start: usize,
    pos: usize,
    limit: usize,
    fallback: &'static Encoding,
    allow_incomplete: bool,
) -> (usize, usize) {
    if auto_line_fallback(&view[line_start..], limit - line_start, fallback) == UTF_8 {
        return (pos, pos);
    }
    if is_gb_encoding(fallback) {
        return gb_line_boundary(view, line_start, pos, limit, allow_incomplete);
    }
    if pos <= line_start {
        return (line_start, line_start);
    }
    let mut decoder = fallback.new_decoder_without_bom_handling();
    let mut out = [0u8; 16];
    let mut char_start = line_start;
    for k in line_start..limit {
        let (_, _, written, _) = decoder.decode_to_utf8(&view[k..=k], &mut out, false);
        if written > 0 {
            let char_end = k + 1;
            if pos <= char_start {
                return (char_start, char_start);
            }
            if pos < char_end {
                return (char_start, char_end);
            }
            char_start = char_end;
        }
    }
    if char_start < limit {
        if !allow_incomplete || pos <= char_start {
            return (char_start, char_start);
        }
        if pos < limit {
            return (char_start, limit);
        }
    }
    (limit, limit)
}

fn decode_window_lines(
    view: &[u8],
    ctx: &SplitContext,
    limit: usize,
    start: usize,
    end: usize,
) -> String {
    let decode_edge = |from: usize, to: usize| -> String {
        if from >= to {
            return String::new();
        }
        let (ls, le) = line_bounds(view, ctx.head, limit, from);
        let bytes = &view[from..to];
        if std::str::from_utf8(&view[ls..le]).is_err() {
            let fallback = auto_line_fallback(&view[ls..], le - ls, ctx.fallback);
            decode_legacy_fragment_with(bytes, ctx.probe_start + from as u64 == 0, fallback)
        } else {
            decode_bytes_with_fallback(
                bytes,
                StreamEncoding::Auto,
                ctx.probe_start + from as u64 == 0,
                ctx.fallback,
            )
        }
    };

    let mut breaks = memchr::memchr_iter(b'\n', &view[start..end]);
    let Some(first) = breaks.next() else {
        return decode_edge(start, end);
    };
    let first_nl = start + first;
    let last_nl = start + breaks.next_back().unwrap_or(first);

    let mut out = decode_edge(start, first_nl);
    out.push_str(&decode_auto_lines(
        &view[first_nl..],
        last_nl + 1 - first_nl,
        ctx.fallback,
    ));
    out.push_str(&decode_edge(last_nl + 1, end));
    out
}

struct SplitOutcome {
    start: usize,
    end: usize,
    mixed_limit: Option<usize>,
}

struct SplitContext {
    head: usize,
    complete_end: usize,
    look_back: usize,
    tail: bool,
    cap: usize,
    at_eof: bool,
    probe_start: u64,
    fallback: &'static Encoding,
}

fn split_at_boundary(view: &[u8], ctx: &SplitContext) -> SplitOutcome {
    let is_utf8 = |from: usize, to: usize| -> bool {
        from >= to || std::str::from_utf8(&view[from..to]).is_ok()
    };

    let mut effective_head = ctx.head;
    if !is_utf8(ctx.head, ctx.complete_end) {
        let (line_start, _) = line_bounds(view, ctx.head, view.len(), ctx.look_back);
        if line_start > ctx.head && is_utf8(line_start, ctx.complete_end) {
            effective_head = line_start;
        } else {
            let use_multibyte = ctx.fallback != UTF_8 && !is_single_byte_encoding(ctx.fallback);
            let last_line = view[ctx.head..]
                .iter()
                .rposition(|&b| b == b'\n')
                .map_or(ctx.head, |r| ctx.head + r + 1);
            let utf8_tail = (last_line > ctx.head || ctx.complete_end == view.len())
                && is_utf8(last_line, ctx.complete_end);
            let mut limit = if utf8_tail {
                ctx.complete_end
            } else {
                view.len()
            };
            if use_multibyte && !utf8_tail && !ctx.at_eof {
                let (ls, _) = line_bounds(view, ctx.head, limit, limit);
                limit = multibyte_line_boundary(view, ls, limit, limit, ctx.fallback, false).0;
            }
            let (sl_start, sl_end) = line_bounds(view, ctx.head, limit, ctx.look_back);
            let start_utf8 = sl_end > sl_start && is_utf8(sl_start, sl_end);
            let mut start = ctx.look_back.min(limit);
            if start_utf8 {
                start = utf8_floor(view, sl_start, start);
                if ctx.tail && start < ctx.look_back {
                    start = utf8_next(view, start, sl_end);
                    if start >= limit {
                        start = utf8_floor(view, sl_start, ctx.look_back.min(limit));
                    }
                }
            } else if use_multibyte && start < sl_end {
                let (floor, ceil) = multibyte_line_boundary(
                    view,
                    sl_start,
                    start,
                    sl_end,
                    ctx.fallback,
                    sl_end < limit || ctx.at_eof,
                );
                start = if ctx.tail && ceil < limit {
                    ceil
                } else {
                    floor
                };
            }
            if ctx.tail && start >= limit && limit > ctx.head {
                let prev = limit - 1;
                let (ls, le) = line_bounds(view, ctx.head, limit, prev);
                start = if is_utf8(ls, le) {
                    utf8_floor(view, ls, prev)
                } else if use_multibyte && prev < le {
                    multibyte_line_boundary(
                        view,
                        ls,
                        prev,
                        le,
                        ctx.fallback,
                        le < limit || ctx.at_eof,
                    )
                    .0
                } else {
                    prev
                };
            }
            if ctx.tail {
                return SplitOutcome {
                    start,
                    end: limit,
                    mixed_limit: Some(limit),
                };
            }
            let mut end = (start + ctx.cap).min(limit);
            if end < limit {
                let (el_start, el_end) = line_bounds(view, ctx.head, limit, end);
                if end > el_start && end < el_end && is_utf8(el_start, el_end) {
                    end = utf8_floor(view, el_start, end);
                    if end == start && start < el_end {
                        end = utf8_next(view, end, el_end);
                    }
                } else if use_multibyte && end > el_start && end < el_end {
                    let (floor, ceil) = multibyte_line_boundary(
                        view,
                        el_start,
                        end,
                        el_end,
                        ctx.fallback,
                        el_end < limit || ctx.at_eof,
                    );
                    end = if floor <= start { ceil } else { floor };
                }
            }
            return SplitOutcome {
                start,
                end,
                mixed_limit: Some(limit),
            };
        }
    }

    let mut start = utf8_floor(view, effective_head, ctx.look_back);
    if ctx.tail && start < ctx.look_back {
        start = utf8_next(view, start, ctx.complete_end);
        // If skipping forward exhausts the entire window, keep that single whole character.
        if start >= ctx.complete_end {
            start = utf8_floor(view, effective_head, ctx.look_back);
        }
    }
    start = start.min(ctx.complete_end);
    let mut end = if ctx.tail {
        ctx.complete_end
    } else {
        utf8_floor(view, start, (start + ctx.cap).min(ctx.complete_end))
    };
    if end == start && start < ctx.complete_end {
        end = utf8_next(view, end, ctx.complete_end);
    } else if ctx.tail && end == start && ctx.complete_end > effective_head {
        start = utf8_floor(view, effective_head, ctx.complete_end - 1);
        end = ctx.complete_end;
    }
    SplitOutcome {
        start,
        end,
        mixed_limit: None,
    }
}
fn read_auto_window<F>(
    read_at: &mut F,
    requested: u64,
    total: u64,
    cap: usize,
    opts: &WindowSliceOpts,
) -> RawWindowPage
where
    F: FnMut(u64, usize) -> Vec<u8>,
{
    if requested >= total {
        return RawWindowPage::empty(requested);
    }
    let requested = requested.max(opts.min_offset);
    if requested >= total {
        return RawWindowPage::empty(requested);
    }

    let mut probe_start = requested
        .saturating_sub(if opts.tail { 6 } else { 4 })
        .max(opts.min_offset);
    let probe_end = total.min(probe_start.saturating_add(cap as u64).saturating_add(16));

    let mut anchored = probe_start == 0;
    let mut look_back = (requested - probe_start) as usize;
    let mut view = read_at(probe_start, probe_end.saturating_sub(probe_start) as usize);
    // The first write may end after the first signature byte. Do not consume it
    // as legacy text, even when the fallback is a single-byte code page.
    if probe_start == 0 && !opts.is_final && matches!(view.as_slice(), [0xff | 0xfe]) {
        return RawWindowPage::empty(requested);
    }

    // A non-ASCII suffix may be valid UTF-8 by itself (GB18030 漏 is UTF-8 ©).
    // Recheck the bounded line prefix before choosing its decoder and byte boundaries.
    let use_multibyte = opts.fallback != UTF_8 && !is_single_byte_encoding(opts.fallback);
    if !anchored
        && use_multibyte
        && probe_start > opts.min_offset
        && !view[..look_back.min(view.len())].contains(&b'\n')
        && !view.is_ascii()
    {
        let max_back = if is_gb_encoding(opts.fallback)
            && opts.min_offset == 0
            && probe_start <= (OUTPUT_CAP_BYTES as u64) * 2
        {
            probe_start
        } else {
            OUTPUT_CAP_BYTES as u64
        };
        let scan_from = probe_start.saturating_sub(max_back).max(opts.min_offset);
        let prefix = read_at(scan_from, (probe_start - scan_from) as usize);
        let lf = memchr::memrchr(b'\n', &prefix);
        probe_start = scan_from + lf.map_or(0, |i| i as u64 + 1);
        anchored = probe_start == 0 || lf.is_some();
        look_back = (requested - probe_start) as usize;
        view = read_at(probe_start, probe_end.saturating_sub(probe_start) as usize);
    }

    let bom = if probe_start == 0 && starts_with_utf8_bom(&view) {
        3
    } else {
        0
    };
    if use_multibyte && !opts.is_final && probe_start + view.len() as u64 == total {
        view.truncate(bom + auto_prefix_end(&view[bom..], anchored));
    }
    if look_back >= view.len() {
        return RawWindowPage::empty(requested);
    }
    let from_bom = bom > 0 && look_back < bom;
    if from_bom && total == bom as u64 {
        return RawWindowPage {
            text: String::new(),
            offset: 0,
            next_offset: bom as u64,
            tail_ansi_mode: None,
        };
    }

    // A valid UTF-8 prefix (C2 A9) can still belong to a GB line. Check only
    // the page's last line and up to three prior bytes for a mid-character seek.
    let view_end = probe_start + view.len() as u64;
    if opts.is_final && !opts.tail && is_gb_encoding(opts.fallback) && view_end < total {
        let edge = (look_back + cap).min(view.len());
        let (ls, le) = line_bounds(&view, look_back.saturating_sub(3), view.len(), edge);
        let start = utf8_floor(&view, ls, look_back.max(ls));
        let line = &view[start..edge];
        if le == view.len()
            && !view[ls..edge].is_ascii()
            && std::str::from_utf8(&line[..complete_utf8_end(line)]).is_ok()
        {
            let limit = total.min(requested.saturating_add(cap as u64 + GB_LINE_LOOKAHEAD));
            let extra = read_at(view_end, (limit - view_end) as usize);
            let keep = memchr::memchr(b'\n', &extra).map_or(extra.len(), |i| i + 1);
            view.extend_from_slice(&extra[..keep]);
        }
    }

    let at_eof = opts.is_final && probe_start + view.len() as u64 == total;
    let complete_end = if at_eof {
        view.len()
    } else {
        complete_utf8_end(&view)
    };

    let mut head = bom;
    if !anchored && probe_start > 0 && bom < complete_end {
        let first_end = view[bom..complete_end]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(complete_end, |r| bom + r);
        if std::str::from_utf8(&view[bom..first_end]).is_err() {
            let mut skip = 0usize;
            while skip < 3 && bom + skip < first_end && (view[bom + skip] & 0xC0) == 0x80 {
                skip += 1;
            }
            if skip > 0 {
                let tail = &view[bom + skip..first_end];
                let confirm_utf8 = if !tail.is_empty() {
                    std::str::from_utf8(tail).is_ok() && (!use_multibyte || !tail.is_ascii())
                } else {
                    !use_multibyte
                        && first_end < complete_end
                        && std::str::from_utf8(&view[first_end..complete_end]).is_ok()
                };
                if confirm_utf8 {
                    head += skip;
                }
            }
        }
    }

    let effective_cap = if from_bom && !opts.tail {
        cap.saturating_sub(bom).max(1)
    } else {
        cap
    };
    let split_ctx = SplitContext {
        head,
        complete_end,
        look_back: look_back.max(head),
        tail: opts.tail,
        cap: effective_cap,
        at_eof,
        probe_start,
        fallback: opts.fallback,
    };
    let split = split_at_boundary(&view, &split_ctx);

    let raw_start = if from_bom && !opts.tail {
        0
    } else {
        split.start
    };
    let text = match split.mixed_limit {
        Some(limit) => decode_window_lines(&view, &split_ctx, limit, split.start, split.end),
        None => decode_bytes_with_fallback(
            &view[split.start..split.end],
            StreamEncoding::Auto,
            probe_start + split.start as u64 == 0,
            opts.fallback,
        ),
    };
    RawWindowPage {
        text,
        offset: probe_start + raw_start as u64,
        next_offset: probe_start + split.end as u64,
        tail_ansi_mode: None,
    }
}

pub(super) fn dispatch_window_read<F>(
    encoding: StreamEncoding,
    read_at: &mut F,
    requested: u64,
    total: u64,
    cap: usize,
    opts: &WindowSliceOpts,
) -> RawWindowPage
where
    F: FnMut(u64, usize) -> Vec<u8>,
{
    match encoding {
        StreamEncoding::Utf16Le | StreamEncoding::Utf16Be => {
            read_utf16_window(encoding, read_at, requested, total, cap, opts)
        }
        StreamEncoding::Gb18030 => read_gb_window(read_at, requested, total, cap, opts),
        StreamEncoding::Auto => read_auto_window(read_at, requested, total, cap, opts),
    }
}
