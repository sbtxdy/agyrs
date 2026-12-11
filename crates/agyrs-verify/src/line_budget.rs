//! Byte/char-bounded line rendering, omission markers, tail packing, and oversized-line folding.

use agyrs_core::budget::{
    slice_safe_chars, slice_safe_chars_tail, slice_utf8_bytes, slice_utf8_bytes_tail,
};
use std::fmt::Write;

pub(crate) fn fits(text: &str, max_chars: usize, max_bytes: usize) -> bool {
    text.len() <= max_bytes && text.chars().count() <= max_chars
}

fn clip_head(text: &str, max_chars: usize, max_bytes: usize) -> &str {
    slice_utf8_bytes(slice_safe_chars(text, max_chars), max_bytes)
}

pub(crate) fn clip_tail(text: &str, max_chars: usize, max_bytes: usize) -> &str {
    slice_utf8_bytes_tail(slice_safe_chars_tail(text, max_chars), max_bytes)
}

pub(crate) fn clamp_head(text: String, max_chars: usize, max_bytes: usize) -> String {
    if fits(&text, max_chars, max_bytes) {
        text
    } else {
        clip_head(&text, max_chars, max_bytes).to_string()
    }
}

pub(crate) fn decimal_digits(mut n: usize) -> usize {
    let mut digits = 1usize;
    while n >= 10 {
        n /= 10;
        digits += 1;
    }
    digits
}

const OMITTED_PREFIX: &str = "... [truncated: ";
const OMITTED_SUFFIX: &str = " lines omitted] ...";

pub(crate) fn omitted_marker_len(omitted: usize) -> usize {
    OMITTED_PREFIX.len() + decimal_digits(omitted) + OMITTED_SUFFIX.len()
}

fn gap_sep_len_with(prev: usize, next: usize, compact_gaps: bool) -> usize {
    match next.saturating_sub(prev + 1) {
        0 => 1,
        omitted if !compact_gaps => omitted_marker_len(omitted) + 2,
        _ => 5,
    }
}

pub(crate) fn gap_sep_len(prev: usize, next: usize) -> usize {
    gap_sep_len_with(prev, next, false)
}

pub(crate) fn omitted_marker(omitted: usize) -> String {
    format!("{OMITTED_PREFIX}{omitted}{OMITTED_SUFFIX}")
}

pub(crate) fn gap_sep(prev: usize, next: usize) -> String {
    match next.saturating_sub(prev + 1) {
        0 => "\n".to_string(),
        omitted => format!("\n{}\n", omitted_marker(omitted)),
    }
}

pub(crate) fn rendered_indices_bytes_with(
    lines: &[String],
    indices: &[usize],
    leading_omission: bool,
    compact_gaps: bool,
) -> usize {
    let Some(&first) = indices.first() else {
        return 0;
    };
    let mut total = if leading_omission && first > 0 {
        omitted_marker_len(first) + 1
    } else {
        0
    };
    for (pos, &idx) in indices.iter().enumerate() {
        if pos > 0 {
            total += gap_sep_len_with(indices[pos - 1], idx, compact_gaps);
        }
        total += lines[idx].len();
    }
    total
}

pub(crate) fn rendered_indices_bytes(
    lines: &[String],
    indices: &[usize],
    leading_omission: bool,
) -> usize {
    rendered_indices_bytes_with(lines, indices, leading_omission, false)
}

pub(crate) fn render_indices_with(
    lines: &[String],
    indices: &[usize],
    leading_omission: bool,
    compact_gaps: bool,
) -> String {
    let Some(&first) = indices.first() else {
        return String::new();
    };
    let mut out = String::with_capacity(rendered_indices_bytes_with(
        lines,
        indices,
        leading_omission,
        compact_gaps,
    ));
    if leading_omission && first > 0 {
        let _ = writeln!(out, "{OMITTED_PREFIX}{first}{OMITTED_SUFFIX}");
    }
    for (pos, &idx) in indices.iter().enumerate() {
        if pos > 0 {
            match idx.saturating_sub(indices[pos - 1] + 1) {
                0 => out.push('\n'),
                omitted if !compact_gaps => {
                    let _ = writeln!(out, "\n{OMITTED_PREFIX}{omitted}{OMITTED_SUFFIX}");
                }
                _ => out.push_str("\n...\n"),
            }
        }
        out.push_str(&lines[idx]);
    }
    out
}

