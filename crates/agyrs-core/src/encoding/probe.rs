//! Binary magic signatures, BOM-less UTF-16 parity detection, and actionable decode diagnostics.

use super::{RequestedEncoding, Utf16BomKind, detect_utf16_bom, has_utf8_bom, is_likely_binary};

// Fixed prefixes share their order with the full-file detector. The offset-based
// tar check takes precedence over the second group.
const HEADER_MAGIC: &[(&[u8], &str)] = &[
    (b"%PDF-", "PDF"),
    (b"PK\x03\x04", "ZIP archive"),
    (b"PK\x05\x06", "ZIP archive"),
    (b"PK\x07\x08", "ZIP archive"),
    (b"\x7fELF", "ELF executable"),
    (b"\xfe\xed\xfa\xce", "Mach-O binary"),
    (b"\xfe\xed\xfa\xcf", "Mach-O binary"),
    (b"\xce\xfa\xed\xfe", "Mach-O binary"),
    (b"\xcf\xfa\xed\xfe", "Mach-O binary"),
    (b"\xca\xfe\xba\xbe", "Mach-O/Java class binary"),
    (b"SQLite format 3\0", "SQLite database"),
    (b"\0asm", "WebAssembly binary"),
];
const MEDIA_AND_ARCHIVE_MAGIC: &[(&[u8], &str)] = &[
    (b"\x89PNG\r\n\x1a\n", "PNG image"),
    (b"\xff\xd8\xff", "JPEG image"),
    (b"GIF87a", "GIF image"),
    (b"GIF89a", "GIF image"),
    (b"\x1f\x8b", "gzip archive"),
    (b"\x28\xb5\x2f\xfd", "zstd archive"),
    (b"7z\xbc\xaf\x27\x1c", "7z archive"),
];

/// Fixed signatures at byte zero, for readers that may receive only a prefix.
pub fn binary_magic_prefixes() -> impl Iterator<Item = &'static [u8]> {
    HEADER_MAGIC
        .iter()
        .chain(MEDIA_AND_ARCHIVE_MAGIC)
        .map(|&(magic, _)| magic)
}

/// Identifies common binary container/executable magic signatures for clearer diagnostics.
fn detect_binary_magic_label(buf: &[u8]) -> Option<&'static str> {
    let matches = |&(magic, label): &(&[u8], &'static str)| buf.starts_with(magic).then_some(label);
    if let Some(label) = HEADER_MAGIC.iter().find_map(matches) {
        return Some(label);
    }
    if buf.len() >= 64 && buf.starts_with(b"MZ") {
        let pe_off = u32::from_le_bytes([buf[60], buf[61], buf[62], buf[63]]) as usize;
        if pe_off.checked_add(4).is_some_and(|end| end <= buf.len())
            && &buf[pe_off..pe_off + 4] == b"PE\0\0"
        {
            return Some("PE/COFF executable");
        }
    }
    if buf.len() >= 263 && &buf[257..262] == b"ustar" {
        return Some("tar archive");
    }
    MEDIA_AND_ARCHIVE_MAGIC.iter().find_map(matches)
}

pub(super) fn format_binary_file_label(buf: &[u8], file_path: &str) -> String {
    match detect_binary_magic_label(buf) {
        Some(label) => format!("{file_path} (detected {label})"),
        None => file_path.to_string(),
    }
}

fn is_disallowed_utf16_control(ch: char) -> bool {
    let code = ch as u32;
    code < 0x20 && !matches!(ch, '\t' | '\n' | '\r' | '\x0C')
}

