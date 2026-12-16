//! Process output decoding: UTF-8 fast path, Windows ANSI code page fallback,
//! BOM-aware UTF-16, GB18030 and character-boundary helpers.

use super::sanitize::detect_binary_fragment;
use crate::shared::settings::configured_output_encoding;
use agyrs_core::encoding::{Utf16BomKind, binary_magic_prefixes, detect_utf16_bom};
use encoding_rs::{Encoding, GB18030, UTF_8, UTF_16BE, UTF_16LE};
use serde::{Deserialize, Serialize};
use std::fmt;

/// Output decoding mode selected when a command starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StreamEncoding {
    #[default]
    Auto,
    #[serde(rename = "utf-16le")]
    Utf16Le,
    /// Resolved from an auto stream's BOM only. Never accepted as a wire option.
    #[serde(skip)]
    Utf16Be,
    Gb18030,
}

impl StreamEncoding {
    pub(super) fn resolve_bom(self, prefix: &[u8]) -> Self {
        if self != Self::Auto {
            return self;
        }
        match detect_utf16_bom(prefix) {
            Some(Utf16BomKind::Le) => Self::Utf16Le,
            Some(Utf16BomKind::Be) => Self::Utf16Be,
            None => self,
        }
    }

    pub(crate) const fn is_utf16(self) -> bool {
        matches!(self, Self::Utf16Le | Self::Utf16Be)
    }

    /// Index of the high byte within a UTF-16 code unit.
    pub(super) fn high_byte(self) -> usize {
        usize::from(self == Self::Utf16Le)
    }

    /// Auto still tries UTF-8 first. This decoder is only used for invalid input.
    pub(crate) fn fallback_encoding(self) -> &'static Encoding {
        match self {
            Self::Auto => legacy_fallback_encoding(),
            Self::Gb18030 => GB18030,
            Self::Utf16Le => UTF_16LE,
            Self::Utf16Be => UTF_16BE,
        }
    }

    pub(crate) fn has_utf16_bom(self, bytes: &[u8]) -> bool {
        match self {
            Self::Utf16Le => bytes.starts_with(&[0xff, 0xfe]),
            Self::Utf16Be => bytes.starts_with(&[0xfe, 0xff]),
            _ => false,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Utf16Le => "utf-16le",
            Self::Utf16Be => "utf-16be",
            Self::Gb18030 => "gb18030",
        }
    }
}

impl fmt::Display for StreamEncoding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Map a Windows ANSI or OEM code page number to a WHATWG canonical encoding label.
pub fn windows_fallback_encoding(code_page: u32) -> &'static str {
    match code_page {
        65001 => "utf-8",
        936 | 54936 => "gb18030",
        950 => "big5",
        932 => "shift_jis",
        949 => "euc-kr",
        874 => "windows-874",
        866 => "ibm866",
        // Common legacy console OEM code pages mapped to their closest WHATWG decoders.
        437 | 850 | 858 => "windows-1252",
        852 => "windows-1250",
        855 => "windows-1251",
        857 => "windows-1254",
        862 => "windows-1255",
        864 => "windows-1256",
        869 => "windows-1253",
        1250 => "windows-1250",
        1251 => "windows-1251",
        1252 => "windows-1252",
        1253 => "windows-1253",
        1254 => "windows-1254",
        1255 => "windows-1255",
        1256 => "windows-1256",
        1257 => "windows-1257",
        1258 => "windows-1258",
        20866 => "koi8-r",
        21866 => "koi8-u",
        28592 => "iso-8859-2",
        28595 => "iso-8859-5",
        28597 => "iso-8859-7",
        28598 => "iso-8859-8",
        28605 => "iso-8859-15",
        _ => "utf-8",
    }
}

/// Resolve the active legacy fallback decoder from an explicit override string and Windows code page.
#[cfg(test)]
pub fn resolve_fallback_encoding(configured: &str, code_page: u32) -> &'static Encoding {
    resolve_fallback_encoding_with_oem(configured, code_page, 65001)
}

