//! Compact per-line EOL bitset (`Vec<u64>`), span narrowing, and lossless byte splicing.

use crate::types::MatchSpan;
use agyrs_core::encoding::{
    DetectedEncoding, RequestedEncoding, decode_text_buffer, encode_text_buffer_strict,
    encode_text_fragment_strict,
};

/// Compact 1-bit-per-line record of line endings (`1` = CRLF, `0` = LF).
pub(crate) struct EolBitset {
    bits: Vec<u64>,
    line_breaks: usize,
    crlf_count: usize,
    lf_count: usize,
}

impl EolBitset {
    pub(crate) fn from_raw_text(raw: &str) -> Self {
        let bytes = raw.as_bytes();
        let mut bits = Vec::new();
        let mut line_breaks = 0usize;
        let mut crlf_count = 0usize;
        let mut lf_count = 0usize;
        for (i, &b) in bytes.iter().enumerate() {
            if b == b'\n' {
                let word_idx = line_breaks / 64;
                if word_idx == bits.len() {
                    bits.push(0u64);
                }
                if i > 0 && bytes[i - 1] == b'\r' {
                    bits[word_idx] |= 1u64 << (line_breaks % 64);
                    crlf_count += 1;
                } else {
                    lf_count += 1;
                }
                line_breaks += 1;
            }
        }
        Self {
            bits,
            line_breaks,
            crlf_count,
            lf_count,
        }
    }

    pub(crate) fn is_crlf(&self, line_idx: usize) -> bool {
        if line_idx >= self.line_breaks {
            return false;
        }
        (self.bits[line_idx / 64] & (1u64 << (line_idx % 64))) != 0
    }

    /// Number of CRLF line breaks strictly before `line_idx` (0-based newline index).
    pub(crate) fn crlf_count_before(&self, line_idx: usize) -> usize {
        let clamped = line_idx.min(self.line_breaks);
        let full_words = clamped / 64;
        let rem_bits = clamped % 64;
        let mut total = 0usize;
        for &word in &self.bits[..full_words] {
            total += word.count_ones() as usize;
        }
        if rem_bits > 0 {
            let mask = (1u64 << rem_bits) - 1;
            total += (self.bits[full_words] & mask).count_ones() as usize;
        }
        total
    }

    pub(crate) fn dominant_eol(&self) -> &'static str {
        if self.crlf_count > self.lf_count {
            "\r\n"
        } else {
            "\n"
        }
    }

    pub(crate) fn local_eol_for_lines(&self, start_line: usize, end_line: usize) -> &'static str {
        let crlf_in_span = self
            .crlf_count_before(end_line)
            .saturating_sub(self.crlf_count_before(start_line));
        let total_in_span = end_line.saturating_sub(start_line);
        let lf_in_span = total_in_span.saturating_sub(crlf_in_span);
        if crlf_in_span > lf_in_span {
            return "\r\n";
        }
        if lf_in_span > crlf_in_span {
            return "\n";
        }
        if end_line < self.line_breaks {
            return if self.is_crlf(end_line) { "\r\n" } else { "\n" };
        }
        if start_line > 0 {
            return if self.is_crlf(start_line - 1) {
                "\r\n"
            } else {
                "\n"
            };
        }
        self.dominant_eol()
    }
}

struct NarrowedSpan<'a> {
    start: usize,
    end: usize,
    replacement: &'a str,
}

fn narrow_span<'a>(start: usize, old: &str, new: &'a str) -> Option<NarrowedSpan<'a>> {
    if old == new {
        return None;
    }

    let old_bytes = old.as_bytes();
    let new_bytes = new.as_bytes();
    let mut prefix = old_bytes
        .iter()
        .zip(new_bytes.iter())
        .take_while(|(a, b)| a == b)
        .count();
    while prefix > 0 && (!old.is_char_boundary(prefix) || !new.is_char_boundary(prefix)) {
        prefix -= 1;
    }

    let old_rem = &old[prefix..];
    let new_rem = &new[prefix..];
    let mut suffix = old_rem
        .as_bytes()
        .iter()
        .rev()
        .zip(new_rem.as_bytes().iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    while suffix > 0
        && (!old_rem.is_char_boundary(old_rem.len() - suffix)
            || !new_rem.is_char_boundary(new_rem.len() - suffix))
    {
        suffix -= 1;
    }

    Some(NarrowedSpan {
        start: start + prefix,
        end: start + old.len() - suffix,
        replacement: &new_rem[..new_rem.len() - suffix],
    })
}