pub(crate) fn render_indices(
    lines: &[String],
    indices: &[usize],
    leading_omission: bool,
) -> String {
    render_indices_with(lines, indices, leading_omission, false)
}

pub(crate) fn pack_tail(
    lines: &[String],
    candidates: &[usize],
    max_chars: usize,
    max_bytes: usize,
    leading_omission: bool,
) -> Vec<usize> {
    if max_chars == 0 || max_bytes == 0 {
        return Vec::new();
    }
    let (mut chosen, mut used_c, mut used_b) = (Vec::new(), 0usize, 0usize);
    for &idx in candidates.iter().rev() {
        let sep = chosen.last().map_or(0, |&next| gap_sep_len(idx, next));
        let hdr = if leading_omission && idx > 0 {
            omitted_marker_len(idx) + 1
        } else {
            0
        };
        let add_c = lines[idx].chars().count() + sep;
        let add_b = lines[idx].len() + sep;
        if used_c + add_c + hdr > max_chars || used_b + add_b + hdr > max_bytes {
            break;
        }
        chosen.push(idx);
        used_c += add_c;
        used_b += add_b;
    }
    chosen.reverse();
    chosen
}

pub(crate) fn fold_oversized_line(
    line: &str,
    line_idx: usize,
    max_chars: usize,
    max_bytes: usize,
) -> String {
    let prefix = (line_idx > 0)
        .then(|| format!("{}\n", omitted_marker(line_idx)))
        .filter(|p| max_chars.min(max_bytes) >= p.len() + 40)
        .unwrap_or_default();
    let (avail_c, avail_b) = (
        max_chars.saturating_sub(prefix.len()),
        max_bytes.saturating_sub(prefix.len()),
    );
    if fits(line, avail_c, avail_b) {
        return format!("{prefix}{line}");
    }
    let min_avail = avail_c.min(avail_b);
    if min_avail <= 7 {
        return format!("{prefix}{}", clip_tail(line, avail_c, avail_b));
    }
    let line_chars = line.chars().count();
    let full_len = format!(" ... [truncated: folded {line_chars} chars] ... ").len();
    let (use_full, reserve, floor) = if min_avail >= full_len + 24 {
        (true, full_len, 8)
    } else {
        (false, 5, 1)
    };
    let (cap_c, cap_b) = (avail_c - reserve, avail_b - reserve);
    let head = clip_head(
        line,
        (cap_c.saturating_mul(28) / 100).max(floor),
        (cap_b.saturating_mul(28) / 100).max(floor),
    );
    let tail = clip_tail(
        line,
        cap_c.saturating_sub(head.chars().count()),
        cap_b.saturating_sub(head.len()),
    );
    if use_full {
        let omitted = line_chars
            .saturating_sub(head.chars().count() + tail.chars().count())
            .max(1);
        format!("{prefix}{head} ... [truncated: folded {omitted} chars] ... {tail}")
    } else {
        format!("{prefix}{head} ... {tail}")
    }
}

pub(crate) fn collect_narrow_tail(lines: &[String], max_bytes: usize) -> String {
    let mut rev_chunks: Vec<&str> = Vec::new();
    let mut acc = 0usize;
    for line in lines.iter().rev() {
        if !rev_chunks.is_empty() {
            acc += 1;
        }
        rev_chunks.push(line.as_str());
        acc += line.len();
        if acc >= max_bytes {
            break;
        }
    }
    rev_chunks.reverse();
    rev_chunks.join("\n")
}