/// Resolve the active legacy fallback decoder from an explicit override string plus the
/// active Windows console output code page (`GetConsoleOutputCP`), ANSI (`GetACP`), and
/// OEM (`GetOEMCP`) code pages.
///
/// When `console_output_cp` is non-zero and not UTF-8 (`65001`), it takes precedence over
/// `ansi_code_page` and `oem_code_page` (after any explicit `configured` override). Detached
/// processes without a console pass `console_output_cp == 0` and fall back to ANSI/OEM.
pub fn resolve_fallback_encoding_with_console(
    configured: &str,
    console_output_cp: u32,
    ansi_code_page: u32,
    oem_code_page: u32,
    chinese_locale_cp: impl FnOnce() -> Option<u32>,
) -> &'static Encoding {
    let trimmed = configured.trim();
    if !trimmed.is_empty()
        && let Some(enc) = Encoding::for_label(trimmed.as_bytes())
        && enc != encoding_rs::REPLACEMENT
    {
        return enc;
    }
    if console_output_cp != 0 && console_output_cp != 65001 {
        let console = Encoding::for_label(windows_fallback_encoding(console_output_cp).as_bytes())
            .unwrap_or(UTF_8);
        if console != UTF_8 {
            return console;
        }
    }
    let ansi =
        Encoding::for_label(windows_fallback_encoding(ansi_code_page).as_bytes()).unwrap_or(UTF_8);
    if ansi != UTF_8 {
        return ansi;
    }
    if ansi_code_page == 65001 && oem_code_page != 65001 {
        return Encoding::for_label(windows_fallback_encoding(oem_code_page).as_bytes())
            .unwrap_or(UTF_8);
    }
    // UTF-8 Beta can replace both legacy code pages with 65001. Use the system
    // locale, independent of the shell's LANG and of any bytes seen so far.
    if ansi_code_page == 65001
        && oem_code_page == 65001
        && matches!(console_output_cp, 0 | 65001)
        && let Some(cp) = chinese_locale_cp()
    {
        return Encoding::for_label(windows_fallback_encoding(cp).as_bytes()).unwrap_or(UTF_8);
    }
    UTF_8
}

/// Resolve the active legacy fallback decoder from an explicit override string plus both
/// Windows ANSI (`GetACP`) and OEM (`GetOEMCP`) code pages.
///
/// When `ansi_code_page` is UTF-8 (`65001`, e.g. Windows Beta UTF-8 mode) while `oem_code_page`
/// is still a legacy console code page, non-UTF-8 bytes fall back to the OEM decoder instead of
/// emitting U+FFFD replacement noise.
#[cfg(test)]
pub fn resolve_fallback_encoding_with_oem(
    configured: &str,
    ansi_code_page: u32,
    oem_code_page: u32,
) -> &'static Encoding {
    resolve_fallback_encoding_with_console(configured, 0, ansi_code_page, oem_code_page, || None)
}

/// Resolve the effective legacy fallback encoding for the current process.
pub fn legacy_fallback_encoding() -> &'static Encoding {
    let configured = configured_output_encoding();
    let cps = crate::win32::system_code_pages();
    resolve_fallback_encoding_with_console(
        &configured,
        cps.console_output,
        cps.ansi,
        cps.oem,
        crate::win32::chinese_system_locale_code_page,
    )
}

/// Canonical lowercase name of the process's active legacy fallback encoding.
pub fn legacy_fallback_encoding_name() -> String {
    legacy_fallback_encoding().name().to_ascii_lowercase()
}

pub fn is_gb_encoding(enc: &'static Encoding) -> bool {
    enc == GB18030 || enc == encoding_rs::GBK
}

pub fn is_single_byte_encoding(enc: &'static Encoding) -> bool {
    let name = enc.name();
    name.starts_with("windows-")
        || name.starts_with("ISO-8859-")
        || name.starts_with("IBM")
        || name.starts_with("KOI8-")
        || name == "macintosh"
        || name == "x-mac-cyrillic"
}

