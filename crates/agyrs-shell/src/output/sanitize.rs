//! Presentation-layer output hygiene: bare-CR progress-bar collapsing and
//! UTF-16-aware binary/NUL stream detection for `strip_ansi: true` previews.
//!
//! Raw channel storage (`memory_head`, `TailRing`, disk spill) is never mutated,
//! so callers requesting `strip_ansi: false` always observe exact lossless bytes.

use crate::output::encoding::{StreamEncoding, starts_with_utf8_bom, starts_with_utf16_bom};
use encoding_rs::GB18030;
use std::borrow::Cow;

pub(crate) const BINARY_PROBE_BYTES: usize = 8 * 1024;
const TEXT_BINARY_PROBE_BYTES: usize = 16 * 1024;
const MIN_BINARY_CONTROL_BYTES: usize = 16;
const MIN_BINARY_CONTROL_PERCENT: usize = 20;

/// Summary returned when raw or decoded output looks like a binary stream rather than text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BinaryStreamReport {
    pub nul_count: usize,
    pub control_count: usize,
    pub utf16_bom_hint: bool,
}

/// Returns `true` when `text` contains at least one bare carriage return (`\r` not followed by `\n`).
pub fn has_bare_cr(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while let Some(rel) = memchr::memchr(b'\r', &bytes[i..]) {
        let idx = i + rel;
        if bytes.get(idx + 1) != Some(&b'\n') {
            return true;
        }
        i = idx + 2;
    }
    false
}

/// Collapses terminal carriage-return progress overwrites (`frame1\rframe2\rframe3\n`) into
/// the final visible frame per line while leaving normal LF and CRLF output untouched with
/// zero allocations.
pub fn collapse_bare_cr(text: &str) -> Cow<'_, str> {
    if !has_bare_cr(text) {
        return Cow::Borrowed(text);
    }

    let mut out = String::with_capacity(text.len());
    let mut start = 0usize;
    let bytes = text.as_bytes();

    while start < bytes.len() {
        let (line_end, eol) = match bytes[start..].iter().position(|&b| b == b'\n') {
            Some(rel_nl) => {
                let nl_pos = start + rel_nl;
                if nl_pos > start && bytes[nl_pos - 1] == b'\r' {
                    (nl_pos - 1, "\r\n")
                } else {
                    (nl_pos, "\n")
                }
            }
            None => (bytes.len(), ""),
        };

        let body = &text[start..line_end];
        if !body.contains('\r') {
            out.push_str(body);
        } else {
            let mut chosen: Option<&str> = None;
            let mut last_non_empty: Option<&str> = None;
            for frame in body.split('\r') {
                if !frame.trim().is_empty() {
                    chosen = Some(frame);
                }
                if !frame.is_empty() {
                    last_non_empty = Some(frame);
                }
            }
            if let Some(frame) = chosen.or(last_non_empty) {
                out.push_str(frame);
            }
        }
        out.push_str(eol);
        start = line_end + eol.len();
    }

    Cow::Owned(out)
}

