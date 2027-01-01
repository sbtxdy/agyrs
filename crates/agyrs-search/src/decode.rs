//! Mixed-encoding text decoding and binary detection for `batch_search` and AST analysis.

use agyrs_core::encoding::{
    DecodedText, RequestedEncoding, TextEncodingError, decode_text_buffer, detect_bomless_utf16,
    detect_utf16_bom, has_utf8_bom, is_likely_binary, is_likely_binary_text_buffer,
};
use agyrs_core::workspace::IndexedDecodeKind;
use std::borrow::Cow;
use std::io::{Cursor, Read};

pub(crate) fn read_after_stat(
    reader: impl Read,
    observed: usize,
    limit: usize,
) -> std::io::Result<Option<Vec<u8>>> {
    let mut bytes = Vec::with_capacity(observed.min(limit).saturating_add(1));
    // Metadata is only a preflight. Probe one extra byte on the same handle
    // so a growing file cannot yield either an unbounded read or a partial hit.
    reader
        .take((limit as u64).saturating_add(1))
        .read_to_end(&mut bytes)?;
    Ok((bytes.len() <= limit).then_some(bytes))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DecodeSkip {
    Encoding(String),
    Unreadable(String),
}

/// Preserve BOM precedence when handing a decoded search hit to read_slices.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SearchBom {
    None,
    Utf8,
    Utf16,
}

impl SearchBom {
    pub(crate) fn detect(bytes: &[u8]) -> Self {
        if detect_utf16_bom(bytes).is_some() {
            Self::Utf16
        } else if has_utf8_bom(bytes) {
            Self::Utf8
        } else {
            Self::None
        }
    }

    // Indexed text supports only auto and UTF-8 queries. Only a UTF-16
    // BOM can override either of them.
    pub(crate) fn indexed(kind: IndexedDecodeKind) -> Self {
        if kind == IndexedDecodeKind::Utf16Bom {
            Self::Utf16
        } else {
            Self::None
        }
    }

    pub(crate) fn effective(self, requested: RequestedEncoding) -> RequestedEncoding {
        match (self, requested) {
            (Self::Utf16, _) => RequestedEncoding::Auto,
            (Self::Utf8, RequestedEncoding::Utf16Le | RequestedEncoding::Utf16Be) => {
                RequestedEncoding::Utf8
            }
            _ => requested,
        }
    }
}

/// Return the sample followed by the unread tail, or stop at a binary sample.
/// Replaying the prefix through the bounded reader counts it against the limit.
pub(crate) fn probe_text_reader(
    mut reader: impl Read,
    file_size: usize,
    encoding: RequestedEncoding,
) -> std::io::Result<Option<impl Read>> {
    const SAMPLE_BYTES: usize = 8192;
    let mut head = Vec::with_capacity(file_size.min(SAMPLE_BYTES));
    // A short read need not be EOF, and even an empty file can grow after stat.
    reader
        .by_ref()
        .take(SAMPLE_BYTES as u64)
        .read_to_end(&mut head)?;
    let total_len = if head.len() < SAMPLE_BYTES {
        head.len()
    } else {
        file_size.max(head.len())
    };
    let sample = &head[..];
    let effective_encoding = SearchBom::detect(sample).effective(encoding);
    if is_likely_binary_text_buffer(sample, Some(effective_encoding), Some(total_len)) {
        return Ok(None);
    }
    Ok(Some(Cursor::new(head).chain(reader)))
}

fn map_decode_result<'a>(
    res: Result<DecodedText, TextEncodingError>,
    rel_file: &str,
) -> Result<Option<Cow<'a, str>>, DecodeSkip> {
    match res {
        Ok(decoded) => Ok(Some(Cow::Owned(decoded.raw_content))),
        Err(TextEncodingError::BinaryFile(_)) => Ok(None),
        Err(TextEncodingError::Encoding(_)) => Err(DecodeSkip::Encoding(rel_file.to_string())),
        Err(TextEncodingError::Io { .. }) => Err(DecodeSkip::Unreadable(rel_file.to_string())),
    }
}

/// Decodes raw file bytes for search/AST in potentially mixed-encoding repositories.
///
/// - Honors UTF-16 LE/BE BOM and UTF-8 BOM before applying requested encoding overrides so BOM
///   files are never dropped in mixed repositories.
/// - Skips genuine binary files (NUL bytes without a valid UTF-16 BOM, or UTF-16 NUL code units).
/// - In `auto` mode, falls back from strict UTF-8 to strict GB18030 and finally lossy UTF-8 so
///   GBK/GB18030 or legacy 8-bit text files stay searchable without false encoding skips.
/// - In explicit `gb18030`/`gbk` mode, BOM-less files are decoded directly as GB18030/GBK (after
///   honoring UTF-8/UTF-16 BOMs) so UTF-8-valid GBK byte sequences are not misdecoded as UTF-8.
/// - In explicit `utf-16le`/`utf-16be` mode, BOM-less files are decoded directly in that endianness.
pub(crate) fn decode_bytes_for_search<'a>(
    raw_bytes: &'a [u8],
    rel_file: &str,
    encoding: RequestedEncoding,
) -> Result<Option<Cow<'a, str>>, DecodeSkip> {
    if detect_utf16_bom(raw_bytes).is_some() {
        return map_decode_result(
            decode_text_buffer(raw_bytes, rel_file, RequestedEncoding::Auto, true),
            rel_file,
        );
    }

    if has_utf8_bom(raw_bytes) {
        if is_likely_binary(raw_bytes) {
            return Ok(None);
        }
        if let Ok(s) = std::str::from_utf8(&raw_bytes[3..]) {
            return Ok(Some(Cow::Borrowed(s)));
        }
    }

    if matches!(
        encoding,
        RequestedEncoding::Utf16Le | RequestedEncoding::Utf16Be
    ) {
        return map_decode_result(
            decode_text_buffer(raw_bytes, rel_file, encoding, true),
            rel_file,
        );
    }

    if encoding == RequestedEncoding::Auto && detect_bomless_utf16(raw_bytes).is_some() {
        return map_decode_result(
            decode_text_buffer(raw_bytes, rel_file, RequestedEncoding::Auto, true),
            rel_file,
        );
    }

    if is_likely_binary(raw_bytes) {
        return Ok(None);
    }

    if matches!(
        encoding,
        RequestedEncoding::Gb18030 | RequestedEncoding::Gbk
    ) {
        if raw_bytes.is_ascii()
            && let Ok(s) = std::str::from_utf8(raw_bytes)
        {
            return Ok(Some(Cow::Borrowed(s)));
        }
        return map_decode_result(
            decode_text_buffer(raw_bytes, rel_file, encoding, true),
            rel_file,
        );
    }

    if let Ok(s) = std::str::from_utf8(raw_bytes) {
        return Ok(Some(Cow::Borrowed(s)));
    }

    if encoding == RequestedEncoding::Auto {
        match decode_text_buffer(raw_bytes, rel_file, RequestedEncoding::Gb18030, true) {
            Ok(decoded) => Ok(Some(Cow::Owned(decoded.raw_content))),
            Err(TextEncodingError::BinaryFile(_)) => Ok(None),
            Err(_) => {
                let slice = if has_utf8_bom(raw_bytes) {
                    &raw_bytes[3..]
                } else {
                    raw_bytes
                };
                Ok(Some(Cow::Owned(
                    String::from_utf8_lossy(slice).into_owned(),
                )))
            }
        }
    } else {
        Err(DecodeSkip::Encoding(rel_file.to_string()))
    }
}