// Only a multibyte lead followed by a printable ASCII trail can hide the
// start of an ASCII marker. Two or four magic bytes can be ordinary GB text.
fn ascii_trail_signatures() -> impl Iterator<Item = &'static [u8]> {
    binary_magic_prefixes().filter(|magic| {
        magic.len() > 4 && gb_char_width(magic, 0) == 2 && magic[1].is_ascii_graphic()
    })
}

/// Hold a partial signature at a line start, including any embedded newlines.
/// Bytes before it can be emitted immediately, even in the same write.
pub(super) fn auto_prefix_end(bytes: &[u8], anchored: bool) -> usize {
    for magic in ascii_trail_signatures() {
        let earliest = bytes.len().saturating_sub(magic.len() - 1);
        for start in earliest..bytes.len() {
            let line_start = if start == 0 {
                anchored
            } else {
                bytes[start - 1] == b'\n'
            };
            if line_start && magic.starts_with(&bytes[start..]) {
                return start;
            }
        }
    }
    bytes.len()
}

/// Look past a newline only for a fixed signature anchored on this line.
pub(super) fn auto_line_fallback(
    source: &[u8],
    line_len: usize,
    fallback: &'static Encoding,
) -> &'static Encoding {
    let line = &source[..line_len];
    if fallback == UTF_8 || is_single_byte_encoding(fallback) || line.is_ascii() {
        return fallback;
    }
    if ascii_trail_signatures().any(|magic| source.starts_with(magic))
        || detect_binary_fragment(line, StreamEncoding::Auto).is_some()
    {
        UTF_8
    } else {
        fallback
    }
}

pub fn starts_with_utf8_bom(bytes: &[u8]) -> bool {
    bytes.len() >= 3 && bytes[0] == 0xEF && bytes[1] == 0xBB && bytes[2] == 0xBF
}

/// Exclude a partial final code unit or high surrogate from a live UTF-16 window.
pub fn complete_utf16_end(bytes: &[u8], encoding: StreamEncoding) -> usize {
    let even = bytes.len() - (bytes.len() % 2);
    if even >= 2 && (0xD8..=0xDB).contains(&bytes[even - 2 + encoding.high_byte()]) {
        even - 2
    } else {
        even
    }
}

/// Strip only a matching signature at the start of the stream.
pub fn decode_utf16(bytes: &[u8], encoding: StreamEncoding, is_stream_start: bool) -> String {
    decode_bytes_with_fallback(
        bytes,
        encoding,
        is_stream_start,
        encoding.fallback_encoding(),
    )
}

/// Byte width of the GB18030 character at `bytes[i]`.
/// Returns `0` when the sequence is still incomplete at the end of `bytes`.
/// An invalid lead byte resynchronizes at the next byte (`1`).
pub fn gb_char_width(bytes: &[u8], i: usize) -> usize {
    if i >= bytes.len() {
        return 0;
    }
    let first = bytes[i];
    if !(0x81..=0xFE).contains(&first) {
        return 1;
    }
    if i + 1 >= bytes.len() {
        return 0;
    }
    let second = bytes[i + 1];
    if ((0x40..=0xFE).contains(&second) && second != 0x7F) || second == 0xFF {
        return 2;
    }
    if !(0x30..=0x39).contains(&second) {
        return 1;
    }
    if i + 2 >= bytes.len() {
        return 0;
    }
    if !(0x81..=0xFE).contains(&bytes[i + 2]) {
        return 1;
    }
    if i + 3 >= bytes.len() {
        return 0;
    }
    if (0x30..=0x39).contains(&bytes[i + 3]) {
        4
    } else {
        1
    }
}