struct RawTextSpan {
    raw_start: usize,
    raw_end: usize,
    rendered_replacement: String,
}

fn count_newlines(bytes: &[u8]) -> usize {
    bytes.iter().filter(|&&b| b == b'\n').count()
}

fn build_raw_text_spans(
    raw_content: &str,
    normalized_original: &str,
    spans: &[MatchSpan],
) -> Vec<RawTextSpan> {
    let eol = EolBitset::from_raw_text(raw_content);
    let norm_bytes = normalized_original.as_bytes();
    let mut result = Vec::with_capacity(spans.len());
    let mut norm_cursor = 0usize;
    let mut line_cursor = 0usize;

    for span in spans {
        let old = &normalized_original[span.start..span.end];
        let Some(narrowed) = narrow_span(span.start, old, &span.replacement) else {
            continue;
        };
        line_cursor += count_newlines(&norm_bytes[norm_cursor..narrowed.start]);
        let start_line = line_cursor;
        let raw_start = narrowed.start + eol.crlf_count_before(start_line);

        line_cursor += count_newlines(&norm_bytes[narrowed.start..narrowed.end]);
        let end_line = line_cursor;
        let raw_end = narrowed.end + eol.crlf_count_before(end_line);
        norm_cursor = narrowed.end;

        // With the same number of breaks, edit the corresponding line bodies in place.
        // The splice then copies both the original separators and untouched encoded text.
        let breaks = end_line - start_line;
        if breaks > 0 && count_newlines(narrowed.replacement.as_bytes()) == breaks {
            let old_lines = normalized_original[narrowed.start..narrowed.end].split('\n');
            let new_lines = narrowed.replacement.split('\n');
            let mut raw_pos = raw_start;
            for (index, (old, new)) in old_lines.zip(new_lines).enumerate() {
                if let Some(change) = narrow_span(raw_pos, old, new) {
                    result.push(RawTextSpan {
                        raw_start: change.start,
                        raw_end: change.end,
                        rendered_replacement: change.replacement.to_owned(),
                    });
                }
                raw_pos += old.len() + 1 + usize::from(eol.is_crlf(start_line + index));
            }
            continue;
        }
        let local_eol = eol.local_eol_for_lines(start_line, end_line);
        let rendered_replacement = if local_eol == "\r\n" && narrowed.replacement.contains('\n') {
            narrowed.replacement.replace('\n', "\r\n")
        } else if narrowed.replacement.contains('\r') {
            // In an already normalized payload, every remaining CR is literal data.
            narrowed.replacement.replace("\r\n", "\r\r\n")
        } else {
            narrowed.replacement.to_string()
        };
        result.push(RawTextSpan {
            raw_start,
            raw_end,
            rendered_replacement,
        });
    }
    result
}

fn encode_span_payload(
    text: &str,
    encoding: DetectedEncoding,
    rel_path: &str,
) -> Result<Vec<u8>, String> {
    encode_text_fragment_strict(text, encoding, rel_path)
        .map_err(|err| format!("{rel_path}: {err}"))
}

fn advance_gb18030_bytes(raw_bytes: &[u8], mut pos: usize, char_count: usize) -> Option<usize> {
    for _ in 0..char_count {
        let b0 = *raw_bytes.get(pos)?;
        if b0 <= 0x80 {
            pos += 1;
        } else {
            let b1 = *raw_bytes.get(pos + 1)?;
            if (0x30..=0x39).contains(&b1) {
                raw_bytes.get(pos + 3)?;
                pos += 4;
            } else {
                pos += 2;
            }
        }
    }
    Some(pos)
}

