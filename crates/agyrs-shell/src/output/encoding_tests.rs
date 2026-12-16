use super::*;

fn resolved_name(configured: &str, code_page: u32) -> String {
    resolve_fallback_encoding(configured, code_page)
        .name()
        .to_ascii_lowercase()
}

fn complete_gb_end(bytes: &[u8]) -> usize {
    let mut pos = bytes
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |idx| idx + 1);
    while pos < bytes.len() {
        let width = gb_char_width(bytes, pos);
        if width == 0 {
            break;
        }
        pos += width;
    }
    pos
}

#[test]
fn serializes_and_deserializes_stream_encoding() {
    assert_eq!(
        serde_json::to_string(&StreamEncoding::Auto).unwrap(),
        "\"auto\""
    );
    assert_eq!(
        serde_json::to_string(&StreamEncoding::Utf16Le).unwrap(),
        "\"utf-16le\""
    );
    assert_eq!(
        serde_json::to_string(&StreamEncoding::Gb18030).unwrap(),
        "\"gb18030\""
    );
    assert_eq!(
        serde_json::from_str::<StreamEncoding>("\"utf-16le\"").unwrap(),
        StreamEncoding::Utf16Le
    );
    assert!(serde_json::from_str::<StreamEncoding>("\"latin1\"").is_err());
}

#[test]
fn maps_windows_code_pages_and_overrides() {
    assert_eq!(resolved_name("", 65001), "utf-8");
    assert_eq!(resolved_name("", 936), "gb18030");
    assert_eq!(resolved_name("", 54936), "gb18030");
    assert_eq!(resolved_name("", 950), "big5");
    assert_eq!(resolved_name("", 932), "shift_jis");
    assert_eq!(resolved_name("", 949), "euc-kr");
    assert_eq!(resolved_name("", 1252), "windows-1252");
    assert_eq!(resolved_name("", 0), "utf-8");

    assert_eq!(resolved_name("gbk", 65001), "gbk");
    assert_eq!(resolved_name("UTF8", 936), "utf-8");
    assert_eq!(resolved_name("latin1", 936), "windows-1252");
    assert_eq!(resolved_name("not-a-real-enc", 936), "gb18030");

    // OEM fallback when ACP is UTF-8 (65001) while console OEM tools emit legacy bytes.
    assert_eq!(
        resolve_fallback_encoding_with_oem("", 65001, 932)
            .name()
            .to_ascii_lowercase(),
        "shift_jis"
    );
    assert_eq!(
        resolve_fallback_encoding_with_oem("", 65001, 949)
            .name()
            .to_ascii_lowercase(),
        "euc-kr"
    );
    assert_eq!(
        resolve_fallback_encoding_with_oem("", 65001, 437)
            .name()
            .to_ascii_lowercase(),
        "windows-1252"
    );
    assert_eq!(
        resolve_fallback_encoding_with_oem("", 65001, 936)
            .name()
            .to_ascii_lowercase(),
        "gb18030"
    );
    // Explicit ACP takes precedence over OEM when ACP is non-UTF-8.
    assert_eq!(
        resolve_fallback_encoding_with_oem("", 936, 437)
            .name()
            .to_ascii_lowercase(),
        "gb18030"
    );

    // Non-Chinese code pages decode cleanly under StreamEncoding::Auto fallback.
    let (sjis_bytes, _, sjis_err) = encoding_rs::SHIFT_JIS.encode("テスト完了");
    assert!(!sjis_err);
    assert_eq!(
        decode_bytes_with_fallback(
            &sjis_bytes,
            StreamEncoding::Auto,
            true,
            resolve_fallback_encoding_with_oem("", 932, 932)
        ),
        "テスト完了"
    );
    let (euckr_bytes, _, euckr_err) = encoding_rs::EUC_KR.encode("빌드 성공");
    assert!(!euckr_err);
    assert_eq!(
        decode_bytes_with_fallback(
            &euckr_bytes,
            StreamEncoding::Auto,
            true,
            resolve_fallback_encoding_with_oem("", 949, 949)
        ),
        "빌드 성공"
    );
    let (w1252_bytes, _, w1252_err) = encoding_rs::WINDOWS_1252.encode("café naïve");
    assert!(!w1252_err);
    assert_eq!(
        decode_bytes_with_fallback(
            &w1252_bytes,
            StreamEncoding::Auto,
            true,
            resolve_fallback_encoding_with_oem("", 1252, 437)
        ),
        "café naïve"
    );
}