/// Byte length of `bytes` excluding any trailing incomplete multi-byte UTF-8 sequence.
pub fn complete_utf8_end(bytes: &[u8]) -> usize {
    for trim in 1..=bytes.len().min(3) {
        let tail = &bytes[bytes.len() - trim..];
        if std::str::from_utf8(tail).is_err_and(|e| e.valid_up_to() == 0 && e.error_len().is_none())
        {
            return bytes.len() - trim;
        }
    }
    bytes.len()
}

/// Check whether any `\n`-delimited line in `bytes` is strictly valid UTF-8 with multi-byte chars.
pub fn has_valid_multibyte_utf8_line(bytes: &[u8]) -> bool {
    bytes
        .split(|&b| b == b'\n')
        .any(|line| !line.is_ascii() && std::str::from_utf8(line).is_ok())
}

/// Decode a GB18030 page, holding back incomplete trailing sequences when `at_eof` is false.
pub fn decode_gb_page(bytes: &[u8], at_eof: bool) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    if at_eof {
        return GB18030.decode_without_bom_handling(bytes).0.into_owned();
    }
    decode_complete_fragment(GB18030, bytes)
}

/// Decode a complete fragment with a fresh streaming decoder so a trailing partial
/// sequence is not flushed into a spurious replacement character.
pub fn decode_complete_fragment(enc: &'static Encoding, bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    let mut decoder = enc.new_decoder_without_bom_handling();
    let cap = decoder
        .max_utf8_buffer_length(bytes.len())
        .unwrap_or(bytes.len().saturating_mul(4));
    let mut out = String::with_capacity(cap);
    let _ = decoder.decode_to_string(bytes, &mut out, false);
    // Feed a newline sentinel and flush so any complete pending state emits cleanly,
    // then trim the sentinel if it was appended.
    let mut tail = String::with_capacity(16);
    let _ = decoder.decode_to_string(b"\n", &mut tail, true);
    if let Some(stripped) = tail.strip_suffix('\n') {
        out.push_str(stripped);
    } else {
        out.push_str(&tail);
    }
    out
}

pub fn decode_legacy_fragment_with(
    bytes: &[u8],
    is_stream_start: bool,
    fallback: &'static Encoding,
) -> String {
    let slice = if is_stream_start && starts_with_utf8_bom(bytes) {
        &bytes[3..]
    } else {
        bytes
    };
    if fallback == UTF_8 {
        return String::from_utf8_lossy(slice).into_owned();
    }
    decode_complete_fragment(fallback, slice)
}

/// Decode raw process output bytes using the configured `StreamEncoding` and the active process fallback.
pub fn decode_bytes(bytes: &[u8], encoding: StreamEncoding, is_stream_start: bool) -> String {
    decode_bytes_with_fallback(
        bytes,
        encoding,
        is_stream_start,
        encoding.fallback_encoding(),
    )
}

/// Decode raw process output bytes with an explicit legacy fallback encoding (used in tests and window reads).
pub fn decode_bytes_with_fallback(
    bytes: &[u8],
    encoding: StreamEncoding,
    is_stream_start: bool,
    fallback: &'static Encoding,
) -> String {
    decode_bytes_with_loss(bytes, encoding, is_stream_start, fallback).0
}

/// Report decoder substitutions separately from genuine U+FFFD characters.
pub(crate) fn decode_bytes_with_loss(
    bytes: &[u8],
    encoding: StreamEncoding,
    is_stream_start: bool,
    fallback: &'static Encoding,
) -> (String, bool) {
    if bytes.is_empty() {
        return (String::new(), false);
    }
    let encoding = if is_stream_start {
        encoding.resolve_bom(bytes)
    } else {
        encoding
    };
    match encoding {
        StreamEncoding::Utf16Le | StreamEncoding::Utf16Be | StreamEncoding::Gb18030 => {
            let bytes = if is_stream_start && encoding.has_utf16_bom(bytes) {
                &bytes[2..]
            } else {
                bytes
            };
            let (text, had_errors) = encoding
                .fallback_encoding()
                .decode_without_bom_handling(bytes);
            (text.into_owned(), had_errors)
        }
        StreamEncoding::Auto => {
            let bytes = if is_stream_start && starts_with_utf8_bom(bytes) {
                &bytes[3..]
            } else {
                bytes
            };
            decode_auto_lines_with_loss(bytes, bytes.len(), fallback)
        }
    }
}

