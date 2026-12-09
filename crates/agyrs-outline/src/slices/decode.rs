//! Decode and normalize a cold file in chunks. Ambiguous BOM-less Auto input retries
//! GB18030 on the same handle if strict UTF-8 fails anywhere in the file.
use agyrs_core::encoding::{
    RequestedEncoding, Utf16BomKind, detect_bomless_utf16_sample, normalize_crlf_cow,
};
use encoding_rs::{DecoderResult, Encoding, GB18030, UTF_8, UTF_16BE, UTF_16LE};
use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};

pub(super) enum DecodeError {
    Malformed,
    Other(String),
}

pub(super) fn read_normalized<T>(
    file: File,
    requested: RequestedEncoding,
    make: impl Fn() -> T,
    push: impl Fn(&mut T, &str) -> Result<(), String>,
) -> Result<T, String> {
    let file_size = file
        .metadata()
        .ok()
        .and_then(|m| usize::try_from(m.len()).ok());
    let mut reader = BufReader::with_capacity(32 * 1024, file);
    let prefix = reader.fill_buf().map_err(|e| e.to_string())?;
    let bom = Encoding::for_bom(prefix);
    let (encoding, skip) = match (requested, bom) {
        (RequestedEncoding::Auto, Some(b)) => b,
        (RequestedEncoding::Auto, None) => match detect_bomless_utf16_sample(prefix, file_size) {
            Some(Utf16BomKind::Le) => (UTF_16LE, 0),
            Some(Utf16BomKind::Be) => (UTF_16BE, 0),
            None => (UTF_8, 0),
        },
        (RequestedEncoding::Gb18030 | RequestedEncoding::Gbk, Some(b)) if b.0 == UTF_8 => b,
        (RequestedEncoding::Utf8, Some(b)) if b.0 == UTF_8 => b,
        (RequestedEncoding::Utf16Le, Some(b)) if b.0 == UTF_16LE => b,
        (RequestedEncoding::Utf16Be, Some(b)) if b.0 == UTF_16BE => b,
        (RequestedEncoding::Utf8, _) => (UTF_8, 0),
        (RequestedEncoding::Utf16Le, _) => (UTF_16LE, 0),
        (RequestedEncoding::Utf16Be, _) => (UTF_16BE, 0),
        (RequestedEncoding::Gb18030 | RequestedEncoding::Gbk, _) => (GB18030, 0),
    };
    reader.consume(skip);
    let mut out = make();
    let result = decode_chunks(&mut reader, encoding, |s| push(&mut out, s));
    match result {
        Ok(()) => Ok(out),
        Err(DecodeError::Other(e)) => Err(e),
        Err(DecodeError::Malformed)
            if requested == RequestedEncoding::Auto && encoding == UTF_8 && skip == 0 =>
        {
            reader.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
            out = make();
            decode_chunks(&mut reader, GB18030, |s| push(&mut out, s)).map_err(|e| match e {
                DecodeError::Malformed => "invalid UTF-8 or GB18030".into(),
                DecodeError::Other(e) => e,
            })?;
            Ok(out)
        }
        Err(DecodeError::Malformed) => Err(format!("invalid {} byte sequence", encoding.name())),
    }
}

pub(super) fn decode_chunks<R: BufRead>(
    input: &mut R,
    encoding: &'static Encoding,
    mut accept: impl FnMut(&str) -> Result<(), String>,
) -> Result<(), DecodeError> {
    let mut decoder = encoding.new_decoder_without_bom_handling();
    let mut decoded = String::with_capacity(32 * 1024);
    let mut pending_cr = false;
    loop {
        let bytes = input
            .fill_buf()
            .map_err(|e| DecodeError::Other(e.to_string()))?;
        let eof = bytes.is_empty();
        let (result, consumed) =
            decoder.decode_to_string_without_replacement(bytes, &mut decoded, eof);
        if let DecoderResult::Malformed(_, _) = result {
            return Err(DecodeError::Malformed);
        }
        input.consume(consumed);
        if decoded.contains('\0') {
            return Err(DecodeError::Other("binary file contains NUL".into()));
        }
        if !decoded.is_empty() {
            if pending_cr && !decoded.starts_with('\n') {
                accept("\r").map_err(DecodeError::Other)?;
            }
            let body = decoded.strip_suffix('\r');
            pending_cr = body.is_some();
            let normalized = normalize_crlf_cow(body.unwrap_or(&decoded));
            accept(&normalized).map_err(DecodeError::Other)?;
            decoded.clear();
        }
        if eof && result == DecoderResult::InputEmpty {
            if pending_cr {
                accept("\r").map_err(DecodeError::Other)?;
            }
            return Ok(());
        }
    }
}
