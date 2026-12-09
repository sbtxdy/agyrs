//! Multi-encoding text decoding/encoding with UTF-16 BOM, GB18030, and EOL preservation.

mod probe;

use probe::{
    candidate_encodings_for_buffer, first_invalid_gb18030_offset, format_auto_gb_decode_error,
    format_binary_file_label, format_utf8_decode_error,
};
pub use probe::{
    detect_binary_magic_label, detect_bomless_utf16, detect_bomless_utf16_sample,
    diagnose_explicit_encoding_ambiguity,
};

use std::borrow::Cow;
use std::io::Read;
use std::path::Path;
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetectedEncoding {
    Utf8,
    Utf16Le,
    Utf16Be,
    Gb18030,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RequestedEncoding {
    Auto,
    Utf8,
    Utf16Le,
    Utf16Be,
    Gb18030,
    Gbk,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Utf16BomKind {
    Le,
    Be,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedText {
    pub encoding: DetectedEncoding,
    pub has_bom: bool,
    /// BOM-stripped text retaining original line endings.
    pub raw_content: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EolInfo {
    pub eol: &'static str,
    pub mixed_eol: bool,
}

#[derive(Debug, Error)]
pub enum TextEncodingError {
    #[error("Binary file cannot be read as text: {0}")]
    BinaryFile(String),
    #[error("{0}")]
    Encoding(String),
    #[error("Failed to read file {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
}

pub fn has_utf8_bom(buf: &[u8]) -> bool {
    buf.len() >= 3 && buf[0] == 0xEF && buf[1] == 0xBB && buf[2] == 0xBF
}

pub fn detect_utf16_bom(buf: &[u8]) -> Option<Utf16BomKind> {
    if buf.len() < 2 {
        return None;
    }
    if buf[0] == 0xFF && buf[1] == 0xFE {
        // Distinguish UTF-32 LE BOM (FF FE 00 00) from UTF-16 LE.
        if buf.len() >= 4 && buf[2] == 0x00 && buf[3] == 0x00 {
            return None;
        }
        return Some(Utf16BomKind::Le);
    }
    if buf[0] == 0xFE && buf[1] == 0xFF {
        return Some(Utf16BomKind::Be);
    }
    None
}

pub fn is_likely_binary(buf: &[u8]) -> bool {
    let limit = buf.len().min(8192);
    buf[..limit].contains(&0)
}

fn has_utf16_nul_code_unit(payload: &[u8]) -> bool {
    let limit = (payload.len() - (payload.len() % 2)).min(8192);
    payload[..limit]
        .as_chunks::<2>()
        .0
        .iter()
        .any(|pair| pair[0] == 0 && pair[1] == 0)
}

pub fn is_likely_binary_text_buffer(
    buf: &[u8],
    encoding: Option<RequestedEncoding>,
    file_size: Option<usize>,
) -> bool {
    let total_len = file_size.unwrap_or(buf.len());
    match encoding {
        Some(RequestedEncoding::Utf16Le) | Some(RequestedEncoding::Utf16Be) => {
            if !total_len.is_multiple_of(2) {
                return true;
            }
            if encoding == Some(RequestedEncoding::Utf16Le)
                && buf.len() >= 4
                && buf[..4] == [0xFF, 0xFE, 0x00, 0x00]
            {
                return true;
            }
            let bom = detect_utf16_bom(buf);
            let has_matching = (encoding == Some(RequestedEncoding::Utf16Le)
                && bom == Some(Utf16BomKind::Le))
                || (encoding == Some(RequestedEncoding::Utf16Be) && bom == Some(Utf16BomKind::Be));
            has_utf16_nul_code_unit(if has_matching { &buf[2..] } else { buf })
        }
        Some(RequestedEncoding::Utf8 | RequestedEncoding::Gb18030 | RequestedEncoding::Gbk) => {
            is_likely_binary(buf)
        }
        None | Some(RequestedEncoding::Auto) => {
            if detect_utf16_bom(buf).is_some() {
                if !total_len.is_multiple_of(2) {
                    return true;
                }
                has_utf16_nul_code_unit(&buf[2..])
            } else if detect_bomless_utf16_sample(buf, file_size).is_some() {
                false
            } else {
                is_likely_binary(buf)
            }
        }
    }
}

pub fn normalize_requested_encoding(raw: &str) -> Option<RequestedEncoding> {
    let cleaned = raw.trim().to_ascii_lowercase().replace('_', "-");
    match cleaned.as_str() {
        "auto" => Some(RequestedEncoding::Auto),
        "utf-8" | "utf8" => Some(RequestedEncoding::Utf8),
        "utf-16le" | "utf16le" => Some(RequestedEncoding::Utf16Le),
        "utf-16be" | "utf16be" => Some(RequestedEncoding::Utf16Be),
        "gb18030" => Some(RequestedEncoding::Gb18030),
        "gbk" => Some(RequestedEncoding::Gbk),
        _ => None,
    }
}

fn decode_utf16_payload(
    buf: &[u8],
    encoding: DetectedEncoding,
    has_bom: bool,
    file_path: &str,
) -> Result<DecodedText, TextEncodingError> {
    let payload = if has_bom { &buf[2..] } else { buf };
    let label = match encoding {
        DetectedEncoding::Utf16Le => "UTF-16LE",
        DetectedEncoding::Utf16Be => "UTF-16BE",
        _ => "UTF-16",
    };
    if !payload.len().is_multiple_of(2) {
        return Err(TextEncodingError::Encoding(format!(
            "Invalid {label} byte length (odd byte count): {file_path}"
        )));
    }
    if has_utf16_nul_code_unit(payload) {
        return Err(TextEncodingError::BinaryFile(format_binary_file_label(
            buf, file_path,
        )));
    }
    let units: Vec<u16> = payload
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| match encoding {
            DetectedEncoding::Utf16Le => u16::from_le_bytes(pair),
            _ => u16::from_be_bytes(pair),
        })
        .collect();
    let raw_content = String::from_utf16(&units).map_err(|e| {
        TextEncodingError::Encoding(format!("Failed to decode {label} file ({e}): {file_path}"))
    })?;
    Ok(DecodedText {
        encoding,
        has_bom,
        raw_content,
    })
}

pub fn decode_text_buffer(
    buf: &[u8],
    file_path: &str,
    requested: RequestedEncoding,
    fatal_non_utf8: bool,
) -> Result<DecodedText, TextEncodingError> {
    let utf16_bom = detect_utf16_bom(buf);

    match requested {
        RequestedEncoding::Utf16Le => {
            return decode_utf16_payload(
                buf,
                DetectedEncoding::Utf16Le,
                utf16_bom == Some(Utf16BomKind::Le),
                file_path,
            );
        }
        RequestedEncoding::Utf16Be => {
            return decode_utf16_payload(
                buf,
                DetectedEncoding::Utf16Be,
                utf16_bom == Some(Utf16BomKind::Be),
                file_path,
            );
        }
        RequestedEncoding::Gb18030 | RequestedEncoding::Gbk => {
            if let Some(kind) = utf16_bom {
                let enc = match kind {
                    Utf16BomKind::Le => DetectedEncoding::Utf16Le,
                    Utf16BomKind::Be => DetectedEncoding::Utf16Be,
                };
                return decode_utf16_payload(buf, enc, true, file_path);
            }
            if is_likely_binary(buf) {
                return Err(TextEncodingError::BinaryFile(format_binary_file_label(
                    buf, file_path,
                )));
            }
            let (cow, actual_encoding, had_errors) = encoding_rs::GB18030.decode(buf);
            if had_errors {
                let label = if requested == RequestedEncoding::Gbk {
                    "GBK"
                } else {
                    "GB18030"
                };
                let off = first_invalid_gb18030_offset(buf)
                    .map(|o| format!(" at byte offset {o}"))
                    .unwrap_or_default();
                let candidates = candidate_encodings_for_buffer(buf, requested);
                let cand_hint = if candidates.is_empty() {
                    String::new()
                } else {
                    format!("; candidates: {}", candidates.join(", "))
                };
                let utf8_note = diagnose_explicit_encoding_ambiguity(buf, requested)
                    .map(|n| format!("; {n}"))
                    .unwrap_or_default();
                return Err(TextEncodingError::Encoding(format!(
                    "Failed to decode {label} file (invalid byte sequence{off}{cand_hint}{utf8_note}): {file_path}"
                )));
            }
            let (encoding, has_bom) = if actual_encoding == encoding_rs::UTF_8 {
                (DetectedEncoding::Utf8, has_utf8_bom(buf))
            } else {
                (DetectedEncoding::Gb18030, false)
            };
            return Ok(DecodedText {
                encoding,
                has_bom,
                raw_content: cow.into_owned(),
            });
        }
        RequestedEncoding::Auto => {
            if let Some(kind) = utf16_bom {
                let enc = match kind {
                    Utf16BomKind::Le => DetectedEncoding::Utf16Le,
                    Utf16BomKind::Be => DetectedEncoding::Utf16Be,
                };
                return decode_utf16_payload(buf, enc, true, file_path);
            }
            if let Some(kind) = detect_bomless_utf16(buf) {
                let enc = match kind {
                    Utf16BomKind::Le => DetectedEncoding::Utf16Le,
                    Utf16BomKind::Be => DetectedEncoding::Utf16Be,
                };
                return decode_utf16_payload(buf, enc, false, file_path);
            }
        }
        RequestedEncoding::Utf8 => {}
    }

    if is_likely_binary(buf) {
        return Err(TextEncodingError::BinaryFile(format_binary_file_label(
            buf, file_path,
        )));
    }

    let valid_utf8 = std::str::from_utf8(buf).is_ok();
    if !valid_utf8 && fatal_non_utf8 {
        return Err(TextEncodingError::Encoding(format_utf8_decode_error(
            buf, file_path,
        )));
    }
    let has_bom = valid_utf8 && has_utf8_bom(buf);
    let slice = if has_bom { &buf[3..] } else { buf };
    let raw_content = String::from_utf8_lossy(slice).into_owned();
    Ok(DecodedText {
        encoding: DetectedEncoding::Utf8,
        has_bom,
        raw_content,
    })
}

pub fn encode_text_buffer(
    text_without_bom: &str,
    encoding: DetectedEncoding,
    has_bom: bool,
) -> Vec<u8> {
    let body = text_without_bom
        .strip_prefix('\u{FEFF}')
        .unwrap_or(text_without_bom);
    match encoding {
        DetectedEncoding::Utf8 => {
            let mut out = Vec::with_capacity(body.len() + if has_bom { 3 } else { 0 });
            if has_bom {
                out.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
            }
            out.extend_from_slice(body.as_bytes());
            out
        }
        DetectedEncoding::Utf16Le => {
            let mut out = Vec::with_capacity(body.len() * 2 + if has_bom { 2 } else { 0 });
            if has_bom {
                out.extend_from_slice(&[0xFF, 0xFE]);
            }
            for u in body.encode_utf16() {
                out.extend_from_slice(&u.to_le_bytes());
            }
            out
        }
        DetectedEncoding::Utf16Be => {
            let mut out = Vec::with_capacity(body.len() * 2 + if has_bom { 2 } else { 0 });
            if has_bom {
                out.extend_from_slice(&[0xFE, 0xFF]);
            }
            for u in body.encode_utf16() {
                out.extend_from_slice(&u.to_be_bytes());
            }
            out
        }
        DetectedEncoding::Gb18030 => {
            let (cow, _, _) = encoding_rs::GB18030.encode(body);
            cow.into_owned()
        }
    }
}

/// Strict payload encoder for in-place text fragments (does not prepend a BOM and does not
/// strip mid-file `U+FEFF` scalars).
pub fn encode_text_fragment_strict(
    text: &str,
    encoding: DetectedEncoding,
    file_path: &str,
) -> Result<Vec<u8>, TextEncodingError> {
    match encoding {
        DetectedEncoding::Utf8 => Ok(text.as_bytes().to_vec()),
        DetectedEncoding::Utf16Le => {
            let mut out = Vec::with_capacity(text.len().saturating_mul(2));
            for unit in text.encode_utf16() {
                out.extend_from_slice(&unit.to_le_bytes());
            }
            Ok(out)
        }
        DetectedEncoding::Utf16Be => {
            let mut out = Vec::with_capacity(text.len().saturating_mul(2));
            for unit in text.encode_utf16() {
                out.extend_from_slice(&unit.to_be_bytes());
            }
            Ok(out)
        }
        DetectedEncoding::Gb18030 => {
            let (cow, _, had_unmappable) = encoding_rs::GB18030.encode(text);
            if had_unmappable {
                return Err(TextEncodingError::Encoding(format!(
                    "Failed to encode GB18030 file without data loss (contains unmappable Unicode characters): {file_path}"
                )));
            }
            Ok(cow.into_owned())
        }
    }
}

/// Strict encoder that preserves the target encoding and fails closed if any Unicode scalar
/// cannot be represented without loss (for example, `U+E5E5` in WHATWG GB18030).
pub fn encode_text_buffer_strict(
    text_without_bom: &str,
    encoding: DetectedEncoding,
    has_bom: bool,
    file_path: &str,
) -> Result<Vec<u8>, TextEncodingError> {
    let body = text_without_bom
        .strip_prefix('\u{FEFF}')
        .unwrap_or(text_without_bom);
    match encoding {
        DetectedEncoding::Utf8 | DetectedEncoding::Utf16Le | DetectedEncoding::Utf16Be => {
            Ok(encode_text_buffer(body, encoding, has_bom))
        }
        DetectedEncoding::Gb18030 => {
            let (cow, _, had_unmappable) = encoding_rs::GB18030.encode(body);
            if had_unmappable {
                return Err(TextEncodingError::Encoding(format!(
                    "Failed to encode GB18030 file without data loss (contains unmappable Unicode characters): {file_path}"
                )));
            }
            Ok(cow.into_owned())
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoundedTextRead {
    Ok(DecodedText),
    TooLarge(u64),
    NotRegularFile,
}

/// Normalizes `\r\n` to `\n` without allocating when no `\r` byte is present.
pub fn normalize_crlf_cow(text: &str) -> Cow<'_, str> {
    if text.contains('\r') {
        Cow::Owned(text.replace("\r\n", "\n"))
    } else {
        Cow::Borrowed(text)
    }
}

/// Unified owned-buffer decoder used by `decode_text_vec`, `decode_text_vec_with_gb_fallback`,
/// and workspace index loading. Returns `(decoded, used_non_utf8_auto_fallback)`.
pub(crate) fn decode_text_vec_core(
    buf: Vec<u8>,
    file_path: &str,
    requested: RequestedEncoding,
    auto_gb_fallback: bool,
    fatal_non_utf8: bool,
) -> Result<(DecodedText, bool), TextEncodingError> {
    if !matches!(requested, RequestedEncoding::Auto | RequestedEncoding::Utf8)
        || detect_utf16_bom(&buf).is_some()
        || (requested == RequestedEncoding::Auto && detect_bomless_utf16(&buf).is_some())
    {
        return decode_text_buffer(&buf, file_path, requested, fatal_non_utf8).map(|d| (d, false));
    }

    if is_likely_binary(&buf) {
        return Err(TextEncodingError::BinaryFile(format_binary_file_label(
            &buf, file_path,
        )));
    }

    let utf8_bom = has_utf8_bom(&buf);
    if utf8_bom && let Ok(s) = std::str::from_utf8(&buf[3..]) {
        return Ok((
            DecodedText {
                encoding: DetectedEncoding::Utf8,
                has_bom: true,
                raw_content: s.to_string(),
            },
            false,
        ));
    }

    let non_utf8_buf = if !utf8_bom {
        match String::from_utf8(buf) {
            Ok(raw_content) => {
                return Ok((
                    DecodedText {
                        encoding: DetectedEncoding::Utf8,
                        has_bom: false,
                        raw_content,
                    },
                    false,
                ));
            }
            Err(err) => err.into_bytes(),
        }
    } else {
        buf
    };

    if auto_gb_fallback && requested == RequestedEncoding::Auto {
        match decode_text_buffer(&non_utf8_buf, file_path, RequestedEncoding::Gb18030, true) {
            Ok(decoded) => return Ok((decoded, true)),
            Err(TextEncodingError::BinaryFile(p)) => return Err(TextEncodingError::BinaryFile(p)),
            Err(_) if fatal_non_utf8 => {
                return Err(TextEncodingError::Encoding(format_auto_gb_decode_error(
                    &non_utf8_buf,
                    file_path,
                )));
            }
            Err(_) => {
                let slice = if utf8_bom {
                    &non_utf8_buf[3..]
                } else {
                    &non_utf8_buf
                };
                return Ok((
                    DecodedText {
                        encoding: DetectedEncoding::Utf8,
                        has_bom: false,
                        raw_content: String::from_utf8_lossy(slice).into_owned(),
                    },
                    true,
                ));
            }
        }
    }

    if fatal_non_utf8 {
        return Err(TextEncodingError::Encoding(format_utf8_decode_error(
            &non_utf8_buf,
            file_path,
        )));
    }
    let raw_content = String::from_utf8_lossy(&non_utf8_buf).into_owned();
    Ok((
        DecodedText {
            encoding: DetectedEncoding::Utf8,
            has_bom: false,
            raw_content,
        },
        false,
    ))
}

pub fn decode_text_vec(
    buf: Vec<u8>,
    file_path: &str,
    requested: RequestedEncoding,
    fatal_non_utf8: bool,
) -> Result<DecodedText, TextEncodingError> {
    decode_text_vec_core(buf, file_path, requested, false, fatal_non_utf8).map(|(d, _)| d)
}

/// Decodes raw bytes with `Auto` GB18030 fallback matching `agyrs-search` and `workspace/sync`:
/// under `RequestedEncoding::Auto`, honors UTF-16/UTF-8 BOMs first, rejects binary NUL buffers,
/// tries strict UTF-8, then strict GB18030, and finally either returns an encoding error
/// (`fatal_non_utf8 == true`) or falls back to lossy UTF-8 (`fatal_non_utf8 == false`).
pub fn decode_text_vec_with_gb_fallback(
    buf: Vec<u8>,
    file_path: &str,
    requested: RequestedEncoding,
    fatal_non_utf8: bool,
) -> Result<DecodedText, TextEncodingError> {
    decode_text_vec_core(buf, file_path, requested, true, fatal_non_utf8).map(|(d, _)| d)
}

/// Borrowed-slice variant of [`decode_text_vec_with_gb_fallback`] for callers that retain the
/// original raw byte buffer (such as `agyrs-edits` CAS planning and syntax preflight).
pub fn decode_text_buffer_with_gb_fallback(
    buf: &[u8],
    file_path: &str,
    requested: RequestedEncoding,
    fatal_non_utf8: bool,
) -> Result<DecodedText, TextEncodingError> {
    if !matches!(requested, RequestedEncoding::Auto)
        || detect_utf16_bom(buf).is_some()
        || detect_bomless_utf16(buf).is_some()
    {
        return decode_text_buffer(buf, file_path, requested, fatal_non_utf8);
    }
    if is_likely_binary(buf) {
        return Err(TextEncodingError::BinaryFile(format_binary_file_label(
            buf, file_path,
        )));
    }
    let utf8_bom = has_utf8_bom(buf);
    let utf8_slice = if utf8_bom { &buf[3..] } else { buf };
    if let Ok(s) = std::str::from_utf8(utf8_slice) {
        return Ok(DecodedText {
            encoding: DetectedEncoding::Utf8,
            has_bom: utf8_bom,
            raw_content: s.to_string(),
        });
    }
    match decode_text_buffer(buf, file_path, RequestedEncoding::Gb18030, true) {
        Ok(decoded) => Ok(decoded),
        Err(TextEncodingError::BinaryFile(p)) => Err(TextEncodingError::BinaryFile(p)),
        Err(_) if fatal_non_utf8 => Err(TextEncodingError::Encoding(format_auto_gb_decode_error(
            buf, file_path,
        ))),
        Err(_) => Ok(DecodedText {
            encoding: DetectedEncoding::Utf8,
            has_bom: false,
            raw_content: String::from_utf8_lossy(utf8_slice).into_owned(),
        }),
    }
}

/// Result of opening a path and confirming it is a regular file.
pub enum OpenRegularOutcome {
    File(std::fs::File, std::fs::Metadata),
    NotRegularFile,
}

/// Opens `path` for reading and verifies via `file.metadata()` that the handle refers to a regular file.
pub fn open_regular_file_nonblocking(path: &Path) -> std::io::Result<OpenRegularOutcome> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(err) => {
            let maybe_non_regular = matches!(
                err.kind(),
                std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::IsADirectory
            );
            if maybe_non_regular && std::fs::metadata(path).is_ok_and(|m| !m.is_file()) {
                return Ok(OpenRegularOutcome::NotRegularFile);
            }
            return Err(err);
        }
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Ok(OpenRegularOutcome::NotRegularFile);
    }
    Ok(OpenRegularOutcome::File(file, meta))
}

pub fn read_text_file(
    path: &Path,
    requested: RequestedEncoding,
    fatal_non_utf8: bool,
) -> Result<DecodedText, TextEncodingError> {
    let (mut file, meta) = match open_regular_file_nonblocking(path) {
        Ok(OpenRegularOutcome::File(file, meta)) => (file, meta),
        Ok(OpenRegularOutcome::NotRegularFile) => {
            return Err(TextEncodingError::Io {
                path: path.display().to_string(),
                source: std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "path is not a regular file",
                ),
            });
        }
        Err(source) => {
            return Err(TextEncodingError::Io {
                path: path.display().to_string(),
                source,
            });
        }
    };
    let mut buf = Vec::with_capacity((meta.len() as usize).min(256 * 1024));
    file.read_to_end(&mut buf)
        .map_err(|source| TextEncodingError::Io {
            path: path.display().to_string(),
            source,
        })?;
    decode_text_vec(buf, &path.display().to_string(), requested, fatal_non_utf8)
}

pub(crate) enum BoundedBytesRead {
    Ok(Vec<u8>, std::fs::Metadata),
    TooLarge(u64),
    NotRegularFile,
}

/// Bounded read result carrying the open file handle's [`std::fs::Metadata`] for atomic
/// fingerprint binding without a separate `stat` round-trip.
pub enum BoundedTextReadWithMeta {
    Ok(DecodedText, std::fs::Metadata),
    TooLarge(u64),
    NotRegularFile,
}

pub(crate) fn read_file_bytes_bounded(
    path: &Path,
    max_bytes: u64,
) -> Result<BoundedBytesRead, TextEncodingError> {
    let (mut file, meta) = match open_regular_file_nonblocking(path) {
        Ok(OpenRegularOutcome::File(file, meta)) => (file, meta),
        Ok(OpenRegularOutcome::NotRegularFile) => return Ok(BoundedBytesRead::NotRegularFile),
        Err(source) => {
            return Err(TextEncodingError::Io {
                path: path.display().to_string(),
                source,
            });
        }
    };
    let len = meta.len();
    if len > max_bytes {
        return Ok(BoundedBytesRead::TooLarge(len));
    }
    let mut buf = Vec::with_capacity((len as usize).min(256 * 1024).saturating_add(1));
    file.by_ref()
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|source| TextEncodingError::Io {
            path: path.display().to_string(),
            source,
        })?;
    if buf.len() as u64 > max_bytes {
        return Ok(BoundedBytesRead::TooLarge(buf.len() as u64));
    }
    Ok(BoundedBytesRead::Ok(buf, meta))
}

fn read_text_file_bounded_with_meta_inner(
    path: &Path,
    max_bytes: u64,
    requested: RequestedEncoding,
    auto_gb_fallback: bool,
    fatal_non_utf8: bool,
) -> Result<BoundedTextReadWithMeta, TextEncodingError> {
    match read_file_bytes_bounded(path, max_bytes)? {
        BoundedBytesRead::Ok(buf, meta) => {
            let (decoded, _) = decode_text_vec_core(
                buf,
                &path.display().to_string(),
                requested,
                auto_gb_fallback,
                fatal_non_utf8,
            )?;
            Ok(BoundedTextReadWithMeta::Ok(decoded, meta))
        }
        BoundedBytesRead::TooLarge(len) => Ok(BoundedTextReadWithMeta::TooLarge(len)),
        BoundedBytesRead::NotRegularFile => Ok(BoundedTextReadWithMeta::NotRegularFile),
    }
}

fn read_text_file_bounded_inner(
    path: &Path,
    max_bytes: u64,
    requested: RequestedEncoding,
    auto_gb_fallback: bool,
    fatal_non_utf8: bool,
) -> Result<BoundedTextRead, TextEncodingError> {
    match read_text_file_bounded_with_meta_inner(
        path,
        max_bytes,
        requested,
        auto_gb_fallback,
        fatal_non_utf8,
    )? {
        BoundedTextReadWithMeta::Ok(decoded, _) => Ok(BoundedTextRead::Ok(decoded)),
        BoundedTextReadWithMeta::TooLarge(len) => Ok(BoundedTextRead::TooLarge(len)),
        BoundedTextReadWithMeta::NotRegularFile => Ok(BoundedTextRead::NotRegularFile),
    }
}

/// Opens `path` once, checks regular-file type and byte limit on the open handle,
/// and decodes without a separate `stat` round-trip.
pub fn read_text_file_bounded(
    path: &Path,
    max_bytes: u64,
    requested: RequestedEncoding,
    fatal_non_utf8: bool,
) -> Result<BoundedTextRead, TextEncodingError> {
    read_text_file_bounded_inner(path, max_bytes, requested, false, fatal_non_utf8)
}

/// Opens `path` once, checks regular-file type and byte limit on the open handle, and decodes
/// with `RequestedEncoding::Auto` falling back from UTF-8 to strict GB18030 before lossy/error.
pub fn read_text_file_bounded_auto_gb(
    path: &Path,
    max_bytes: u64,
    requested: RequestedEncoding,
    fatal_non_utf8: bool,
) -> Result<BoundedTextRead, TextEncodingError> {
    read_text_file_bounded_inner(path, max_bytes, requested, true, fatal_non_utf8)
}

/// Same as [`read_text_file_bounded_auto_gb`], also returning the opened file handle's metadata.
pub fn read_text_file_bounded_auto_gb_with_meta(
    path: &Path,
    max_bytes: u64,
    requested: RequestedEncoding,
    fatal_non_utf8: bool,
) -> Result<BoundedTextReadWithMeta, TextEncodingError> {
    read_text_file_bounded_with_meta_inner(path, max_bytes, requested, true, fatal_non_utf8)
}

pub fn detect_eol_info(raw_content: &str) -> EolInfo {
    let bytes = raw_content.as_bytes();
    let mut crlf_count = 0usize;
    let mut lf_only_count = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            if i > 0 && bytes[i - 1] == b'\r' {
                crlf_count += 1;
            } else {
                lf_only_count += 1;
            }
        }
    }
    EolInfo {
        eol: if crlf_count > lf_only_count {
            "\r\n"
        } else {
            "\n"
        },
        mixed_eol: crlf_count > 0 && lf_only_count > 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_utf16le_bom_and_utf8_bom() {
        let orig = "hello 中文 🚀\r\nline2";
        let le_bytes = encode_text_buffer(orig, DetectedEncoding::Utf16Le, true);
        assert_eq!(&le_bytes[..2], &[0xFF, 0xFE]);
        let decoded = decode_text_buffer(&le_bytes, "test.txt", RequestedEncoding::Auto, true)
            .expect("decode utf16le");
        assert_eq!(decoded.encoding, DetectedEncoding::Utf16Le);
        assert!(decoded.has_bom);
        assert_eq!(decoded.raw_content, orig);

        let u8_bytes = encode_text_buffer(orig, DetectedEncoding::Utf8, true);
        let decoded_u8 = decode_text_buffer(&u8_bytes, "test.txt", RequestedEncoding::Auto, true)
            .expect("decode utf8 bom");
        assert_eq!(decoded_u8.encoding, DetectedEncoding::Utf8);
        assert!(decoded_u8.has_bom);
        assert_eq!(decoded_u8.raw_content, orig);
    }

    #[test]
    fn rejects_utf32_le_bom_and_binary_files() {
        assert_eq!(detect_utf16_bom(&[0xFF, 0xFE, 0x00, 0x00]), None);
        assert!(is_likely_binary_text_buffer(
            &[0xFF, 0xFE, 0x00, 0x00],
            Some(RequestedEncoding::Auto),
            Some(4)
        ));
    }

    #[test]
    fn preserves_utf8_bom_identity_under_gb18030_and_round_trips_utf16be_and_gbk() {
        let u8_bom = encode_text_buffer("中文 UTF-8", DetectedEncoding::Utf8, true);
        let decoded = decode_text_buffer(&u8_bom, "bom.txt", RequestedEncoding::Gb18030, true)
            .expect("decode utf8 bom under gb18030");
        assert_eq!(decoded.encoding, DetectedEncoding::Utf8);
        assert!(decoded.has_bom);
        assert_eq!(decoded.raw_content, "中文 UTF-8");
        assert_eq!(
            encode_text_buffer(&decoded.raw_content, decoded.encoding, decoded.has_bom),
            u8_bom
        );

        let be_bytes = encode_text_buffer("hello 中文\r\n", DetectedEncoding::Utf16Be, true);
        let decoded_be = decode_text_buffer(&be_bytes, "be.txt", RequestedEncoding::Auto, true)
            .expect("decode utf16be");
        assert_eq!(decoded_be.encoding, DetectedEncoding::Utf16Be);
        assert!(decoded_be.has_bom);
        assert_eq!(decoded_be.raw_content, "hello 中文\r\n");

        let gbk_bytes = encode_text_buffer("中文 GBK", DetectedEncoding::Gb18030, false);
        let decoded_gbk = decode_text_buffer(&gbk_bytes, "gbk.txt", RequestedEncoding::Gbk, true)
            .expect("decode gbk");
        assert_eq!(decoded_gbk.encoding, DetectedEncoding::Gb18030);
        assert!(!decoded_gbk.has_bom);
        assert_eq!(decoded_gbk.raw_content, "中文 GBK");

        // Pure non-ASCII (NUL-free) UTF-16LE/BE BOM buffers must preserve UTF-16 BOM identity
        // under explicit GB18030/GBK instead of being mislabeled as GB18030 without BOM.
        let le_cjk = encode_text_buffer("纯中文测试", DetectedEncoding::Utf16Le, true);
        assert!(!is_likely_binary(&le_cjk));
        let dec_le = decode_text_buffer(&le_cjk, "cjk_le.txt", RequestedEncoding::Gb18030, true)
            .expect("decode nul-free utf16le bom under gb18030");
        assert_eq!(dec_le.encoding, DetectedEncoding::Utf16Le);
        assert!(dec_le.has_bom);
        assert_eq!(dec_le.raw_content, "纯中文测试");
        assert_eq!(
            encode_text_buffer(&dec_le.raw_content, dec_le.encoding, dec_le.has_bom),
            le_cjk
        );

        let be_cjk = encode_text_buffer("纯中文测试", DetectedEncoding::Utf16Be, true);
        assert!(!is_likely_binary(&be_cjk));
        let dec_be = decode_text_buffer(&be_cjk, "cjk_be.txt", RequestedEncoding::Gbk, true)
            .expect("decode nul-free utf16be bom under gbk");
        assert_eq!(dec_be.encoding, DetectedEncoding::Utf16Be);
        assert!(dec_be.has_bom);
        assert_eq!(dec_be.raw_content, "纯中文测试");
        assert_eq!(
            encode_text_buffer(&dec_be.raw_content, dec_be.encoding, dec_be.has_bom),
            be_cjk
        );
    }

    #[test]
    fn auto_gb_fallback_decodes_gb18030_and_handles_invalid_and_bounded_reads() {
        let gbk_bytes = encode_text_buffer("函数 中文注释", DetectedEncoding::Gb18030, false);
        let decoded = decode_text_vec_with_gb_fallback(
            gbk_bytes.clone(),
            "legacy.c",
            RequestedEncoding::Auto,
            true,
        )
        .expect("auto mode should decode valid GB18030");
        assert_eq!(decoded.encoding, DetectedEncoding::Gb18030);
        assert!(!decoded.has_bom);
        assert_eq!(decoded.raw_content, "函数 中文注释");

        // Bytes invalid in both UTF-8 and GB18030 (lone 0xFF).
        let bad_bytes = vec![b'a', 0xFF, b'b'];
        assert!(matches!(
            decode_text_vec_with_gb_fallback(
                bad_bytes.clone(),
                "broken.txt",
                RequestedEncoding::Auto,
                true
            ),
            Err(TextEncodingError::Encoding(_))
        ));
        let lossy = decode_text_vec_with_gb_fallback(
            bad_bytes,
            "broken.txt",
            RequestedEncoding::Auto,
            false,
        )
        .expect("lossy fallback when fatal_non_utf8 is false");
        assert_eq!(lossy.encoding, DetectedEncoding::Utf8);
        assert_eq!(lossy.raw_content, "a\u{FFFD}b");

        // Explicit Utf8 still rejects GB18030 when fatal_non_utf8 is true.
        assert!(matches!(
            decode_text_vec_with_gb_fallback(
                gbk_bytes.clone(),
                "legacy.c",
                RequestedEncoding::Utf8,
                true
            ),
            Err(TextEncodingError::Encoding(_))
        ));

        // Binary NUL buffer is rejected under Auto.
        assert!(matches!(
            decode_text_vec_with_gb_fallback(
                vec![b'a', 0, b'b'],
                "bin.dat",
                RequestedEncoding::Auto,
                false
            ),
            Err(TextEncodingError::BinaryFile(_))
        ));

        // End-to-end bounded file read with Auto GB18030 fallback and size cap.
        let dir =
            std::env::temp_dir().join(format!("agyrs-core-enc-auto-gb-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir enc test dir");
        let file = dir.join("gb.txt");
        std::fs::write(&file, &gbk_bytes).expect("write gb file");

        let read_ok = read_text_file_bounded_auto_gb(&file, 1024, RequestedEncoding::Auto, true)
            .expect("bounded auto gb read");
        assert_eq!(
            read_ok,
            BoundedTextRead::Ok(DecodedText {
                encoding: DetectedEncoding::Gb18030,
                has_bom: false,
                raw_content: "函数 中文注释".to_string(),
            })
        );
        let too_large = read_text_file_bounded_auto_gb(&file, 2, RequestedEncoding::Auto, true)
            .expect("too large check");
        assert_eq!(too_large, BoundedTextRead::TooLarge(gbk_bytes.len() as u64));
        let not_reg = read_text_file_bounded_auto_gb(&dir, 1024, RequestedEncoding::Auto, true)
            .expect("directory is not regular file");
        assert_eq!(not_reg, BoundedTextRead::NotRegularFile);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn property_encoding_roundtrip_and_strict_unmappable_invariants() {
        const ALPHABET: &[&str] = &[
            "a", "Z", "0", "_", " ", "\t", "\n", "\r\n", "中文", "测试", "函数", "配置", "🚀", "é",
            "—", "{}", "[]",
        ];
        let mut seed: u64 = 0x5EED_C0DE_1803_0001;
        let mut next_u64 = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };

        for case in 0..400 {
            let len = (next_u64() % 24) as usize + 1;
            let mut text = String::new();
            for _ in 0..len {
                let idx = (next_u64() as usize) % ALPHABET.len();
                text.push_str(ALPHABET[idx]);
            }
            // Always guarantee at least one non-ASCII CJK chunk on half of cases so GB18030 auto-detection is exercised.
            if case % 2 == 0 {
                text.push_str("国标");
            }

            let modes = [
                (DetectedEncoding::Utf8, false),
                (DetectedEncoding::Utf8, true),
                (DetectedEncoding::Utf16Le, true),
                (DetectedEncoding::Utf16Be, true),
                (DetectedEncoding::Gb18030, false),
            ];
            for (enc, has_bom) in modes {
                let encoded = encode_text_buffer_strict(&text, enc, has_bom, "prop.txt")
                    .unwrap_or_else(|e| {
                        panic!("case={case} enc={enc:?} bom={has_bom} failed: {e}")
                    });
                let decoded = decode_text_buffer_with_gb_fallback(
                    &encoded,
                    "prop.txt",
                    RequestedEncoding::Auto,
                    true,
                )
                .unwrap_or_else(|e| {
                    panic!("case={case} enc={enc:?} bom={has_bom} decode failed: {e}")
                });
                assert_eq!(
                    decoded.raw_content, text,
                    "round-trip text mismatch on case={case} enc={enc:?} bom={has_bom}"
                );
                let is_ascii = text.is_ascii();
                if enc == DetectedEncoding::Gb18030 && is_ascii {
                    assert_eq!(decoded.encoding, DetectedEncoding::Utf8);
                    assert!(!decoded.has_bom);
                } else {
                    assert_eq!(
                        decoded.encoding, enc,
                        "detected encoding mismatch on case={case} text={text:?}"
                    );
                    assert_eq!(decoded.has_bom, has_bom);
                }
            }
        }

        // Strict GB18030 encoder must fail closed on unmappable U+E5E5 rather than writing `&#58853;`.
        let err = encode_text_buffer_strict(
            "前缀\u{E5E5}后缀",
            DetectedEncoding::Gb18030,
            false,
            "gb.txt",
        )
        .expect_err("U+E5E5 must be rejected by strict GB18030 encoder");
        assert!(
            matches!(err, TextEncodingError::Encoding(_)),
            "unexpected error variant: {err:?}"
        );

        // UTF-8 BOM followed by invalid UTF-8 tail must fail closed under strict auto+GB fallback.
        assert!(matches!(
            decode_text_buffer_with_gb_fallback(
                &[0xEF, 0xBB, 0xBF, 0x80, 0xFF],
                "bad-bom.txt",
                RequestedEncoding::Auto,
                true,
            ),
            Err(TextEncodingError::Encoding(_))
        ));
    }

    use proptest::prelude::*;

    fn encoding_prop_cfg() -> ProptestConfig {
        ProptestConfig {
            cases: 64,
            failure_persistence: None,
            ..ProptestConfig::default()
        }
    }

    fn encoding_text_strategy() -> impl Strategy<Value = String> {
        prop::collection::vec(
            prop_oneof![
                Just("abc"),
                Just("XYZ"),
                Just("012"),
                Just(" "),
                Just("\t"),
                Just("\n"),
                Just("\r\n"),
                Just("\x07"),
                Just("\x1b"),
                Just("\x7f"),
                Just("中文"),
                Just("函数"),
                Just("🚀"),
                Just("🦀"),
            ],
            1..20,
        )
        .prop_map(|parts| parts.concat())
    }

    proptest! {
        #![proptest_config(encoding_prop_cfg())]

        #[test]
        fn prop_strict_encode_decode_roundtrips_across_all_encodings_and_bom_modes(
            text in encoding_text_strategy(),
        ) {
            let pairs = [
                (DetectedEncoding::Utf8, RequestedEncoding::Utf8, false),
                (DetectedEncoding::Utf8, RequestedEncoding::Utf8, true),
                (DetectedEncoding::Utf16Le, RequestedEncoding::Utf16Le, false),
                (DetectedEncoding::Utf16Le, RequestedEncoding::Utf16Le, true),
                (DetectedEncoding::Utf16Be, RequestedEncoding::Utf16Be, false),
                (DetectedEncoding::Utf16Be, RequestedEncoding::Utf16Be, true),
                (DetectedEncoding::Gb18030, RequestedEncoding::Gb18030, false),
                (DetectedEncoding::Gb18030, RequestedEncoding::Gb18030, true),
            ];
            for (enc, req, has_bom) in pairs {
                let encoded = encode_text_buffer_strict(&text, enc, has_bom, "prop.txt")
                    .expect("strict encode succeeds for ASCII/CJK/emoji/control chars");
                let decoded = decode_text_buffer(&encoded, "prop.txt", req, true)
                    .expect("strict explicit decode succeeds");
                let expected_bom = has_bom && enc != DetectedEncoding::Gb18030;
                prop_assert_eq!(&decoded.raw_content, &text, "enc={:?} bom={}", enc, has_bom);
                prop_assert_eq!(decoded.encoding, enc);
                prop_assert_eq!(decoded.has_bom, expected_bom);

                // Verify Auto decoding consistency for self-identifying encodings.
                let auto_self_identifying = match (enc, has_bom) {
                    (DetectedEncoding::Utf8, _) => true,
                    (DetectedEncoding::Utf16Le | DetectedEncoding::Utf16Be, true) => true,
                    (DetectedEncoding::Utf16Le | DetectedEncoding::Utf16Be, false) => {
                        let has_allowed_ascii = text
                            .chars()
                            .any(|c| c.is_ascii() && (c as u32 >= 0x20 || matches!(c, '\t' | '\n' | '\r' | '\x0C')));
                        let has_disallowed_ctrl = text
                            .chars()
                            .any(|c| (c as u32) < 0x20 && !matches!(c, '\t' | '\n' | '\r' | '\x0C'));
                        has_allowed_ascii && !has_disallowed_ctrl && text.encode_utf16().count() >= 2
                    }
                    (DetectedEncoding::Gb18030, _) => {
                        !text.is_ascii() && std::str::from_utf8(&encoded).is_err()
                    }
                };
                if auto_self_identifying {
                    let auto_dec = decode_text_buffer_with_gb_fallback(
                        &encoded,
                        "prop.txt",
                        RequestedEncoding::Auto,
                        true,
                    )
                    .expect("auto decode succeeds");
                    prop_assert_eq!(&auto_dec.raw_content, &text);
                    prop_assert_eq!(auto_dec.encoding, enc);
                    prop_assert_eq!(auto_dec.has_bom, expected_bom);
                }
            }
        }
    }
}