/// Inspects a sample prefix (up to 8 KiB) for BOM-less UTF-16LE/BE text:
/// requires even total length (`>= 4`), no known binary magic, no `U+0000` code units,
/// all NUL bytes strictly on one parity (odd for LE, even for BE), and strict UTF-16
/// validity with no disallowed ASCII control characters.
pub fn detect_bomless_utf16_sample(buf: &[u8], file_size: Option<usize>) -> Option<Utf16BomKind> {
    let total_len = file_size.unwrap_or(buf.len());
    if total_len < 4 || !total_len.is_multiple_of(2) || buf.len() < 4 {
        return None;
    }
    if detect_utf16_bom(buf).is_some()
        || has_utf8_bom(buf)
        || detect_binary_magic_label(buf).is_some()
    {
        return None;
    }
    let sample_len = (buf.len() - (buf.len() % 2)).min(8192);
    let sample = &buf[..sample_len];
    let mut even_nuls = 0usize;
    let mut odd_nuls = 0usize;
    for pair in sample.as_chunks::<2>().0 {
        match (pair[0] == 0, pair[1] == 0) {
            (true, true) => return None,
            (true, false) => even_nuls += 1,
            (false, true) => odd_nuls += 1,
            (false, false) => {}
        }
    }
    let kind = match (even_nuls > 0, odd_nuls > 0) {
        (false, true) => Utf16BomKind::Le,
        (true, false) => Utf16BomKind::Be,
        _ => return None,
    };
    let mut units: Vec<u16> = sample
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| match kind {
            Utf16BomKind::Le => u16::from_le_bytes(pair),
            Utf16BomKind::Be => u16::from_be_bytes(pair),
        })
        .collect();
    // If truncated mid-file right after a high surrogate, drop that trailing unit from sample validation.
    if sample_len < total_len
        && units
            .last()
            .is_some_and(|&u| (0xD800..=0xDBFF).contains(&u))
    {
        units.pop();
    }
    let text = String::from_utf16(&units).ok()?;
    if text.chars().any(is_disallowed_utf16_control) {
        return None;
    }
    Some(kind)
}

/// Full-buffer BOM-less UTF-16LE/BE detection with strict end-to-end UTF-16 validation.
pub fn detect_bomless_utf16(buf: &[u8]) -> Option<Utf16BomKind> {
    let kind = detect_bomless_utf16_sample(buf, Some(buf.len()))?;
    if buf.len() <= 8192 {
        return Some(kind);
    }
    let mut units = Vec::with_capacity(buf.len() / 2);
    for &pair in buf.as_chunks::<2>().0 {
        if pair == [0, 0] {
            return None;
        }
        units.push(match kind {
            Utf16BomKind::Le => u16::from_le_bytes(pair),
            Utf16BomKind::Be => u16::from_be_bytes(pair),
        });
    }
    let text = String::from_utf16(&units).ok()?;
    if text.chars().any(is_disallowed_utf16_control) {
        return None;
    }
    Some(kind)
}

/// Finds the first byte offset where `buf` is invalid under WHATWG GB18030.
pub(super) fn first_invalid_gb18030_offset(buf: &[u8]) -> Option<usize> {
    let mut decoder = encoding_rs::GB18030.new_decoder_without_bom_handling();
    let mut scratch = String::with_capacity(1024);
    let mut offset = 0usize;
    loop {
        scratch.clear();
        let (res, read) =
            decoder.decode_to_string_without_replacement(&buf[offset..], &mut scratch, true);
        match res {
            encoding_rs::DecoderResult::InputEmpty => return None,
            encoding_rs::DecoderResult::OutputFull => {
                offset = offset.saturating_add(read);
            }
            encoding_rs::DecoderResult::Malformed(bad_len, after_len) => {
                let consumed = offset.saturating_add(read);
                return Some(
                    consumed.saturating_sub(
                        usize::from(bad_len).saturating_add(usize::from(after_len)),
                    ),
                );
            }
        }
    }
}

pub(super) fn candidate_encodings_for_buffer(
    buf: &[u8],
    exclude: RequestedEncoding,
) -> Vec<&'static str> {
    let mut out = Vec::new();
    let utf8_slice = if has_utf8_bom(buf) { &buf[3..] } else { buf };
    if exclude != RequestedEncoding::Utf8 && std::str::from_utf8(utf8_slice).is_ok() {
        out.push("utf-8");
    }
    if !matches!(exclude, RequestedEncoding::Gb18030 | RequestedEncoding::Gbk)
        && detect_utf16_bom(buf).is_none()
        && !is_likely_binary(buf)
        && encoding_rs::GB18030
            .decode_without_bom_handling_and_without_replacement(buf)
            .is_some()
    {
        out.push("gb18030");
    }
    if let Some(kind) = detect_utf16_bom(buf).or_else(|| detect_bomless_utf16(buf)) {
        match kind {
            Utf16BomKind::Le if exclude != RequestedEncoding::Utf16Le => out.push("utf-16le"),
            Utf16BomKind::Be if exclude != RequestedEncoding::Utf16Be => out.push("utf-16be"),
            _ => {}
        }
    }
    out
}