/// Only emit bytes through `end`. A window may supply additional lookahead to
/// identify a header split across lines at the page boundary.
pub(super) fn decode_auto_lines(source: &[u8], end: usize, fallback: &'static Encoding) -> String {
    decode_auto_lines_with_loss(source, end, fallback).0
}

fn decode_auto_lines_with_loss(
    source: &[u8],
    end: usize,
    fallback: &'static Encoding,
) -> (String, bool) {
    let bytes = &source[..end];
    // Fast path: strictly valid UTF-8.
    if let Ok(s) = std::str::from_utf8(bytes) {
        return (s.to_string(), false);
    }
    if fallback == UTF_8 {
        return (String::from_utf8_lossy(bytes).into_owned(), true);
    }
    if !bytes.contains(&b'\n') {
        let (text, had_errors) =
            auto_line_fallback(source, end, fallback).decode_without_bom_handling(bytes);
        return (text.into_owned(), had_errors);
    }
    let mut start = 0;
    let lines = bytes.split_inclusive(|&b| b == b'\n').map(move |line| {
        let decoder = auto_line_fallback(&source[start..], line.len(), fallback);
        start += line.len();
        (line, decoder)
    });
    // Preserve the single-pass legacy decoder when every line uses it.
    if !has_valid_multibyte_utf8_line(bytes) && lines.clone().all(|(_, decoder)| decoder != UTF_8) {
        let (decoded, had_errors) = fallback.decode_without_bom_handling(bytes);
        if !had_errors {
            return (decoded.into_owned(), false);
        }
    }
    let mut had_errors = false;
    let mut out = String::with_capacity(bytes.len());
    for (line, decoder) in lines {
        if let Ok(s) = std::str::from_utf8(line) {
            out.push_str(s);
        } else {
            let (text, replaced) = decoder.decode_without_bom_handling(line);
            had_errors |= replaced;
            out.push_str(&text);
        }
    }
    (out, had_errors)
}

fn advance_gb_chars(raw: &[u8], text: &str) -> usize {
    let mut offset = 0usize;
    for _ in text.chars() {
        if offset >= raw.len() {
            break;
        }
        let w = gb_char_width(raw, offset);
        offset += if w == 0 { 1 } else { w };
    }
    offset.min(raw.len())
}

/// Map a UTF-8 byte length in `text` back to raw source bytes for non-GB multi-byte encodings
/// (e.g. Shift_JIS, Big5, EUC-KR) via streaming decode when `bytes` decodes cleanly to `text`.
fn fallback_byte_count(
    bytes: &[u8],
    text: &str,
    wanted_utf8_len: usize,
    fallback: &'static Encoding,
) -> Option<usize> {
    let (decoded, had_errors) = fallback.decode_without_bom_handling(bytes);
    if had_errors || decoded != text {
        return None;
    }
    let mut decoder = fallback.new_decoder_without_bom_handling();
    let mut out = [0u8; 16];
    let mut produced = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        let (_, _, written, _) = decoder.decode_to_utf8(&[b], &mut out, false);
        produced += written;
        if produced >= wanted_utf8_len {
            return Some(i + 1);
        }
    }
    Some(bytes.len())
}