#[test]
fn console_output_code_page_precedence_and_detached_fallback() {
    let name = |configured: &str, console_cp: u32, ansi: u32, oem: u32| -> String {
        resolve_fallback_encoding_with_console(configured, console_cp, ansi, oem, || None)
            .name()
            .to_ascii_lowercase()
    };

    // 1. console_output_cp == 0 preserves detached MCP behavior (falls back to ANSI/OEM).
    assert_eq!(name("", 0, 936, 437), "gb18030");
    assert_eq!(name("", 0, 65001, 437), "windows-1252");
    assert_eq!(name("", 0, 65001, 932), "shift_jis");
    assert_eq!(name("", 0, 65001, 65001), "utf-8");

    // 2. console_output_cp == 65001 does not shadow non-UTF-8 ANSI or OEM fallback.
    assert_eq!(name("", 65001, 936, 437), "gb18030");
    assert_eq!(name("", 65001, 65001, 932), "shift_jis");
    assert_eq!(name("", 65001, 65001, 437), "windows-1252");

    // 3. Active non-UTF-8 console_output_cp overrides ANSI 65001/1252 when configured is empty.
    assert_eq!(name("", 936, 65001, 65001), "gb18030");
    assert_eq!(name("", 932, 1252, 437), "shift_jis");

    // 4. Explicit configured override takes precedence over console_output_cp.
    assert_eq!(name("gbk", 932, 65001, 65001), "gbk");
    assert_eq!(name("utf-8", 936, 936, 936), "utf-8");
    assert_eq!(name("not-a-real-enc", 936, 1252, 437), "gb18030");
}

#[test]
fn utf8_beta_fallback_is_per_stream_and_respects_user_and_system_code_pages() {
    let resolve = |configured: &str, console, ansi, oem, locale_cp| {
        resolve_fallback_encoding_with_console(configured, console, ansi, oem, || locale_cp)
    };
    for console in [0, 65001] {
        let fallback = resolve("", console, 65001, 65001, Some(936));
        assert_eq!(fallback, GB18030);
        assert_eq!(
            resolve("", console, 65001, 65001, Some(950)),
            encoding_rs::BIG5
        );
        assert_eq!(resolve("", console, 65001, 65001, None), UTF_8);
        assert_eq!(resolve("utf-8", console, 65001, 65001, Some(936)), UTF_8);
        assert_eq!(
            resolve("gbk", console, 65001, 65001, Some(936)),
            encoding_rs::GBK
        );
        assert_eq!(
            resolve("", console, 65001, 932, Some(936)),
            encoding_rs::SHIFT_JIS
        );
        // Each stream still takes its own UTF-8 fast path, including after a legacy stream.
        let gb = GB18030.encode("编译失败🚀").0;
        let utf8 = "UTF-8 正常🚀".as_bytes();
        assert_eq!(
            decode_bytes_with_fallback(&gb, StreamEncoding::Auto, true, fallback),
            "编译失败🚀"
        );
        assert_eq!(
            decode_bytes_with_fallback(utf8, StreamEncoding::Auto, true, fallback),
            "UTF-8 正常🚀"
        );
        assert_eq!(
            decode_bytes_with_fallback(
                &GB18030.encode("🚀").0,
                StreamEncoding::Auto,
                true,
                fallback
            ),
            "🚀"
        );
    }
    assert_eq!(
        resolve("", 932, 65001, 65001, Some(936)),
        encoding_rs::SHIFT_JIS
    );
    assert_eq!(
        resolve("", 0, 1252, 65001, Some(936)),
        encoding_rs::WINDOWS_1252
    );
    assert_eq!(resolve("", 0, 0, 65001, Some(936)), UTF_8);
}