/// Returns a confirmation hint when a caller explicitly selects a non-UTF-8 encoding for
/// non-ASCII bytes that are also strictly valid UTF-8 (without a matching BOM).
pub(super) fn diagnose_explicit_encoding_ambiguity(
    buf: &[u8],
    requested: RequestedEncoding,
) -> Option<String> {
    if matches!(requested, RequestedEncoding::Auto | RequestedEncoding::Utf8)
        || buf.is_ascii()
        || detect_utf16_bom(buf).is_some()
    {
        return None;
    }
    let slice = if has_utf8_bom(buf) { &buf[3..] } else { buf };
    if std::str::from_utf8(slice).is_err() {
        return None;
    }
    let label = match requested {
        RequestedEncoding::Gb18030 => "gb18030",
        RequestedEncoding::Gbk => "gbk",
        RequestedEncoding::Utf16Le => "utf-16le",
        RequestedEncoding::Utf16Be => "utf-16be",
        RequestedEncoding::Auto | RequestedEncoding::Utf8 => return None,
    };
    Some(format!(
        "Explicit encoding '{label}' requested, but raw bytes are also valid UTF-8; confirm file encoding before rewriting"
    ))
}

pub(super) fn format_utf8_decode_error(buf: &[u8], file_path: &str) -> String {
    let bom_off = if has_utf8_bom(buf) { 3 } else { 0 };
    let offset_part = std::str::from_utf8(&buf[bom_off..])
        .err()
        .map(|e| format!(" at byte offset {}", bom_off + e.valid_up_to()))
        .unwrap_or_default();
    let candidates = candidate_encodings_for_buffer(buf, RequestedEncoding::Utf8);
    if candidates.is_empty() {
        format!(
            "File is not valid UTF-8{offset_part} (pass encoding: \"gb18030\" or convert to UTF-8): {file_path}"
        )
    } else {
        format!(
            "File is not valid UTF-8{offset_part} (candidates: {}; pass encoding: \"{}\" or convert to UTF-8): {file_path}",
            candidates.join(", "),
            candidates[0]
        )
    }
}

pub(super) fn format_auto_gb_decode_error(buf: &[u8], file_path: &str) -> String {
    let bom_off = if has_utf8_bom(buf) { 3 } else { 0 };
    let utf8_off = std::str::from_utf8(&buf[bom_off..])
        .err()
        .map(|e| bom_off + e.valid_up_to());
    let gb_off = first_invalid_gb18030_offset(buf);
    let mut details = Vec::new();
    if let Some(off) = utf8_off {
        details.push(format!("first invalid UTF-8 byte at offset {off}"));
    }
    if let Some(off) = gb_off {
        details.push(format!("first invalid GB18030 byte at offset {off}"));
    }
    let detail_str = if details.is_empty() {
        String::new()
    } else {
        format!("{}; ", details.join(", "))
    };
    format!(
        "File is not valid UTF-8 or GB18030 ({detail_str}pass explicit encoding or convert to UTF-8): {file_path}"
    )
}

#[cfg(test)]
mod tests {
    use super::super::{
        DetectedEncoding, TextEncodingError, decode_text_buffer,
        decode_text_buffer_with_gb_fallback, encode_text_buffer, is_likely_binary_text_buffer,
    };
    use super::*;

    #[test]
    fn detects_and_roundtrips_bomless_utf16le_and_utf16be() {
        let orig = "hello 中文\r\nworld";
        let le_bytes = encode_text_buffer(orig, DetectedEncoding::Utf16Le, false);
        assert_eq!(detect_bomless_utf16(&le_bytes), Some(Utf16BomKind::Le));
        assert!(!is_likely_binary_text_buffer(
            &le_bytes,
            Some(RequestedEncoding::Auto),
            Some(le_bytes.len())
        ));
        let dec_le = decode_text_buffer_with_gb_fallback(
            &le_bytes,
            "nobom_le.txt",
            RequestedEncoding::Auto,
            true,
        )
        .expect("decode bomless utf16le");
        assert_eq!(dec_le.encoding, DetectedEncoding::Utf16Le);
        assert!(!dec_le.has_bom);
        assert_eq!(dec_le.raw_content, orig);

        let be_bytes = encode_text_buffer(orig, DetectedEncoding::Utf16Be, false);
        assert_eq!(detect_bomless_utf16(&be_bytes), Some(Utf16BomKind::Be));
        let dec_be = decode_text_buffer_with_gb_fallback(
            &be_bytes,
            "nobom_be.txt",
            RequestedEncoding::Auto,
            true,
        )
        .expect("decode bomless utf16be");
        assert_eq!(dec_be.encoding, DetectedEncoding::Utf16Be);
        assert!(!dec_be.has_bom);
        assert_eq!(dec_be.raw_content, orig);
    }