fn is_suspicious_control_byte(b: u8) -> bool {
    (b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r' | 0x1B | 0x07 | 0x08 | 0x0C)) || b == 0x7F
}

fn is_valid_utf8_prefix(sample: &[u8], truncated_sample: bool) -> bool {
    let body = if starts_with_utf8_bom(sample) {
        &sample[3..]
    } else {
        sample
    };
    match std::str::from_utf8(body) {
        Ok(_) => true,
        Err(err) => truncated_sample && err.error_len().is_none(),
    }
}

fn is_valid_gb18030_prefix(sample: &[u8], truncated_sample: bool) -> bool {
    // Trim up to 3 trailing bytes when the probe itself sliced a longer buffer so a split
    // multi-byte GB18030 sequence at byte 8192 is not misread as a decoding error.
    let end = if truncated_sample {
        sample.len().saturating_sub(3)
    } else {
        sample.len()
    };
    let (_, had_errors) = GB18030.decode_without_bom_handling(&sample[..end]);
    !had_errors
}

/// Inspects a bounded prefix of `raw` bytes to detect binary/NUL stream pollution without
/// misclassifying valid UTF-16LE (under `StreamEncoding::Utf16Le`), valid UTF-8 text with
/// isolated NUL delimiters (e.g. `find -print0`, `git status -z`), or normal ANSI output.
pub fn detect_binary_stream(raw: &[u8], encoding: StreamEncoding) -> Option<BinaryStreamReport> {
    let truncated_sample = raw.len() > BINARY_PROBE_BYTES;
    let sample = &raw[..raw.len().min(BINARY_PROBE_BYTES)];
    if sample.is_empty() {
        return None;
    }

    // Only explicit `StreamEncoding::Utf16Le` decodes UTF-16LE code units; `Auto` falls back
    // to UTF-8/GB18030 and would emit literal `\0` bytes for UTF-16LE BOM payloads.
    if encoding == StreamEncoding::Utf16Le {
        let payload = if starts_with_utf16_bom(sample) {
            &sample[2..]
        } else {
            sample
        };
        let nul_units = payload
            .as_chunks::<2>()
            .0
            .iter()
            .filter(|&&pair| pair == [0x00, 0x00])
            .count();
        return (nul_units > 0).then_some(BinaryStreamReport {
            nul_count: nul_units,
            control_count: 0,
            utf16_bom_hint: false,
        });
    }

    let utf16_bom_hint = encoding == StreamEncoding::Auto && starts_with_utf16_bom(sample);
    let mut nul_count = 0usize;
    let mut has_consecutive_nul = false;
    let mut prev_nul = false;
    let mut control_count = 0usize;
    for &b in sample {
        if b == 0x00 {
            nul_count += 1;
            if prev_nul {
                has_consecutive_nul = true;
            }
            prev_nul = true;
        } else {
            prev_nul = false;
            if is_suspicious_control_byte(b) {
                control_count += 1;
            }
        }
    }

    let dense_controls = control_count >= MIN_BINARY_CONTROL_BYTES
        && control_count.saturating_mul(100)
            >= sample.len().saturating_mul(MIN_BINARY_CONTROL_PERCENT);
    if has_consecutive_nul || dense_controls || (nul_count > 0 && control_count > 0) {
        return Some(BinaryStreamReport {
            nul_count,
            control_count,
            utf16_bom_hint,
        });
    }

    if nul_count > 0 {
        let valid_text = if utf16_bom_hint {
            false
        } else {
            match encoding {
                StreamEncoding::Auto => {
                    is_valid_utf8_prefix(sample, truncated_sample)
                        || is_valid_gb18030_prefix(sample, truncated_sample)
                }
                StreamEncoding::Gb18030 => is_valid_gb18030_prefix(sample, truncated_sample),
                StreamEncoding::Utf16Le => unreachable!(),
            }
        };
        if !valid_text {
            return Some(BinaryStreamReport {
                nul_count,
                control_count,
                utf16_bom_hint,
            });
        }
    }

    None
}

/// Inspects an already-decoded preview/window string (bounded to 16 KiB) to catch binary/NUL
/// pollution appearing after an initial clean text prefix.
pub fn detect_binary_decoded_text(text: &str) -> Option<BinaryStreamReport> {
    if text.is_empty() {
        return None;
    }
    let mut end = text.len().min(TEXT_BINARY_PROBE_BYTES);
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let sample = &text[..end];
    if sample.is_empty() {
        return None;
    }

    let mut nul_count = 0usize;
    let mut has_consecutive_nul = false;
    let mut prev_nul = false;
    let mut replacement_count = 0usize;
    let mut control_count = 0usize;

    for ch in sample.chars() {
        if ch == '\0' {
            nul_count += 1;
            if prev_nul {
                has_consecutive_nul = true;
            }
            prev_nul = true;
        } else {
            prev_nul = false;
            if ch == '\u{FFFD}' {
                replacement_count += 1;
            } else if ch.is_ascii() && is_suspicious_control_byte(ch as u8) {
                control_count += 1;
            }
        }
    }

    let dense_controls = control_count >= MIN_BINARY_CONTROL_BYTES
        && control_count.saturating_mul(100)
            >= sample.len().saturating_mul(MIN_BINARY_CONTROL_PERCENT);
    if has_consecutive_nul
        || dense_controls
        || (nul_count > 0 && (replacement_count > 0 || control_count > 0))
    {
        Some(BinaryStreamReport {
            nul_count,
            control_count,
            utf16_bom_hint: false,
        })
    } else {
        None
    }
}

/// Formats a compact single-line placeholder describing an omitted binary output stream.
pub fn format_binary_placeholder(total_bytes: u64, report: BinaryStreamReport) -> String {
    if report.utf16_bom_hint {
        return format!(
            "[binary output omitted: {total_bytes} bytes, detected UTF-16LE BOM under auto encoding ({} NUL byte(s)); raw stream retained — pass output_encoding: \"utf-16le\", inspect with strip_ansi: false, or redirect to a file]",
            report.nul_count
        );
    }
    if report.nul_count > 0 {
        format!(
            "[binary output omitted: {total_bytes} bytes, detected {} NUL byte(s) in preview; raw stream retained — inspect with strip_ansi: false or redirect to a file]",
            report.nul_count
        )
    } else {
        format!(
            "[binary output omitted: {total_bytes} bytes, high control-byte density ({} bytes in preview); raw stream retained — inspect with strip_ansi: false or redirect to a file]",
            report.control_count
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collapse_bare_cr_zero_alloc_on_lf_and_crlf() {
        let lf = "line1\nline2\n";
        assert!(matches!(collapse_bare_cr(lf), Cow::Borrowed(s) if s == lf));
        let crlf = "line1\r\nline2\r\n";
        assert!(matches!(collapse_bare_cr(crlf), Cow::Borrowed(s) if s == crlf));
    }

    #[test]
    fn collapse_bare_cr_keeps_final_visible_frame_per_line() {
        let raw = "Downloading 10%\rDownloading 50%\rDownloading 100%\nNext line\r\n";
        assert_eq!(collapse_bare_cr(raw), "Downloading 100%\nNext line\r\n");

        let trailing_cr = "step 1\rstep 2\r";
        assert_eq!(collapse_bare_cr(trailing_cr), "step 2");

        let cleared_then_done = "spin /\r   \rDone!\r\n";
        assert_eq!(collapse_bare_cr(cleared_then_done), "Done!\r\n");
    }

    #[test]
    fn detect_binary_stream_catches_real_binary_and_utf16_auto_while_sparing_text_and_print0() {
        assert!(
            detect_binary_stream(b"hello\x1b[31mred\x1b[0m\x07\n", StreamEncoding::Auto).is_none()
        );

        // Valid UTF-8 containing an isolated NUL (e.g. `cat` test payload or `find -print0`)
        // must pass through intact rather than being discarded as binary.
        let utf8_isolated_nul = "中文测试\r\n'\"$x\0END".as_bytes();
        assert!(detect_binary_stream(utf8_isolated_nul, StreamEncoding::Auto).is_none());
        let print0 = b"src/main.rs\0src/lib.rs\0Cargo.toml\0";
        assert!(detect_binary_stream(print0, StreamEncoding::Auto).is_none());

        // Explicit UTF-16LE text never false-positives; UTF-16LE containing U+0000 does trigger.
        let utf16_ok = [0xFF, 0xFE, b'A', 0x00, b'\n', 0x00];
        assert!(detect_binary_stream(&utf16_ok, StreamEncoding::Utf16Le).is_none());
        assert!(detect_binary_stream(&utf16_ok[2..], StreamEncoding::Utf16Le).is_none());
        let utf16_nul = [0xFF, 0xFE, b'A', 0x00, 0x00, 0x00];
        let rep_u16 = detect_binary_stream(&utf16_nul, StreamEncoding::Utf16Le).expect("utf16 nul");
        assert_eq!(rep_u16.nul_count, 1);

        // UTF-16LE BOM under `Auto` MUST be caught and hint `output_encoding: "utf-16le"`
        // because `Auto` does not decode UTF-16LE and would leak literal NUL bytes.
        let rep_auto_u16 =
            detect_binary_stream(&utf16_ok, StreamEncoding::Auto).expect("auto utf16 bom");
        assert!(rep_auto_u16.utf16_bom_hint);
        let hint_msg = format_binary_placeholder(utf16_ok.len() as u64, rep_auto_u16);
        assert!(hint_msg.contains("utf-16le"), "{hint_msg}");

        // PNG-like binary stream triggers.
        let bin = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
        let rep = detect_binary_stream(bin, StreamEncoding::Auto).expect("binary nul");
        assert_eq!(rep.nul_count, 3);
        let msg = format_binary_placeholder(4096, rep);
        assert!(msg.contains("4096 bytes"));
        assert!(msg.contains("strip_ansi: false"));

        // Decoded binary text (e.g. appearing after a clean 8 KiB prefix) is caught too.
        assert!(detect_binary_decoded_text("中文测试\r\n'\"$x\0END").is_none());
        assert!(detect_binary_decoded_text("prefix\u{FFFD}\0binary").is_some());
        assert!(detect_binary_decoded_text("zero\0\0pad").is_some());
    }

    #[test]
    fn property_collapse_bare_cr_idempotent_non_expanding_and_zero_bare_cr() {
        const TOKENS: &[&str] = &[
            "ok", "10%", "100%", "中文", "   ", "\t", "\r", "\n", "\r\n", "frame", "", "done!",
        ];
        let mut seed: u64 = 0xC011_A95E_BA0E_0001;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };

        for case in 0..1_000 {
            let len = (next() % 28) as usize;
            let mut input = String::new();
            for _ in 0..len {
                input.push_str(TOKENS[(next() as usize) % TOKENS.len()]);
            }

            let collapsed = collapse_bare_cr(&input);
            if !has_bare_cr(&input) {
                assert!(
                    matches!(collapsed, Cow::Borrowed(_)),
                    "case={case}: non-bare-CR text must take zero-alloc Borrowed path"
                );
                assert_eq!(collapsed.as_ref(), input.as_str());
            } else {
                assert!(
                    !has_bare_cr(collapsed.as_ref()),
                    "case={case}: output still contains bare CR: input={input:?} out={collapsed:?}"
                );
            }
            assert!(
                collapsed.len() <= input.len(),
                "case={case}: collapse must never expand byte length"
            );
            let twice = collapse_bare_cr(collapsed.as_ref());
            assert!(
                matches!(twice, Cow::Borrowed(_)) && twice.as_ref() == collapsed.as_ref(),
                "case={case}: collapse_bare_cr must be strictly idempotent"
            );
        }
    }

    #[test]
    fn property_binary_detection_spares_valid_text_and_catches_nul_across_encodings() {
        const CHUNKS: &[&str] = &[
            "hello world\n",
            "编译通过 100%\r\n",
            "\x1b[32mPASS\x1b[0m\t0.12s\n",
            "status\x07\x08\x0c\n",
            "JSON: {\"ok\":true}\n",
        ];
        let mut seed: u64 = 0xB1A0_5AFE_0000_0042;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };

        for case in 0..200 {
            let mut text = String::new();
            for _ in 0..((next() % 10) + 1) {
                text.push_str(CHUNKS[(next() as usize) % CHUNKS.len()]);
            }
            // Valid UTF-8 text never false-positives.
            assert!(
                detect_binary_stream(text.as_bytes(), StreamEncoding::Auto).is_none(),
                "case={case}: valid UTF-8 false positive"
            );

            // Valid GB18030 text never false-positives.
            let (gb, _, _) = GB18030.encode(&text);
            assert!(
                detect_binary_stream(&gb, StreamEncoding::Gb18030).is_none(),
                "case={case}: valid GB18030 false positive"
            );

            // Valid UTF-16LE (under StreamEncoding::Utf16Le) never false-positives.
            let mut u16_bom = vec![0xFF, 0xFE];
            for unit in text.encode_utf16() {
                u16_bom.extend_from_slice(&unit.to_le_bytes());
            }
            assert!(
                detect_binary_stream(&u16_bom, StreamEncoding::Utf16Le).is_none(),
                "case={case}: valid UTF-16LE+BOM false positive"
            );
            assert!(
                detect_binary_stream(&u16_bom[2..], StreamEncoding::Utf16Le).is_none(),
                "case={case}: valid UTF-16LE false positive"
            );

            // Injecting a binary NUL run (`\x00\x00`) is always caught.
            let mut with_nul_run = text.as_bytes().to_vec();
            let pos = (next() as usize) % (with_nul_run.len().min(4096) + 1);
            with_nul_run.splice(pos..pos, [0x00, 0x00]);
            assert!(
                detect_binary_stream(&with_nul_run, StreamEncoding::Auto).is_some(),
                "case={case}: injected binary NUL run must be detected"
            );
        }
    }
}