fn splice_raw_bytes_lossless(
    raw_bytes: &[u8],
    raw_content: &str,
    raw_spans: &[RawTextSpan],
    encoding: DetectedEncoding,
    has_bom: bool,
    rel_path: &str,
) -> Result<Option<Vec<u8>>, String> {
    let bom_len = match (encoding, has_bom) {
        (DetectedEncoding::Utf8, true) => 3,
        (DetectedEncoding::Utf16Le | DetectedEncoding::Utf16Be, true) => 2,
        _ => 0,
    };
    if raw_bytes.len() < bom_len {
        return Ok(None);
    }

    let mut out = Vec::with_capacity(raw_bytes.len());
    let mut text_cursor = 0usize;
    let mut byte_cursor = bom_len;
    out.extend_from_slice(&raw_bytes[..bom_len]);

    let advance_bytes = |from_text: usize, to_text: usize, cur_byte: usize| -> Option<usize> {
        let seg = raw_content.get(from_text..to_text)?;
        match encoding {
            DetectedEncoding::Utf8 => cur_byte.checked_add(seg.len()),
            DetectedEncoding::Utf16Le | DetectedEncoding::Utf16Be => {
                let units: usize = seg.chars().map(char::len_utf16).sum();
                units.checked_mul(2).and_then(|n| cur_byte.checked_add(n))
            }
            DetectedEncoding::Gb18030 => {
                advance_gb18030_bytes(raw_bytes, cur_byte, seg.chars().count())
            }
        }
    };

    for span in raw_spans {
        let Some(span_byte_start) = advance_bytes(text_cursor, span.raw_start, byte_cursor) else {
            return Ok(None);
        };
        if span_byte_start > raw_bytes.len() {
            return Ok(None);
        }
        out.extend_from_slice(&raw_bytes[byte_cursor..span_byte_start]);

        let Some(span_byte_end) = advance_bytes(span.raw_start, span.raw_end, span_byte_start)
        else {
            return Ok(None);
        };
        if span_byte_end > raw_bytes.len() {
            return Ok(None);
        }

        let encoded_rep = encode_span_payload(&span.rendered_replacement, encoding, rel_path)?;
        out.extend_from_slice(&encoded_rep);

        text_cursor = span.raw_end;
        byte_cursor = span_byte_end;
    }

    let Some(final_byte_end) = advance_bytes(text_cursor, raw_content.len(), byte_cursor) else {
        return Ok(None);
    };
    if final_byte_end != raw_bytes.len() {
        return Ok(None);
    }
    out.extend_from_slice(&raw_bytes[byte_cursor..]);
    Ok(Some(out))
}

fn verify_roundtrip(
    bytes: &[u8],
    expected: &str,
    encoding: DetectedEncoding,
    has_bom: bool,
    rel_path: &str,
) -> Result<(), String> {
    let ok = match encoding {
        DetectedEncoding::Utf8 => {
            let payload = if has_bom {
                bytes.strip_prefix(&[0xEF, 0xBB, 0xBF])
            } else {
                Some(bytes)
            };
            payload
                .and_then(|p| std::str::from_utf8(p).ok())
                .is_some_and(|decoded| decoded == expected)
        }
        DetectedEncoding::Utf16Le => {
            decode_text_buffer(bytes, rel_path, RequestedEncoding::Utf16Le, true)
                .is_ok_and(|d| d.has_bom == has_bom && d.raw_content == expected)
        }
        DetectedEncoding::Utf16Be => {
            decode_text_buffer(bytes, rel_path, RequestedEncoding::Utf16Be, true)
                .is_ok_and(|d| d.has_bom == has_bom && d.raw_content == expected)
        }
        DetectedEncoding::Gb18030 => {
            decode_text_buffer(bytes, rel_path, RequestedEncoding::Gb18030, true)
                .is_ok_and(|d| d.raw_content == expected)
        }
    };
    if !ok {
        return Err(format!(
            "{rel_path}: encoded write-back failed lossless round-trip verification"
        ));
    }
    Ok(())
}