#[test]
fn decoding_reports_only_actual_substitutions_across_bom_and_mixed_lines() {
    for (raw, encoding, fallback, loss) in [
        (&b"X\xffY"[..], StreamEncoding::Auto, UTF_8, true),
        ("X\u{fffd}Y".as_bytes(), StreamEncoding::Auto, UTF_8, false),
        (b"A\0B", StreamEncoding::Utf16Le, GB18030, true),
        (b"\xff\xfe\xfd\xff", StreamEncoding::Auto, UTF_8, false),
        (b"\xfe\xff\xd8\0", StreamEncoding::Auto, UTF_8, true),
        (b"\x81", StreamEncoding::Gb18030, UTF_8, true),
        (
            b"\xe4\xb8\xad\n\xd6\xd0\n",
            StreamEncoding::Auto,
            GB18030,
            false,
        ),
        (
            b"\xe4\xb8\xad\n\xd6\xd0\n\x81",
            StreamEncoding::Auto,
            GB18030,
            true,
        ),
    ] {
        let (text, had_errors) = decode_bytes_with_loss(raw, encoding, true, fallback);
        assert_eq!(had_errors, loss, "{raw:?}: {text:?}");
        assert_eq!(
            text,
            decode_bytes_with_fallback(raw, encoding, true, fallback)
        );
    }
}

#[test]
fn decodes_utf8_bom_only_at_stream_start() {
    let with_bom = b"\xEF\xBB\xBFhello";
    assert_eq!(
        decode_bytes_with_fallback(with_bom, StreamEncoding::Auto, true, GB18030),
        "hello"
    );
    assert_eq!(
        decode_bytes_with_fallback(with_bom, StreamEncoding::Auto, false, GB18030),
        "\u{FEFF}hello"
    );
}

#[test]
fn decodes_utf16le_bom_and_surrogate_pairs() {
    // BOM + "A" + U+1F600 (D83D DE00)
    let bytes = [0xFF, 0xFE, 0x41, 0x00, 0x3D, 0xD8, 0x00, 0xDE];
    assert_eq!(decode_bytes(&bytes, StreamEncoding::Utf16Le, true), "A😀");
    assert_eq!(
        decode_bytes(&bytes, StreamEncoding::Utf16Le, false),
        "\u{FEFF}A😀"
    );
    // Incomplete high surrogate or odd byte withheld while live
    assert_eq!(complete_utf16_end(&bytes[..7], StreamEncoding::Utf16Le), 4);
    assert_eq!(complete_utf16_end(&bytes[..6], StreamEncoding::Utf16Le), 4);
    assert_eq!(complete_utf16_end(&bytes[..5], StreamEncoding::Utf16Le), 4);
    assert_eq!(complete_utf16_end(&bytes, StreamEncoding::Utf16Le), 8);
}