    #[test]
    fn fixed_magic_preserves_priority_relative_to_offset_signatures() {
        let mut bytes = [0; 263];
        bytes[257..262].copy_from_slice(b"ustar");
        bytes[..6].copy_from_slice(b"GIF89a");
        assert_eq!(detect_binary_magic_label(&bytes), Some("tar archive"));
        bytes[..4].copy_from_slice(b"\xca\xfe\xba\xbe");
        assert_eq!(
            detect_binary_magic_label(&bytes),
            Some("Mach-O/Java class binary")
        );
        bytes[..2].copy_from_slice(b"MZ");
        bytes[60..64].copy_from_slice(&64_u32.to_le_bytes());
        bytes[64..68].copy_from_slice(b"PE\0\0");
        assert_eq!(
            detect_binary_magic_label(&bytes),
            Some("PE/COFF executable")
        );
    }

    #[test]
    fn rejects_binary_magic_and_control_char_structs_with_magic_labels() {
        let wasm = b"\0asm\x01\x00\x00\x00";
        assert_eq!(detect_binary_magic_label(wasm), Some("WebAssembly binary"));
        let err = decode_text_buffer(wasm, "mod.wasm", RequestedEncoding::Auto, true)
            .expect_err("wasm must be rejected as binary");
        assert!(
            err.to_string().contains("detected WebAssembly binary"),
            "unexpected error: {err}"
        );

        let pdf = b"%PDF-1.7\n\x00binary";
        assert_eq!(detect_binary_magic_label(pdf), Some("PDF"));
        let zip = b"PK\x03\x04\x14\x00\x00\x00";
        assert_eq!(detect_binary_magic_label(zip), Some("ZIP archive"));
        let elf = b"\x7FELF\x02\x01\x01\x00";
        assert_eq!(detect_binary_magic_label(elf), Some("ELF executable"));
        let sqlite = b"SQLite format 3\0extra";
        assert_eq!(detect_binary_magic_label(sqlite), Some("SQLite database"));

        // C u16 struct `[1, 2, 3]` has odd NULs but decodes to ASCII control chars -> reject as binary.
        let ctrl_struct = [0x01, 0x00, 0x02, 0x00, 0x03, 0x00];
        assert_eq!(detect_bomless_utf16(&ctrl_struct), None);
        assert!(matches!(
            decode_text_buffer(&ctrl_struct, "struct.bin", RequestedEncoding::Auto, true),
            Err(TextEncodingError::BinaryFile(_))
        ));
    }

    #[test]
    fn reports_conflict_byte_offsets_candidates_and_utf8_ambiguity() {
        let gb_bytes = encode_text_buffer("abc中文", DetectedEncoding::Gb18030, false);
        let utf8_err = decode_text_buffer(&gb_bytes, "legacy.c", RequestedEncoding::Utf8, true)
            .expect_err("gb18030 rejected under explicit utf-8");
        let msg = utf8_err.to_string();
        assert!(msg.contains("byte offset 3"), "{msg}");
        assert!(msg.contains("candidates: gb18030"), "{msg}");

        // Invalid in both UTF-8 and GB18030 at offset 4.
        let mixed_bad = b"abcd\xFFtail";
        let auto_err = decode_text_buffer_with_gb_fallback(
            mixed_bad,
            "mixed.txt",
            RequestedEncoding::Auto,
            true,
        )
        .expect_err("mixed bad bytes rejected");
        let auto_msg = auto_err.to_string();
        assert!(
            auto_msg.contains("first invalid UTF-8 byte at offset 4"),
            "{auto_msg}"
        );
        assert!(
            auto_msg.contains("first invalid GB18030 byte at offset 4"),
            "{auto_msg}"
        );
        // 4-byte GB18030 prefix with invalid 3rd byte (Malformed(1, 1)) must still report offset 4.
        assert_eq!(first_invalid_gb18030_offset(b"abcd\x81\x30\x20"), Some(4));

        // Explicit non-UTF-8 on non-ASCII valid UTF-8 triggers confirmation hint.
        let valid_utf8 = "中文 UTF-8 文本".as_bytes();
        let hint = diagnose_explicit_encoding_ambiguity(valid_utf8, RequestedEncoding::Gb18030)
            .expect("should warn on valid utf-8 bytes");
        assert!(hint.contains("also valid UTF-8"), "{hint}");
        assert_eq!(
            diagnose_explicit_encoding_ambiguity(b"pure ascii", RequestedEncoding::Gb18030),
            None
        );
    }