pub fn bytes_through_text_with_fallback(
    raw: &[u8],
    text: &str,
    text_end: usize,
    is_stream_start: bool,
    encoding: StreamEncoding,
    fallback: &'static Encoding,
) -> usize {
    if text_end == 0 {
        return 0;
    }
    if text_end >= text.len() {
        return raw.len();
    }
    // Snap forward to a char boundary if needed.
    let mut end = text_end;
    while end < text.len() && !text.is_char_boundary(end) {
        end += 1;
    }
    let encoding = if is_stream_start {
        encoding.resolve_bom(raw)
    } else {
        encoding
    };
    match encoding {
        StreamEncoding::Utf16Le | StreamEncoding::Utf16Be => {
            let utf16_units: usize = text[..end].chars().map(char::len_utf16).sum();
            let bom = if is_stream_start && encoding.has_utf16_bom(raw) {
                2
            } else {
                0
            };
            (utf16_units * 2 + bom).min(raw.len())
        }
        StreamEncoding::Gb18030 => advance_gb_chars(raw, &text[..end]),
        StreamEncoding::Auto => {
            if is_stream_start && starts_with_utf8_bom(raw) {
                return 3 + bytes_through_text_with_fallback(
                    &raw[3..],
                    text,
                    end,
                    false,
                    encoding,
                    fallback,
                );
            }
            let gb_fallback = is_gb_encoding(fallback);
            let single_byte = is_single_byte_encoding(fallback);
            if fallback != UTF_8
                && !gb_fallback
                && !single_byte
                && std::str::from_utf8(raw).is_err()
                && let Some(count) = fallback_byte_count(raw, text, end, fallback)
            {
                return count;
            }
            let mut byte_start = 0usize;
            let mut text_start = 0usize;
            while let Some(rel_nl) = text[text_start..].find('\n') {
                let nl = text_start + rel_nl;
                if nl >= end {
                    break;
                }
                if let Some(raw_rel_nl) = raw[byte_start..].iter().position(|&b| b == b'\n') {
                    byte_start += raw_rel_nl + 1;
                    text_start = nl + 1;
                } else {
                    break;
                }
            }
            if text_start == end {
                return byte_start;
            }
            let next_text_nl = text[text_start..].find('\n').map(|r| text_start + r);
            let byte_end = match next_text_nl {
                Some(_) => raw[byte_start..]
                    .iter()
                    .position(|&b| b == b'\n')
                    .map_or(raw.len(), |r| byte_start + r),
                None => raw.len(),
            };
            let raw_line = &raw[byte_start..byte_end];
            let line = &text[text_start..next_text_nl.unwrap_or(text.len())];
            let wanted = end - text_start;
            if wanted >= line.len() {
                return byte_end;
            }
            if std::str::from_utf8(raw_line).is_ok_and(|s| s == line) {
                return byte_start + wanted;
            }
            if fallback != UTF_8 {
                if (single_byte || gb_fallback)
                    && decode_complete_fragment(fallback, raw_line) == line
                {
                    let mapped = if single_byte {
                        line[..wanted].chars().count()
                    } else {
                        advance_gb_chars(raw_line, &line[..wanted])
                    };
                    return (byte_start + mapped).min(byte_end);
                }
                if !single_byte
                    && !gb_fallback
                    && let Some(count) = fallback_byte_count(raw_line, line, wanted, fallback)
                {
                    return byte_start + count;
                }
            }
            // Lossy UTF-8 mapping via `utf8_chunks`: valid spans map 1:1, each invalid span emits one U+FFFD.
            let mut raw_pos = 0usize;
            let mut rem = wanted;
            for chunk in raw_line.utf8_chunks() {
                let valid_len = chunk.valid().len();
                if rem <= valid_len {
                    return byte_start + raw_pos + rem;
                }
                rem -= valid_len;
                raw_pos += valid_len;
                let invalid_len = chunk.invalid().len();
                if invalid_len > 0 {
                    const FFFD_LEN: usize = '\u{FFFD}'.len_utf8();
                    if rem < FFFD_LEN {
                        return byte_start + raw_pos;
                    }
                    rem -= FFFD_LEN;
                    raw_pos += invalid_len;
                    if rem == 0 {
                        return byte_start + raw_pos;
                    }
                }
            }
            byte_start + raw_pos.min(raw_line.len())
        }
    }
}

#[cfg(test)]
#[path = "encoding_tests.rs"]
mod tests;