#[test]
fn auto_bom_decodes_both_orders_and_maps_only_the_initial_signature() {
    for encode in [u16::to_le_bytes as fn(u16) -> [u8; 2], u16::to_be_bytes] {
        let text = "🚀\u{feff}中文";
        let raw: Vec<_> = format!("\u{feff}{text}")
            .encode_utf16()
            .flat_map(encode)
            .collect();
        assert_eq!(
            decode_bytes_with_fallback(&raw, StreamEncoding::Auto, true, GB18030),
            text
        );
        assert_eq!(
            bytes_through_text_with_fallback(
                &raw,
                text,
                "🚀".len(),
                true,
                StreamEncoding::Auto,
                GB18030
            ),
            6
        );
        assert_eq!(
            bytes_through_text_with_fallback(
                &raw,
                text,
                "🚀\u{feff}".len(),
                true,
                StreamEncoding::Auto,
                GB18030
            ),
            8
        );
        let resolved = StreamEncoding::Auto.resolve_bom(&raw);
        assert_eq!(
            decode_bytes_with_fallback(&raw[6..], resolved, false, GB18030),
            "\u{feff}中文"
        );
        assert_eq!(
            StreamEncoding::Gb18030.resolve_bom(&raw),
            StreamEncoding::Gb18030
        );
        assert_eq!(
            StreamEncoding::Utf16Le.resolve_bom(&raw),
            StreamEncoding::Utf16Le
        );
    }
    assert_eq!(
        StreamEncoding::Auto.resolve_bom(&[0xff, 0xfe, 0, 0]),
        StreamEncoding::Auto
    );
    assert!(serde_json::from_str::<StreamEncoding>(r#""utf-16be""#).is_err());
}

#[test]
fn decodes_gb18030_two_and_four_byte_boundaries() {
    // "中文" (D6 D0 CE C4) + U+1F600 in GB18030 (94 39 FC 38)
    let (encoded, _, had_err) = GB18030.encode("中文😀");
    assert!(!had_err);
    let raw = encoded.as_ref();
    assert_eq!(raw.len(), 8);
    assert_eq!(gb_char_width(raw, 0), 2);
    assert_eq!(gb_char_width(raw, 2), 2);
    assert_eq!(gb_char_width(raw, 4), 4);
    // Incomplete trailing 2-byte and 4-byte sequences held back before EOF
    assert_eq!(complete_gb_end(&raw[..1]), 0);
    assert_eq!(complete_gb_end(&raw[..3]), 2);
    assert_eq!(complete_gb_end(&raw[..5]), 4);
    assert_eq!(complete_gb_end(&raw[..7]), 4);
    assert_eq!(complete_gb_end(raw), 8);
    assert_eq!(decode_bytes(raw, StreamEncoding::Gb18030, true), "中文😀");
}

#[test]
fn auto_binary_fallback_spares_explicit_gb18030_and_nul_delimited_text() {
    // The first line alone can be valid GB18030. The full signature determines
    // whether the high byte should combine with the following ASCII character.
    let ordinary = b"\x89PNG\r\nnext line";
    assert_eq!(
        decode_bytes_with_fallback(ordinary, StreamEncoding::Auto, true, GB18030),
        "塒NG\r\nnext line"
    );
    // Include the class minor/major version. The bare magic is valid GB18030 text.
    let class = b"\xca\xfe\xba\xbe\0\0\0\x3dDATA";
    assert_eq!(
        decode_bytes_with_fallback(class, StreamEncoding::Auto, true, GB18030),
        String::from_utf8_lossy(class)
    );
    let raw = b"\x89PAYLOAD\0\0\x01";
    let auto = decode_bytes_with_fallback(raw, StreamEncoding::Auto, true, GB18030);
    assert_eq!(auto, "\u{fffd}PAYLOAD\0\0\x01");
    assert_eq!(
        bytes_through_text_with_fallback(
            raw,
            &auto,
            "\u{fffd}P".len(),
            true,
            StreamEncoding::Auto,
            GB18030
        ),
        2
    );
    assert_eq!(
        decode_bytes_with_fallback(raw, StreamEncoding::Gb18030, true, GB18030),
        "塒AYLOAD\0\0\x01"
    );
    let names = "中文\0目录🚀\0";
    let bytes = GB18030.encode(names).0;
    assert_eq!(
        decode_bytes_with_fallback(&bytes, StreamEncoding::Auto, true, GB18030),
        names
    );
}

#[test]
fn auto_magic_preserves_gb18030_text_and_short_magic_collisions() {
    for raw in [
        b"GIF89a \xd6\xd0\n".as_slice(),
        b"%PDF-1.7 \xd6\xd0\n",
        b"\x1f\x8bDATA",
        b"\xca\xfe\xba\xbeDATA",
        b"\xfe\xed\xfa\xce",
    ] {
        let (expected, errors) = GB18030.decode_without_bom_handling(raw);
        assert!(!errors);
        assert_eq!(
            decode_bytes_with_fallback(raw, StreamEncoding::Auto, true, GB18030),
            expected,
            "{raw:?}"
        );
    }
}

#[test]
fn decodes_mixed_utf8_and_gb18030_lines_without_poisoning() {
    let (gb_line, _, _) = GB18030.encode("中文日志");
    let mut mixed = Vec::new();
    mixed.extend_from_slice("UTF8行: 你好\n".as_bytes());
    mixed.extend_from_slice(&gb_line);
    mixed.extend_from_slice("\n下一行: 世界".as_bytes());

    assert!(has_valid_multibyte_utf8_line(&mixed));
    assert!(!has_valid_multibyte_utf8_line(b"plain ascii\nline2"));
    assert!(!has_valid_multibyte_utf8_line(&gb_line));

    let decoded = decode_bytes_with_fallback(&mixed, StreamEncoding::Auto, true, GB18030);
    assert_eq!(decoded, "UTF8行: 你好\n中文日志\n下一行: 世界");
    assert!(!decoded.contains('\u{FFFD}'));
}

#[test]
fn trims_incomplete_trailing_utf8_without_false_positives() {
    let bytes = "a中😀".as_bytes();
    // 'a' at 0, '中' at 1..4, '😀' at 4..8
    assert_eq!(complete_utf8_end(&bytes[..2]), 1);
    assert_eq!(complete_utf8_end(&bytes[..3]), 1);
    assert_eq!(complete_utf8_end(&bytes[..4]), 4);
    assert_eq!(complete_utf8_end(&bytes[..5]), 4);
    assert_eq!(complete_utf8_end(&bytes[..7]), 4);
    assert_eq!(complete_utf8_end(bytes), 8);
    // Overlong/invalid second byte is malformed, not an incomplete sequence
    assert_eq!(complete_utf8_end(&[0xE0, 0x80]), 2);
    assert_eq!(complete_utf8_end(&[0xED, 0xA0]), 2);
    assert_eq!(complete_utf8_end(&[0xFF]), 1);
}

#[test]
fn maps_decoded_offsets_back_to_raw_bytes() {
    let (gb, _, _) = GB18030.encode("你好世界");
    let text = decode_bytes(&gb, StreamEncoding::Gb18030, true);
    assert_eq!(
        bytes_through_text_with_fallback(
            &gb,
            &text,
            "你好".len(),
            true,
            StreamEncoding::Gb18030,
            GB18030
        ),
        4
    );
    assert_eq!(
        bytes_through_text_with_fallback(
            &gb,
            &text,
            "你好".len(),
            true,
            StreamEncoding::Auto,
            GB18030
        ),
        4
    );

    let utf16 = [0xFF, 0xFE, 0x41, 0x00, 0x3D, 0xD8, 0x00, 0xDE, 0x42, 0x00];
    let u16_text = decode_bytes(&utf16, StreamEncoding::Utf16Le, true);
    assert_eq!(
        bytes_through_text_with_fallback(
            &utf16,
            &u16_text,
            "A😀".len(),
            true,
            StreamEncoding::Utf16Le,
            UTF_8
        ),
        8
    );

    // Lossy UTF-8: valid + incomplete multi-byte invalid span + valid
    let lossy_raw = b"a\xE4\xB8b";
    let lossy_text = decode_bytes_with_fallback(lossy_raw, StreamEncoding::Auto, true, UTF_8);
    assert_eq!(lossy_text, "a\u{FFFD}b");
    assert_eq!(
        bytes_through_text_with_fallback(
            lossy_raw,
            &lossy_text,
            1,
            true,
            StreamEncoding::Auto,
            UTF_8
        ),
        1
    );
    assert_eq!(
        bytes_through_text_with_fallback(
            lossy_raw,
            &lossy_text,
            "a\u{FFFD}".len(),
            true,
            StreamEncoding::Auto,
            UTF_8
        ),
        3
    );

    // Non-GB multi-byte fallback (Shift_JIS): both pure and mixed UTF-8 + Shift_JIS lines.
    let (sjis, _, sjis_err) = encoding_rs::SHIFT_JIS.encode("日本語テスト");
    assert!(!sjis_err);
    let sjis_text =
        decode_bytes_with_fallback(&sjis, StreamEncoding::Auto, true, encoding_rs::SHIFT_JIS);
    assert_eq!(sjis_text, "日本語テスト");
    assert_eq!(
        bytes_through_text_with_fallback(
            &sjis,
            &sjis_text,
            "日本".len(),
            true,
            StreamEncoding::Auto,
            encoding_rs::SHIFT_JIS
        ),
        4
    );

    let mut mixed_sjis = Vec::new();
    mixed_sjis.extend_from_slice("UTF8行: 中文\n".as_bytes());
    let sjis_line_offset = mixed_sjis.len();
    mixed_sjis.extend_from_slice(&sjis);
    let mixed_text = decode_bytes_with_fallback(
        &mixed_sjis,
        StreamEncoding::Auto,
        true,
        encoding_rs::SHIFT_JIS,
    );
    assert_eq!(mixed_text, "UTF8行: 中文\n日本語テスト");
    assert_eq!(
        bytes_through_text_with_fallback(
            &mixed_sjis,
            &mixed_text,
            "UTF8行: 中文\n日本".len(),
            true,
            StreamEncoding::Auto,
            encoding_rs::SHIFT_JIS
        ),
        sjis_line_offset + 4
    );
}