/// Splices planned text spans directly into raw file bytes, preserving untouched EOLs and encoding.
/// Both offsets and replacement text are in the planner's once-normalized coordinates.
/// A remaining CR is data, even when an edit places it immediately before an LF.
pub(crate) fn apply_spans_lossless_bytes(
    raw_bytes: &[u8],
    raw_content: &str,
    normalized_original: &str,
    spans: &[MatchSpan],
    encoding: DetectedEncoding,
    has_bom: bool,
    rel_path: &str,
) -> Result<Vec<u8>, String> {
    let mut raw_spans = build_raw_text_spans(raw_content, normalized_original, spans);
    if raw_spans.is_empty() {
        return Ok(raw_bytes.to_vec());
    }
    if has_bom
        && let Some(first) = raw_spans.first_mut()
        && first.raw_start == 0
        && let Some(stripped) = first.rendered_replacement.strip_prefix('\u{FEFF}')
    {
        first.rendered_replacement = stripped.to_string();
    }

    let mut expected_final_text = String::with_capacity(raw_content.len());
    let mut raw_cursor = 0usize;
    let mut spans = raw_spans.iter_mut().peekable();
    while let Some(span) = spans.next() {
        expected_final_text.push_str(&raw_content[raw_cursor..span.raw_start]);
        // Where a literal CR meets a bare LF, encode the LF as CRLF inside the edit.
        // This preserves the literal CR through the next CRLF normalization pass.
        if expected_final_text.ends_with('\r') && span.rendered_replacement.starts_with('\n') {
            span.rendered_replacement.insert(0, '\r');
        }
        expected_final_text.push_str(&span.rendered_replacement);
        raw_cursor = span.raw_end;
        // Only inspect untouched text. An adjacent edit may remove or replace the LF.
        let next_start = spans
            .peek()
            .map_or(raw_content.len(), |next| next.raw_start);
        if expected_final_text.ends_with('\r')
            && raw_content[raw_cursor..next_start].starts_with('\n')
        {
            span.rendered_replacement.push('\r');
            expected_final_text.push('\r');
        }
    }
    expected_final_text.push_str(&raw_content[raw_cursor..]);

    let bytes = match splice_raw_bytes_lossless(
        raw_bytes,
        raw_content,
        &raw_spans,
        encoding,
        has_bom,
        rel_path,
    )? {
        Some(spliced) => spliced,
        None => encode_text_buffer_strict(&expected_final_text, encoding, has_bom, rel_path)
            .map_err(|err| format!("{rel_path}: {err}"))?,
    };

    verify_roundtrip(&bytes, &expected_final_text, encoding, has_bom, rel_path)?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eol_bitset_preserves_mixed_line_endings_on_narrowed_context_hunk() {
        let raw = "line1\r\nline2\nold_val\r\nline4\nline5\r\n";
        let norm = raw.replace("\r\n", "\n");
        // Context hunk spans lines 1..5 with mixed CRLF and LF.
        let spans = vec![MatchSpan {
            start: 0,
            end: norm.len(),
            replacement: "line1\nline2\nnew_val\nline4\nline5\n".to_string(),
            hunk_index: 0,
        }];
        let out = apply_spans_lossless_bytes(
            raw.as_bytes(),
            raw,
            &norm,
            &spans,
            DetectedEncoding::Utf8,
            false,
            "mixed.txt",
        )
        .expect("splice mixed eol");
        assert_eq!(
            String::from_utf8(out).expect("utf8"),
            "line1\r\nline2\nnew_val\r\nline4\nline5\r\n"
        );
    }

    #[test]
    fn adjacent_spans_use_only_the_final_neighbors_of_a_literal_cr() {
        let raw = "a\rX\nb";
        let encoding = DetectedEncoding::Utf16Be;
        let encode = |text| encode_text_buffer_strict(text, encoding, true, "edge.txt").unwrap();
        for (replacement, expected) in [("", "a\rb"), ("\nY", "a\r\r\nYb")] {
            let spans = [
                MatchSpan {
                    start: 2,
                    end: 3,
                    replacement: String::new(),
                    hunk_index: 0,
                },
                MatchSpan {
                    start: 3,
                    end: 4,
                    replacement: replacement.into(),
                    hunk_index: 1,
                },
            ];
            let edited = apply_spans_lossless_bytes(
                &encode(raw),
                raw,
                raw,
                &spans,
                encoding,
                true,
                "edge.txt",
            )
            .unwrap();
            assert_eq!(edited, encode(expected));
        }
    }

    #[test]
    fn gb18030_lossless_byte_splice_preserves_untouched_euro_byte() {
        // 0x80 decodes to U+20AC (€) in WHATWG GB18030, whereas encoding U+20AC yields [0xA2, 0xE3].
        // Editing line 2 must preserve untouched byte 0x80 on line 1 identically.
        let mut raw_bytes = vec![0x80, b'\r', b'\n'];
        raw_bytes.extend_from_slice(&[0xD6, 0xD0, b'\n']); // "中\n"
        let decoded =
            decode_text_buffer(&raw_bytes, "legacy.txt", RequestedEncoding::Gb18030, true)
                .expect("decode gb18030");
        assert_eq!(decoded.raw_content, "€\r\n中\n");
        let norm = decoded.raw_content.replace("\r\n", "\n");
        let mid_start = norm.find('中').expect("find CJK");
        let spans = vec![MatchSpan {
            start: mid_start,
            end: mid_start + '中'.len_utf8(),
            replacement: "文".to_string(),
            hunk_index: 0,
        }];
        let out = apply_spans_lossless_bytes(
            &raw_bytes,
            &decoded.raw_content,
            &norm,
            &spans,
            DetectedEncoding::Gb18030,
            false,
            "legacy.txt",
        )
        .expect("lossless gb18030 splice");
        assert_eq!(out, vec![0x80, b'\r', b'\n', 0xCE, 0xC4, b'\n']);
    }

    #[test]
    fn multiline_edit_preserves_original_gb18030_bytes_between_changed_lines() {
        // GB18030 decodes the single byte 0x80 as €, but re-encoding € produces two bytes.
        let raw = b"old\r\n\x80\nold";
        let norm = "old\n€\nold";
        let span = MatchSpan {
            start: 0,
            end: norm.len(),
            replacement: "new\n€\nnew".to_string(),
            hunk_index: 0,
        };
        let edited = apply_spans_lossless_bytes(
            raw,
            "old\r\n€\nold",
            norm,
            &[span],
            DetectedEncoding::Gb18030,
            false,
            "legacy.txt",
        )
        .expect("edit GB18030 context");
        assert_eq!(edited, b"new\r\n\x80\nnew");
    }

    #[test]
    fn bomless_utf16le_splice_preserves_no_bom_and_roundtrips() {
        let raw_text = "alpha\r\nbeta\ngamma\r\n";
        let raw_bytes: Vec<u8> = raw_text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let norm = raw_text.replace("\r\n", "\n");
        let beta_start = norm.find("beta").expect("beta");
        let spans = vec![MatchSpan {
            start: beta_start,
            end: beta_start + 4,
            replacement: "BETA_2".to_string(),
            hunk_index: 0,
        }];
        let out = apply_spans_lossless_bytes(
            &raw_bytes,
            raw_text,
            &norm,
            &spans,
            DetectedEncoding::Utf16Le,
            false,
            "utf16.txt",
        )
        .expect("utf16le splice");
        let expected: Vec<u8> = "alpha\r\nBETA_2\ngamma\r\n"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(out, expected);
    }
}