    #[test]
    fn candidate_sniffing_excludes_gb18030_for_nul_free_cjk_utf16_bom() {
        let le_cjk = encode_text_buffer("中文测试", DetectedEncoding::Utf16Le, true);
        assert!(
            !is_likely_binary(&le_cjk),
            "fixture must contain no NUL bytes"
        );
        assert_eq!(
            candidate_encodings_for_buffer(&le_cjk, RequestedEncoding::Utf8),
            vec!["utf-16le"]
        );
        let utf8_err = decode_text_buffer(&le_cjk, "cjk_le.txt", RequestedEncoding::Utf8, true)
            .expect_err("utf-16le bom rejected under explicit utf-8");
        let msg = utf8_err.to_string();
        assert!(msg.contains("candidates: utf-16le"), "{msg}");
        assert!(!msg.contains("gb18030"), "{msg}");

        let be_cjk = encode_text_buffer("中文测试", DetectedEncoding::Utf16Be, true);
        assert!(
            !is_likely_binary(&be_cjk),
            "fixture must contain no NUL bytes"
        );
        assert_eq!(
            candidate_encodings_for_buffer(&be_cjk, RequestedEncoding::Utf8),
            vec!["utf-16be"]
        );
    }

    use proptest::prelude::*;

    fn probe_prop_cfg() -> ProptestConfig {
        ProptestConfig {
            cases: 64,
            failure_persistence: None,
            ..ProptestConfig::default()
        }
    }

    fn utf16_sample_chunk_strategy() -> impl Strategy<Value = &'static str> {
        prop::sample::select(
            &[
                "fn main() {}\n",
                "let val = 42;\t",
                "中文注释",
                "🚀",
                "🦀",
                "\r\n",
            ][..],
        )
    }

    proptest! {
        #![proptest_config(probe_prop_cfg())]

        #[test]
        fn prop_bomless_utf16_sample_aligns_up_to_8kib_and_rejects_nul_or_control_binary(
            chunks in prop::collection::vec(utf16_sample_chunk_strategy(), 16..64),
            is_le in any::<bool>(),
            prefix_len in 0usize..=8192,
            nul_pairs_count in 2usize..32,
            ctrl_byte in prop_oneof![1u8..=8, Just(11u8), 14u8..=31],
            ctrl_pos_seed in any::<usize>(),
        ) {
            let mut text = String::from("ascii_head ");
            for c in &chunks {
                text.push_str(c);
            }
            // Repeat to guarantee > 8 KiB UTF-16 buffer for testing 8 KiB prefix boundary & mid-surrogate cuts.
            while text.encode_utf16().count() <= 4_100 {
                text.push_str("alpha🚀中文\n");
            }
            let enc = if is_le {
                DetectedEncoding::Utf16Le
            } else {
                DetectedEncoding::Utf16Be
            };
            let full = encode_text_buffer(&text, enc, false);
            prop_assert!(full.len() > 8192);

            let full_res = detect_bomless_utf16(&full);
            let expected = Some(if is_le {
                Utf16BomKind::Le
            } else {
                Utf16BomKind::Be
            });
            prop_assert_eq!(full_res, expected);

            for boundary in [8190usize, 8191, 8192] {
                prop_assert_eq!(
                    detect_bomless_utf16_sample(&full[..boundary], Some(full.len())),
                    full_res
                );
            }
            let bounded_len = prefix_len.min(full.len());
            let sample_res = detect_bomless_utf16_sample(&full[..bounded_len], Some(full.len()));
            if let Some(kind) = sample_res {
                prop_assert_eq!(Some(kind), full_res);
            }

            // All-\0\0 buffers are never misclassified as BOM-less UTF-16.
            let zeros = vec![0u8; nul_pairs_count * 2];
            prop_assert_eq!(detect_bomless_utf16_sample(&zeros, Some(zeros.len())), None);
            prop_assert_eq!(detect_bomless_utf16(&zeros), None);

            // Disallowed control chars (< 0x20 except \t/\n/\r/\x0C) in LE or BE pairs are rejected.
            let mut ctrl_buf = encode_text_buffer("abcd", enc, false);
            let pair = if is_le { [ctrl_byte, 0] } else { [0, ctrl_byte] };
            let insert_pair_at = (ctrl_pos_seed % (ctrl_buf.len() / 2 + 1)) * 2;
            ctrl_buf.splice(insert_pair_at..insert_pair_at, pair);
            prop_assert_eq!(detect_bomless_utf16_sample(&ctrl_buf, Some(ctrl_buf.len())), None);
            prop_assert_eq!(detect_bomless_utf16(&ctrl_buf), None);
        }
    }
}
