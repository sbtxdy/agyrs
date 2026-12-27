use super::*;
use crate::output::channel::ChannelConfig;
use encoding_rs::GB18030;
use proptest::prelude::*;

#[test]
fn aligns_utf8_explicit_offset_tail_skip_and_live_trailing_char() {
    let ch = OutputChannel::new(StreamEncoding::Auto, true);
    // 'a' (0..1) + '中' (1..4) + partial '文' (4..6)
    ch.push(&[b'a', 0xE4, 0xB8, 0xAD, 0xE6, 0x96]);

    // Live read holds back the incomplete trailing '文'
    let live = read_window(&ch, Some(0), 64, false, false);
    assert_eq!(live.text, "a中");
    assert_eq!(live.offset, 0);
    assert_eq!(live.next_offset, 4);

    // Explicit offset inside '中' backs up to byte 1
    let mid = read_window(&ch, Some(2), 1, false, false);
    assert_eq!(mid.text, "中");
    assert_eq!(mid.offset, 1);
    assert_eq!(mid.next_offset, 4);

    // Complete '文' and finish
    ch.push(&[0x87]);
    ch.finish();

    // Tail of 2 bytes opens inside '文' (3 bytes); window holds only that char so returns '文' whole
    let tail_one = read_window(&ch, None, 2, true, false);
    assert_eq!(tail_one.text, "文");
    assert_eq!(tail_one.offset, 4);
    assert_eq!(tail_one.next_offset, 7);

    // Tail of 5 bytes opens inside '中' (offset 2); skips partial '中' and returns '文'
    let tail_skip = read_window(&ch, None, 5, true, false);
    assert_eq!(tail_skip.text, "文");
    assert_eq!(tail_skip.offset, 4);
    assert_eq!(tail_skip.next_offset, 7);
}

#[test]
fn forward_log_uses_aligned_source_bytes_for_a_rendered_utf16_suffix() {
    let ch = OutputChannel::new(StreamEncoding::Auto, true);
    let bytes: Vec<_> = "x\nold\r你🚀\r\n"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    ch.push(&bytes);
    ch.finish();
    let encoding = Some(StreamEncoding::Utf16Le);
    let page = read_rendered_log_window(&ch, 5, 3, encoding, 0);
    assert_eq!(page.offset, 4);
    assert_eq!(page.text, "你");
    assert_eq!(page.next_offset, 14);
    assert_eq!(page.next_visible_offset, None);
    let next = read_rendered_log_window(&ch, page.next_offset, 3, encoding, 0);
    assert_eq!(next.text, "🚀");
    assert_eq!(next.next_offset, 18);
    let tail = read_rendered_log_window(&ch, next.next_offset, 4, encoding, 0);
    assert_eq!(tail.text, "\r\n");
    assert_eq!(tail.next_offset, bytes.len() as u64);
}

#[test]
fn preview_and_forward_log_render_an_overwritten_line_only_once() {
    let prefix = "start\rready\n";
    let suffix = "\nmore output after the progress indicator\n";
    for (line, visible) in [
        ("stale progress\r完成🚀", "完成🚀"),
        ("stale progress\x1b[1Gdone\x1b[K", "done"),
        ("working\x08\x08ok", "workiok"),
        ("ordinary text\r", "ordinary text\r"),
    ] {
        let raw = format!("{prefix}{line}{suffix}");
        for encoding in [StreamEncoding::Auto, StreamEncoding::Utf16Le] {
            let bytes: Vec<_> = if encoding.is_utf16() {
                raw.encode_utf16().flat_map(u16::to_le_bytes).collect()
            } else {
                raw.as_bytes().to_vec()
            };
            let ch = OutputChannel::new(encoding, true);
            ch.push(&bytes);
            ch.finish();
            let start = prefix.len() * encoding.unit_bytes();
            let end = bytes.len() - suffix.len() * encoding.unit_bytes();
            for budget in start + 1..=end {
                let preview = preview_head_and_tail(&ch, budget, false, true);
                let next = read_rendered_log_window(&ch, preview.head_next_offset, 1024, None, 0);
                assert_eq!(
                    preview.head + &next.text,
                    format!("ready\n{visible}{suffix}"),
                    "{line:?} at byte {budget} in {encoding:?}"
                );
                assert_eq!(next.next_offset, bytes.len() as u64);
            }
            let preview = preview_head_and_tail(&ch, 16, false, false);
            let next = read_window(&ch, Some(preview.head_next_offset), 1024, false, false);
            assert_eq!(preview.head + &next.text, raw);
        }
    }
}

#[test]
fn forward_log_never_seeks_past_the_line_limit_for_a_later_overwrite() {
    use crate::output::line_scan::MAX_RAW_LINE_BYTES;

    let ch = OutputChannel::with_config(ChannelConfig {
        memory_cap: MAX_RAW_LINE_BYTES + 64,
        ..Default::default()
    });
    ch.push(b"start\n");
    ch.push(&vec![b'x'; MAX_RAW_LINE_BYTES]);
    ch.push(b"\rhidden\n");
    ch.finish();
    let preview = preview_head_and_tail(&ch, 9, false, true);
    assert_eq!(preview.head, "start\nxxx");
    assert_eq!(preview.head_next_offset, 9);
    let page = read_rendered_log_window(&ch, 6, 3, None, 0);
    assert_eq!(page.text, "xxx");
    assert_eq!(page.next_offset, 9);
    assert_eq!(page.next_visible_offset, None);
}

#[test]
fn restores_cross_page_csi_and_long_osc_ansi_states() {
    let ch = OutputChannel::new(StreamEncoding::Auto, true);
    ch.push(b"\x1b[31mhello\x1b[0m ");
    let long_url = "https://example.com/".to_string() + &"a".repeat(320);
    let osc = format!("\x1b]8;;{long_url}\x07CLICK\x1b]8;;\x07");
    let osc_start = ch.total_bytes();
    ch.push(osc.as_bytes());
    ch.finish();

    // Start mid-CSI (offset 2 is '3' inside "\x1b[31m")
    let p1 = read_window(&ch, Some(2), 16, false, true);
    assert_eq!(p1.text, "hello ");

    // Start 300 bytes into the OSC sequence (beyond 256-byte CSI lookback)
    let p2 = read_window(&ch, Some(osc_start + 300), 128, false, true);
    assert_eq!(p2.text, "CLICK");

    let start = osc_start + 300;
    let tail = read_window(&ch, None, (ch.total_bytes() - start) as usize, true, true);
    assert_eq!(tail.text, "CLICK");
    assert_eq!(tail.offset, start);
    assert_eq!(tail.next_offset, ch.total_bytes());
}

#[test]
fn pages_utf16le_and_gb18030_on_character_boundaries() {
    let ch_u16 = OutputChannel::new(StreamEncoding::Utf16Le, false);
    // BOM + "A" + U+1F600 (D83D DE00)
    ch_u16.push(&[0xFF, 0xFE, 0x41, 0x00, 0x3D, 0xD8]);
    let live = read_window(&ch_u16, Some(0), 64, false, false);
    assert_eq!(live.text, "A");
    assert_eq!(live.next_offset, 4);
    ch_u16.push(&[0x00, 0xDE]);
    ch_u16.finish();
    // Offset 6 lands on low surrogate -> backs up to byte 4
    let surr = read_window(&ch_u16, Some(6), 2, false, false);
    assert_eq!(surr.text, "😀");
    assert_eq!(surr.offset, 4);
    assert_eq!(surr.next_offset, 8);

    let (gb, _, _) = GB18030.encode("中文😀结束");
    let ch_gb = OutputChannel::new(StreamEncoding::Gb18030, false);
    ch_gb.push(&gb[..6]); // "中文" + first 2 bytes of 4-byte emoji
    let live_gb = read_window(&ch_gb, Some(0), 64, false, false);
    assert_eq!(live_gb.text, "中文");
    assert_eq!(live_gb.next_offset, 4);
    ch_gb.push(&gb[6..]);
    ch_gb.finish();
    // Explicit offset 5 inside 4-byte emoji backs up to 4 and returns at least 1 whole char
    let mid_gb = read_window(&ch_gb, Some(5), 2, false, false);
    assert_eq!(mid_gb.text, "😀");
    assert_eq!(mid_gb.offset, 4);
    assert_eq!(mid_gb.next_offset, 8);
}

#[test]
fn preview_head_and_tail_computes_overlap_and_failure_tail() {
    // Success truncated with overlap (5000 bytes, preview 4096 -> tail 2048 overlaps 2952..4096)
    let ch = OutputChannel::new(StreamEncoding::Auto, true);
    let body: String = (0..5000).map(|i| (b'a' + (i % 26) as u8) as char).collect();
    ch.push(body.as_bytes());
    ch.finish();

    let ok_prev = preview_head_and_tail(&ch, 4096, false, true);
    assert!(ok_prev.truncated);
    assert_eq!(ok_prev.head.len(), 4096);
    let tail = ok_prev.tail.as_deref().unwrap();
    assert_eq!(tail.len(), SUCCESS_TAIL_BYTES);
    let (from, to) = ok_prev.preview_overlap.expect("expected overlap");
    assert_eq!(from, 5000 - SUCCESS_TAIL_BYTES);
    assert_eq!(to, 4096);
    // Removing overlap in compact mode concatenates head[..from] + tail seamlessly.
    assert_eq!(format!("{}{tail}", &ok_prev.head[..from]), body);

    // Failure truncated with spilled channel (memory_cap 1024, spill disabled -> TailRing holds real tail!)
    let ch_fail = OutputChannel::with_config(ChannelConfig {
        encoding: StreamEncoding::Auto,
        strip_ansi: true,
        memory_cap: 1024,
        tail_capacity: 10 * 1024,
        spill_cap: 0,
        spill_dir: None,
        raw_tap: None,
    });
    ch_fail.push(&vec![b'x'; 20_000]);
    ch_fail.push(b"FINAL_FATAL_ERROR\n");
    ch_fail.finish();

    let fail_prev = preview_head_and_tail(&ch_fail, 1024, true, true);
    assert!(fail_prev.truncated);
    assert!(fail_prev.preview_overlap.is_none());
    let fail_tail = fail_prev.tail.as_deref().unwrap();
    assert_eq!(fail_tail.len(), 1024);
    assert!(fail_tail.ends_with("FINAL_FATAL_ERROR\n"));
}

#[test]
fn read_auto_window_aligns_gb18030_without_newlines_under_64kib() {
    let ch = OutputChannel::new(StreamEncoding::Auto, true);
    let original = format!("a{}", "你好".repeat(15));
    let (encoded, _, _) = encoding_rs::GB18030.encode(&original);
    ch.push(&encoded);
    ch.finish();

    // Offset 20 lands on the second byte of a 2-byte GB18030 character starting at byte 19.
    let page = read_window_with_fallback(&ch, Some(20), 10, false, true, encoding_rs::GB18030);
    assert_eq!(page.offset, 19);
    assert!(
        !page.text.contains('\u{FFFD}'),
        "corrupted GB18030 page: {:?}",
        page.text
    );
    assert!(page.text.starts_with('好') || page.text.starts_with('你'));

    // Sequential paging from 0 reconstructs the exact original string with zero replacement chars.
    let mut cursor = 0u64;
    let mut rebuilt = String::new();
    while cursor < encoded.len() as u64 {
        let p = read_window_with_fallback(&ch, Some(cursor), 7, false, true, encoding_rs::GB18030);
        assert!(p.next_offset > cursor, "cursor must advance");
        assert!(
            !p.text.contains('\u{FFFD}'),
            "unexpected replacement char in {:?}",
            p.text
        );
        rebuilt.push_str(&p.text);
        cursor = p.next_offset;
    }
    assert_eq!(rebuilt, original);
}

#[test]
fn closed_osc_title_at_start_recovers_later_ansi_state_within_lookback() {
    let ch = OutputChannel::new(StreamEncoding::Auto, true);
    ch.push(b"head\x1b");
    ch.push(b"]0;cargo build\x07");
    let body = "plain output line\n".repeat(400);
    ch.push(body.as_bytes());
    let csi_start = ch.total_bytes();
    ch.push(b"\x1b[31mred\x1b[0m\n");
    ch.finish();

    // Seeking right inside `\x1b[31m` after `"head\x1b]0;...\x07" + 7200 bytes` recovers Csi accurately.
    let mid_csi = csi_start + 3; // after `\x1b[3`
    assert_eq!(ansi_state_at(&ch, mid_csi).mode, AnsiMode::Csi);
    assert_eq!(ansi_state_at(&ch, csi_start).mode, AnsiMode::Normal);
}

fn page_all_with_fallback(
    ch: &OutputChannel,
    page_size: usize,
    fallback: &'static encoding_rs::Encoding,
) -> String {
    let mut cursor = 0u64;
    let mut rebuilt = String::new();
    while cursor < ch.total_bytes() {
        let p = read_window_with_fallback(ch, Some(cursor), page_size, false, true, fallback);
        assert!(
            p.next_offset > cursor,
            "cursor must advance (page_size={page_size}, cursor={cursor})"
        );
        assert!(
            !p.text.contains('\u{FFFD}'),
            "unexpected replacement char (page_size={page_size}, cursor={cursor}): {:?}",
            p.text
        );
        rebuilt.push_str(&p.text);
        cursor = p.next_offset;
    }
    rebuilt
}

#[test]
fn split_bom_ansi_and_surrogates_survive_spill_and_an_odd_tail_ring() {
    let dir = SpillDirGuard::new("split-bom");
    for encode in [u16::to_le_bytes as fn(u16) -> [u8; 2], u16::to_be_bytes] {
        let raw: Vec<_> = "\u{feff}\x1b[31m红\x1b[0m\u{feff}界🚀Z\n"
            .encode_utf16()
            .flat_map(encode)
            .collect();
        let ch = OutputChannel::with_config(ChannelConfig {
            memory_cap: 1,
            tail_capacity: 7,
            spill_dir: Some(dir.0.clone()),
            ..ChannelConfig::default()
        });
        ch.push(&raw[..1]);
        let partial =
            read_window_with_fallback(&ch, Some(0), 1, false, true, encoding_rs::WINDOWS_1252);
        assert_eq!(partial.next_offset, 0);
        assert!(partial.text.is_empty());
        ch.push(&raw[1..2]);
        let bom = read_window(&ch, Some(0), 1, false, true);
        assert_eq!(bom.next_offset, 2);
        assert!(bom.text.is_empty());
        for byte in raw[2..].chunks(1) {
            ch.push(byte);
        }
        ch.finish();
        assert!(ch.spill_path().is_some());
        for cap in 1..=8 {
            assert_eq!(
                page_all_with_fallback(&ch, cap, GB18030),
                "红\u{feff}界🚀Z\n"
            );
        }
        let rocket = raw.len() - 8;
        let (middle, bytes) = read_window_with_raw(&ch, rocket as u64 + 3, 1, GB18030);
        assert_eq!(middle.text, "🚀");
        assert_eq!(middle.offset, rocket as u64);
        assert_eq!(middle.next_offset, rocket as u64 + 4);
        assert_eq!(bytes.unwrap(), raw[rocket..rocket + 4]);
        assert_eq!(
            read_retained_tail_text(&ch, 16, true).as_deref(),
            Some("Z\n")
        );
        ch.remove_spill_file();
    }
}

#[test]
fn auto_big_endian_rendered_page_replays_visible_cursor_and_raw_suffix() {
    let ch = OutputChannel::new(StreamEncoding::Auto, true);
    let raw: Vec<_> = "\u{feff}A\x1b[8C界\nold\r你🚀\r\n"
        .encode_utf16()
        .flat_map(u16::to_be_bytes)
        .collect();
    ch.push(&raw);
    ch.finish();
    let mut offset = 0;
    let mut visible = 0;
    let mut rendered = String::new();
    while offset < ch.total_bytes() {
        let page = read_rendered_log_window(&ch, offset, 3, None, visible);
        let next = (
            page.next_offset,
            page.next_visible_offset.unwrap_or_default(),
        );
        assert!(next > (offset, visible), "{page:?}");
        assert_eq!(page.next_offset % 2, 0);
        (offset, visible) = next;
        rendered.push_str(&page.text);
    }
    assert_eq!(offset, raw.len() as u64);
    assert_eq!(rendered, "A        界\n你🚀\r\n");
}

#[test]
fn auto_gb18030_live_four_byte_characters_keep_independent_utf8_lines() {
    let ch = OutputChannel::new(StreamEncoding::Auto, true);
    let mut raw = GB18030.encode("中文🚀末尾\n").0.into_owned();
    raw.extend_from_slice("UTF-8 中文🚀\n".as_bytes());
    raw.extend_from_slice(&GB18030.encode("文🚀").0);
    let mut cursor = 0;
    let mut out = String::new();
    for byte in raw.chunks(1) {
        ch.push(byte);
        let page = read_window_with_fallback(&ch, Some(cursor), 8, false, false, GB18030);
        assert_eq!(page.offset, cursor);
        assert!(!page.text.contains(char::REPLACEMENT_CHARACTER), "{page:?}");
        out.push_str(&page.text);
        cursor = page.next_offset;
    }
    ch.finish();
    let last = read_window_with_fallback(&ch, Some(cursor), 8, false, false, GB18030);
    out.push_str(&last.text);
    assert_eq!(last.next_offset, raw.len() as u64);
    let expected = "中文🚀末尾\nUTF-8 中文🚀\n文🚀";
    assert_eq!(out, expected);
    for cap in 1..=9 {
        assert_eq!(page_all_with_fallback(&ch, cap, GB18030), expected);
    }
}

#[test]
fn auto_gb18030_rechecks_the_line_before_a_utf8_valid_suffix() {
    let ch = OutputChannel::new(StreamEncoding::Auto, true);
    ch.push(b"\xd6\xd01234\xc2\xa9\n1234\xc2\xa9\n");
    ch.finish();
    let first = read_window_with_fallback(&ch, Some(0), 6, false, false, GB18030);
    assert_eq!(first.text, "中1234");
    assert_eq!(first.next_offset, 6);
    let (next, raw) = read_window_with_raw(&ch, first.next_offset, 3, GB18030);
    assert_eq!(next.text, "漏\n");
    assert_eq!((next.offset, next.next_offset), (6, 9));
    assert_eq!(raw.unwrap().as_slice(), b"\xc2\xa9\n");
    for cap in 1..=9 {
        assert_eq!(
            page_all_with_fallback(&ch, cap, GB18030),
            "中1234漏\n1234©\n"
        );
    }

    let tail = OutputChannel::new(StreamEncoding::Auto, true);
    tail.push(b"\xd6\xd0123456\xc2\xa9\n");
    tail.finish();
    let last = read_retained_tail_raw(&tail, 3, GB18030);
    assert_eq!((last.offset, last.next_offset), (8, 11));
    assert_eq!(last.text, "漏\n");
}

#[test]
fn auto_gb18030_finished_pages_match_whole_lines_with_utf8_valid_prefixes() {
    let ch = OutputChannel::new(StreamEncoding::Auto, false);
    let pad = "a".repeat(80);
    ch.push(b"\xc2\xa9");
    ch.push(pad.as_bytes());
    ch.push(b"\xd6\xd0\n");
    // The next line is UTF-8. On the final GB line, UTF-8 中A spans two GB pairs.
    ch.push(format!("©{pad}\r\n中A{pad}").as_bytes());
    ch.push(b"\xd6\xd0");
    ch.finish();

    let (first, raw) = read_window_with_raw(&ch, 0, 2, GB18030);
    assert_eq!(first.text, "漏");
    assert_eq!((first.offset, first.next_offset), (0, 2));
    assert_eq!(raw.unwrap().as_slice(), b"\xc2\xa9");
    let (whole, _) = read_window_with_raw(&ch, 0, OUTPUT_CAP_BYTES, GB18030);
    assert_eq!(whole.text, format!("漏{pad}中\n©{pad}\r\n涓瑼{pad}中"));
    for cap in [1, 2, 3, 17, 86] {
        let mut offset = 0;
        let mut rebuilt = String::new();
        while offset < ch.total_bytes() {
            let (page, _) = read_window_with_raw(&ch, offset, cap, GB18030);
            assert_eq!(page.offset, offset);
            assert!(page.next_offset > offset);
            rebuilt.push_str(&page.text);
            offset = page.next_offset;
        }
        assert_eq!(rebuilt, whole.text, "cap={cap}");
    }
}

#[test]
fn auto_gb18030_lookahead_is_bounded_and_skips_ascii_pages() {
    let mut data = vec![b'a'; 3 * OUTPUT_CAP_BYTES];
    data[..2].copy_from_slice(b"\xc2\xa9");
    let limit = 2 + 4 * 1024;
    data[limit - 3..limit].copy_from_slice(b"\xd6\xd0\n");
    let opts = WindowSliceOpts {
        tail: false,
        is_final: true,
        min_offset: 0,
        fallback: GB18030,
    };
    for (offset, expected, budget) in [(0, "漏", limit), (150_000, "aa", 2 + 16)] {
        let mut read = 0;
        let mut read_at = |pos: u64, len: usize| {
            read += len;
            data[pos as usize..pos as usize + len].to_vec()
        };
        let page = dispatch_window_read(
            StreamEncoding::Auto,
            &mut read_at,
            offset,
            data.len() as u64,
            2,
            &opts,
        );
        assert_eq!(page.text, expected);
        assert!(read <= budget, "read {read} bytes at {offset}");
    }
}

#[test]
fn read_auto_window_pages_mixed_utf8_and_gb18030_lines_without_mojibake() {
    let ch = OutputChannel::new(StreamEncoding::Auto, true);
    let (gb_mid, _, _) = GB18030.encode("国标日志第二行内容");
    let (gb_end, _, _) = GB18030.encode("国标末尾中文结束");
    ch.push("UTF8首行: 你好世界\n".as_bytes());
    ch.push(&gb_mid);
    ch.push("\nUTF8第三行: 混合编码测试\n".as_bytes());
    ch.push(&gb_end);
    ch.finish();

    let expected =
        "UTF8首行: 你好世界\n国标日志第二行内容\nUTF8第三行: 混合编码测试\n国标末尾中文结束";
    for page_size in [1, 2, 3, 5, 7, 13, 64] {
        assert_eq!(
            page_all_with_fallback(&ch, page_size, GB18030),
            expected,
            "mixed UTF-8 + GB18030 mismatch at page_size={page_size}"
        );
    }
}

#[test]
fn read_auto_window_pages_utf8_bom_followed_by_gb18030_lines() {
    let ch = OutputChannel::new(StreamEncoding::Auto, true);
    let (gb_body, _, _) = GB18030.encode("你好世界\n第二行国标中文");
    ch.push(b"\xEF\xBB\xBF");
    ch.push(&gb_body);
    ch.finish();

    let expected = "你好世界\n第二行国标中文";
    for page_size in [1, 2, 3, 5, 8, 64] {
        assert_eq!(
            page_all_with_fallback(&ch, page_size, GB18030),
            expected,
            "UTF-8 BOM + GB18030 mismatch at page_size={page_size}"
        );
    }
}

#[test]
fn read_auto_window_pages_windows1252_and_shift_jis_mixed_with_multibyte_utf8() {
    // 1. Windows-1252 (single-byte fallback) mixed with multi-byte UTF-8 lines.
    let ch_win = OutputChannel::new(StreamEncoding::Auto, true);
    ch_win.push(b"caf\xE9\n");
    ch_win.push("UTF8中文😀行\n".as_bytes());
    ch_win.push(b"r\xE9sum\xE9");
    ch_win.finish();

    let expected_win = "café\nUTF8中文😀行\nrésumé";
    for page_size in [1, 2, 3, 4, 5, 9] {
        assert_eq!(
            page_all_with_fallback(&ch_win, page_size, encoding_rs::WINDOWS_1252),
            expected_win,
            "windows-1252 + UTF-8 mismatch at page_size={page_size}"
        );
    }

    // 2. Shift_JIS (non-GB multi-byte fallback) mixed with multi-byte UTF-8 lines.
    let ch_sjis = OutputChannel::new(StreamEncoding::Auto, true);
    let (sjis1, _, _) = encoding_rs::SHIFT_JIS.encode("日本語ログ一行目");
    let (sjis2, _, _) = encoding_rs::SHIFT_JIS.encode("テスト完了");
    ch_sjis.push(&sjis1);
    ch_sjis.push("\nUTF8混合行: 你好😀\n".as_bytes());
    ch_sjis.push(&sjis2);
    ch_sjis.finish();

    let expected_sjis = "日本語ログ一行目\nUTF8混合行: 你好😀\nテスト完了";
    for page_size in [1, 2, 3, 5, 7, 11] {
        assert_eq!(
            page_all_with_fallback(&ch_sjis, page_size, encoding_rs::SHIFT_JIS),
            expected_sjis,
            "shift_jis + UTF-8 mismatch at page_size={page_size}"
        );
    }
}

#[test]
fn auto_gb18030_nul_probe_accepts_complete_and_partial_sample_ends() {
    for prefix in ["a\0", "ab\0"] {
        let text = format!("{prefix}{}", "中".repeat(BINARY_PROBE_BYTES / 2));
        let raw = GB18030.encode(&text).0;
        let ch = OutputChannel::new(StreamEncoding::Auto, true);
        ch.push(&raw);
        ch.finish();
        let page = read_window_with_fallback(&ch, Some(0), raw.len(), false, true, GB18030);
        assert_eq!(page.text, text);
        assert_eq!(page.next_offset, raw.len() as u64);
    }
    assert!(detect_binary_fragment(b"\xd6 \0", StreamEncoding::Auto).is_some());
}

#[test]
fn auto_gb18030_nul_pages_hold_only_the_incomplete_scalar() {
    for (last, cut) in [("中", 1), ("🚀", 1), ("🚀", 2), ("🚀", 3)] {
        // A one-byte page probes 17 bytes. End that probe inside the last scalar.
        let prefix = format!("中\0{}", "x".repeat(14 - cut));
        let text = format!("{prefix}{last}\0");
        let raw = GB18030.encode(&text).0;
        let ch = OutputChannel::new(StreamEncoding::Auto, true);
        ch.push(&raw[..17]);
        let live = read_window_with_fallback(&ch, Some(0), 64, false, true, GB18030);
        assert_eq!(live.text, prefix);
        assert_eq!(live.next_offset, (17 - cut) as u64);
        ch.push(&raw[17..]);
        ch.finish();
        let (next, bytes) = read_window_with_raw(&ch, live.next_offset, 64, GB18030);
        assert_eq!(next.offset, live.next_offset);
        assert_eq!(next.next_offset, raw.len() as u64);
        assert_eq!(next.text, format!("{last}\0"));
        assert_eq!(bytes.unwrap(), &raw[17 - cut..]);
        let (first, bytes) = read_window_with_raw(&ch, 0, 1, GB18030);
        assert_eq!((first.offset, first.next_offset), (0, 2));
        assert_eq!(first.text, "中");
        assert_eq!(bytes.unwrap(), &raw[..2]);
        assert_eq!(page_all_with_fallback(&ch, 1, GB18030), text);
    }
}

#[test]
fn auto_magic_lookahead_keeps_ustar_and_gif_text_independent_of_page_size() {
    let ch = OutputChannel::new(StreamEncoding::Auto, true);
    let padding = "x".repeat(253);
    ch.push("首行\n".as_bytes());
    ch.push(b"\xd6\xd0\n");
    ch.push(padding.as_bytes());
    // The second line's byte 257 coincides with the tar signature in the next line.
    ch.push(b"mustard\nGIF89a \xd6\xd0\n");
    ch.finish();
    let expected = format!("首行\n中\n{padding}mustard\nGIF89a 中\n");
    for cap in [1, 7, 257, 512] {
        assert_eq!(page_all_with_fallback(&ch, cap, GB18030), expected);
    }
}

#[test]
fn auto_signature_arrives_bytewise_at_stream_and_line_starts() {
    let magic = b"\x89PNG\r\n\x1a\n";
    for (before, decoded) in [
        (b"".as_slice(), ""),
        (b"\xd6\xd0\n", "中\n"),
        (b"\xef\xbb\xbf", ""),
    ] {
        let ch = OutputChannel::new(StreamEncoding::Auto, false);
        ch.push(before);
        let mut cursor = 0;
        let mut text = String::new();
        let mut raw = Vec::new();
        for (i, byte) in magic.iter().enumerate() {
            ch.push(std::slice::from_ref(byte));
            let (page, bytes) = read_window_with_raw(&ch, cursor, 64, GB18030);
            assert_eq!(page.offset, cursor);
            assert_eq!(
                page.next_offset,
                if i + 1 == magic.len() {
                    ch.total_bytes()
                } else {
                    before.len() as u64
                }
            );
            text.push_str(&page.text);
            raw.extend(bytes.unwrap());
            cursor = page.next_offset;
        }
        ch.finish();
        assert_eq!(text, format!("{decoded}\u{fffd}PNG\r\n\x1a\n"));
        assert_eq!(raw, [before, magic.as_slice()].concat());
    }
}

#[test]
fn auto_signature_prefix_releases_on_eof_or_mismatch() {
    let magic = b"\x89PNG\r\n\x1a\n";
    for len in 1..magic.len() {
        for eof in [true, false] {
            let ch = OutputChannel::new(StreamEncoding::Auto, false);
            ch.push(&magic[..len]);
            let (pending, _) = read_window_with_raw(&ch, 0, 64, GB18030);
            assert_eq!((pending.offset, pending.next_offset), (0, 0));
            assert!(pending.text.is_empty());
            if eof {
                ch.finish();
            } else {
                ch.push(b"X");
            }
            let (page, raw) = read_window_with_raw(&ch, 0, 64, GB18030);
            let bytes = ch.memory_head();
            assert_eq!((page.offset, page.next_offset), (0, bytes.len() as u64));
            assert_eq!(page.text, GB18030.decode_without_bom_handling(&bytes).0);
            assert_eq!(raw.unwrap(), bytes);
        }
    }
}

#[test]
fn signature_probe_respects_explicit_gb18030_and_midline_text() {
    for (encoding, bytes) in [
        (StreamEncoding::Gb18030, b"\x89PNG\r\n".as_slice()),
        (StreamEncoding::Gb18030, b"\x89PNG\r\n\x1a\n"),
        (StreamEncoding::Auto, b"name: \x89PNG\r\n"),
    ] {
        let ch = OutputChannel::new(encoding, false);
        ch.push(bytes);
        let (page, raw) = read_window_with_raw(&ch, 0, 64, GB18030);
        assert_eq!(page.text, GB18030.decode_without_bom_handling(bytes).0);
        assert_eq!(page.next_offset, bytes.len() as u64);
        assert_eq!(raw.unwrap(), bytes);
    }
}

#[test]
fn auto_binary_windows_preserve_ascii_and_raw_offsets_with_gb18030_fallback() {
    let raw = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\x01\x02\x03";
    let ch = OutputChannel::new(StreamEncoding::Auto, true);
    ch.push(raw);
    ch.finish();
    let expected = String::from_utf8_lossy(raw);
    let preview = preview::preview_head_and_tail_with_fallback(&ch, 64, false, false, GB18030);
    assert_eq!(preview.head, expected);
    assert_eq!(read_retained_tail_raw(&ch, 64, GB18030).text, expected);
    for cap in [1, 2, 6, 64] {
        let mut cursor = 0;
        let mut rebuilt = String::new();
        while cursor < ch.total_bytes() {
            let (page, captured) = read_window_with_raw(&ch, cursor, cap, GB18030);
            assert_eq!(page.offset, cursor);
            assert_eq!(
                page.next_offset,
                (cursor + cap as u64).min(ch.total_bytes())
            );
            assert_eq!(
                captured.unwrap(),
                &raw[cursor as usize..page.next_offset as usize]
            );
            rebuilt.push_str(&page.text);
            cursor = page.next_offset;
        }
        assert_eq!(rebuilt, expected);
    }
    let clean = read_window_with_fallback(&ch, Some(0), 64, false, true, GB18030);
    assert!(clean.truncated && clean.text.starts_with("[binary output omitted:"));
    assert_eq!(ch.memory_head().as_slice(), raw);

    let mixed = OutputChannel::new(StreamEncoding::Auto, true);
    mixed.push(b"\xd6\xd0\n");
    mixed.push(raw);
    mixed.push(b"\n\xd6\xd0\n");
    mixed.finish();
    let page = read_window_with_fallback(&mixed, Some(0), 64, false, false, GB18030);
    assert_eq!(page.text, format!("中\n{expected}\n中\n"));
    for cap in [1, 2, 6, 9, 10, 11, 64] {
        let mut cursor = 0;
        let mut rebuilt = String::new();
        while cursor < mixed.total_bytes() {
            let (part, _) = read_window_with_raw(&mixed, cursor, cap, GB18030);
            assert_eq!(part.offset, cursor);
            assert!(part.next_offset > cursor);
            rebuilt.push_str(&part.text);
            cursor = part.next_offset;
        }
        assert_eq!(rebuilt, page.text, "cap={cap}");
    }
}

#[test]
fn preview_and_window_collapse_progress_bars_and_guard_binary_streams_while_preserving_raw_bytes() {
    // 1. Progress bar storm: 500 bare-CR frames collapse drastically under strip_ansi: true
    //    while strip_ansi: false preserves raw lossless frames.
    let ch_cr = OutputChannel::new(StreamEncoding::Auto, true);
    let mut raw_progress = String::new();
    for pct in 0..=500 {
        raw_progress.push_str(&format!("Downloading package [{pct:03}/500]\r"));
    }
    raw_progress.push_str("Downloading package [500/500] DONE\n");
    ch_cr.push(raw_progress.as_bytes());
    ch_cr.finish();

    let clean_preview = preview_head_and_tail(&ch_cr, 4096, false, true);
    assert!(!clean_preview.head.contains('\r'));
    let tail = clean_preview.tail.as_deref().unwrap_or("");
    assert!(
        tail.contains("Downloading package [500/500] DONE"),
        "collapsed tail missing final progress frame: {tail:?}"
    );
    assert!(
        clean_preview.head.len() + tail.len() < 200,
        "expected >95% compression of CR progress storm, got head={} tail={}",
        clean_preview.head.len(),
        tail.len()
    );

    let raw_win = read_window(&ch_cr, Some(0), 256, false, false);
    assert!(
        raw_win.text.contains('\r'),
        "strip_ansi: false must preserve raw CR bytes"
    );

    // 1b. Horizontal cursor overwrite sequences (BS, CSI K/G/D/C) collapse cleanly under
    //     strip_ansi: true while strip_ansi: false retains exact raw bytes.
    let ch_cursor = OutputChannel::new(StreamEncoding::Auto, true);
    let cursor_raw =
        "Step 1 (pending)\x1b[1GStep 2\x1b[K\nLoading.....\x1b[5Ddone!\nabc\x08\x08XY\n";
    ch_cursor.push(cursor_raw.as_bytes());
    ch_cursor.finish();
    let cursor_clean = preview_head_and_tail(&ch_cursor, 4096, false, true);
    assert_eq!(cursor_clean.head, "Step 2\nLoadingdone!\naXY\n");
    let cursor_lossless = preview_head_and_tail(&ch_cursor, 4096, false, false);
    assert_eq!(cursor_lossless.head, cursor_raw);
    let cursor_win = read_window(&ch_cursor, Some(0), 4096, false, true);
    assert_eq!(cursor_win.text, "Step 2\nLoadingdone!\naXY\n");
    let cursor_win_raw = read_window(&ch_cursor, Some(0), 4096, false, false);
    assert_eq!(cursor_win_raw.text, cursor_raw);

    // 2. Binary PNG/NUL payload: strip_ansi: true emits clean placeholder + truncated: true,
    //    while strip_ansi: false still reads retained raw bytes.
    let ch_bin = OutputChannel::new(StreamEncoding::Auto, true);
    let mut bin_payload = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR".to_vec();
    bin_payload.extend_from_slice(&[0x00, 0x01, 0x02, 0x03].repeat(64));
    ch_bin.push(&bin_payload);
    ch_bin.finish();

    let bin_preview = preview_head_and_tail(&ch_bin, 4096, false, true);
    assert!(bin_preview.truncated);
    assert!(bin_preview.head.starts_with("[binary output omitted:"));
    assert!(!bin_preview.head.contains('\0'));

    let bin_win_clean = read_window(&ch_bin, Some(0), 1024, false, true);
    assert!(bin_win_clean.text.starts_with("[binary output omitted:"));
    assert!(bin_win_clean.truncated);

    let bin_win_raw = read_window(&ch_bin, Some(0), 1024, false, false);
    assert!(bin_win_raw.text.contains("PNG"));
    assert!(bin_win_raw.text.contains('\0'));

    // 3. Binary pollution appearing AFTER a clean 10 KiB text prefix must still be guarded
    //    in preview tail, paged read_window, read_retained_tail_text, and select_log_lines.
    let ch_late = OutputChannel::new(StreamEncoding::Auto, true);
    ch_late.push(&vec![b'L'; 10 * 1024]);
    ch_late.push(b"\n\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR");
    ch_late.finish();

    let late_prev = preview_head_and_tail(&ch_late, 4096, false, true);
    assert!(late_prev.head.starts_with("LLLL"));
    let late_tail = late_prev.tail.as_deref().unwrap_or("");
    assert!(
        late_tail.starts_with("[binary output omitted:"),
        "late binary tail must be guarded: {late_tail:?}"
    );
    let late_page = read_window(&ch_late, Some(10 * 1024), 1024, false, true);
    assert!(late_page.text.starts_with("[binary output omitted:"));
    assert!(late_page.next_offset > late_page.offset);
    let retained_tail = read_retained_tail_text(&ch_late, 1024, true).expect("retained tail");
    assert!(retained_tail.starts_with("[binary output omitted:"));

    let sel = crate::output::select_log_lines(
        &ch_late,
        &crate::output::LineSelectParams {
            tail_lines: Some(5),
            strip_ansi: true,
            ..crate::output::LineSelectParams::default()
        },
    );
    assert!(
        sel.text.starts_with("[binary output omitted:"),
        "select_log_lines must guard late binary lines: {:?}",
        sel.text
    );
    assert!(sel.selection_truncated);
}

#[test]
fn auto_window_preserves_gb18030_0xb0_to_0xbf_lead_bytes_and_skips_utf8_cont() {
    // 1. >64 KiB single GB18030 line whose lead bytes (0xB0..=0xB2) satisfy `(b & 0xC0) == 0x80`:
    //    lookback stops unanchored (`!anchored && probe_start > 0`), and Auto must NOT skip `0xB0..=0xBF`.
    let ch_gb = OutputChannel::new(StreamEncoding::Auto, true);
    let unit = "啊不部步本";
    let text_gb = unit.repeat(7_000);
    let (encoded_gb, _, _) = GB18030.encode(&text_gb);
    assert!(encoded_gb.len() > OUTPUT_CAP_BYTES);
    ch_gb.push(&encoded_gb);
    ch_gb.finish();

    let page_gb = read_window_with_fallback(&ch_gb, Some(69_000), 10, false, true, GB18030);
    assert_eq!(page_gb.offset, 69_000);
    assert_eq!(page_gb.text, unit);
    assert!(!page_gb.text.contains('\u{FFFD}'));

    let mid_gb = read_window_with_fallback(&ch_gb, Some(69_001), 10, false, true, GB18030);
    assert_eq!(mid_gb.offset, 69_000);
    assert_eq!(mid_gb.text, unit);

    // 1b. >128 KiB unanchored GB18030 line (`probe_start > 0 && !anchored` starting on `0xB0`)
    //     must still preserve `0xB0..=0xBF` lead bytes instead of skipping them as UTF-8 continuations.
    let ch_gb_far = OutputChannel::new(StreamEncoding::Auto, true);
    let text_gb_far = unit.repeat(14_000);
    let (encoded_gb_far, _, _) = GB18030.encode(&text_gb_far);
    ch_gb_far.push(&encoded_gb_far);
    ch_gb_far.finish();

    let far_gb = read_window_with_fallback(&ch_gb_far, Some(135_000), 10, false, true, GB18030);
    assert_eq!(far_gb.offset, 135_000);
    assert_eq!(far_gb.text, unit);
    assert!(!far_gb.text.contains('\u{FFFD}'));

    // 2. GB18030 0xB0..=0xBF bytes immediately followed by ASCII must not be eaten either.
    let ch_gb_ascii = OutputChannel::new(StreamEncoding::Auto, true);
    let mixed_gb = format!("{}啊123", "啊不".repeat(16_400));
    let (encoded_mixed, _, _) = GB18030.encode(&mixed_gb);
    let suffix_off = (encoded_mixed.len() - 5) as u64;
    ch_gb_ascii.push(&encoded_mixed);
    ch_gb_ascii.finish();

    let page_mixed =
        read_window_with_fallback(&ch_gb_ascii, Some(suffix_off), 16, false, true, GB18030);
    assert_eq!(page_mixed.offset, suffix_off);
    assert_eq!(page_mixed.text, "啊123");

    // 3. Genuine unanchored (>64 KiB) mid-codepoint UTF-8 offset still aligns cleanly.
    let ch_u8 = OutputChannel::new(StreamEncoding::Auto, true);
    ch_u8.push("中".repeat(25_000).as_bytes());
    ch_u8.finish();

    let mid_u8 = read_window_with_fallback(&ch_u8, Some(74_995), 6, false, true, GB18030);
    assert_eq!(mid_u8.offset, 74_994);
    assert_eq!(mid_u8.text, "中中");

    let tail_u8 = read_window_with_fallback(&ch_u8, Some(74_995), 6, true, true, GB18030);
    assert_eq!(tail_u8.offset, 74_997);
    assert_eq!(tail_u8.text, "中");
}

#[test]
fn tail_and_nonzero_window_read_ignore_leading_binary_prefix_while_preserving_binary_guards() {
    // 1. Binary PNG/NUL prefix followed by >1 KiB of normal multi-line text.
    let ch = OutputChannel::new(StreamEncoding::Auto, true);
    let prefix = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x01\x02\x03\n";
    let text_start = prefix.len() as u64;
    ch.push(prefix);
    for i in 0..40 {
        ch.push(
            format!("INFO line {i:03}: clean tail log output after binary header\n").as_bytes(),
        );
    }
    ch.finish();
    assert!(ch.total_bytes() > 1024);

    let head = read_window(&ch, Some(0), 512, false, true);
    assert!(
        head.text.starts_with("[binary output omitted:"),
        "offset Some(0) head read must still guard binary header: {:?}",
        head.text
    );
    assert!(head.truncated);

    let tail_default = read_window(&ch, None, 512, true, true);
    assert!(
        !tail_default.text.starts_with("[binary output omitted:"),
        "default tail snapshot must not probe byte 0: {:?}",
        tail_default.text
    );
    assert!(
        tail_default
            .text
            .contains("INFO line 039: clean tail log output")
    );

    let tail_from_tail_false = read_window(&ch, None, 512, false, true);
    assert!(
        !tail_from_tail_false
            .text
            .starts_with("[binary output omitted:"),
        "offset None with from_tail=false must also inspect tail window: {:?}",
        tail_from_tail_false.text
    );
    assert!(
        tail_from_tail_false
            .text
            .contains("INFO line 039: clean tail log output")
    );

    let after_prefix = read_window(&ch, Some(text_start), 512, false, true);
    assert!(after_prefix.text.starts_with("INFO line 000:"));

    // 2. Small pure-binary stream and large stream with NUL bytes in tail remain guarded.
    let ch_small_bin = OutputChannel::new(StreamEncoding::Auto, true);
    ch_small_bin.push(b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x01\x02\x03");
    ch_small_bin.finish();
    let small_tail = read_window(&ch_small_bin, None, 512, true, true);
    assert!(small_tail.text.starts_with("[binary output omitted:"));
    assert!(small_tail.truncated);

    let ch_tail_bin = OutputChannel::new(StreamEncoding::Auto, true);
    ch_tail_bin.push(&vec![b'T'; 2048]);
    ch_tail_bin.push(b"\n\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x01\x02\x03");
    ch_tail_bin.finish();
    let bin_tail = read_window(&ch_tail_bin, None, 512, true, true);
    assert!(bin_tail.text.starts_with("[binary output omitted:"));
    assert!(bin_tail.truncated);

    // 3. A UTF-16LE BOM selects the same decoder as an explicit override.
    let mut u16_bytes = vec![0xFF, 0xFE];
    for unit in "line0\nline1 utf16\n".encode_utf16() {
        u16_bytes.extend_from_slice(&unit.to_le_bytes());
    }
    let ch_u16 = OutputChannel::new(StreamEncoding::Auto, true);
    ch_u16.push(&u16_bytes);
    ch_u16.finish();
    let u16_auto_tail = read_window(&ch_u16, None, 512, true, true);
    assert_eq!(u16_auto_tail.text, "line0\nline1 utf16\n");
    assert_eq!(u16_auto_tail.next_offset, u16_bytes.len() as u64);
    let u16_decoded_tail = read_window_with_encoding(
        &ch_u16,
        None,
        512,
        true,
        true,
        Some(StreamEncoding::Utf16Le),
    );
    assert_eq!(u16_decoded_tail.text, "line0\nline1 utf16\n");
}

#[test]
fn utf16le_tail_ring_odd_base_and_odd_min_offset_decode_without_mojibake() {
    // 1. Live UTF-16LE stream with odd total bytes (131 B = BOM + 64 'A' + 1st byte of next char)
    //    overflowing an even 64-byte TailRing (`base = 67`, odd!): must align to 68 and emit clean 'A's.
    let mut payload = vec![0xFFu8, 0xFE];
    for unit in "A".repeat(64).encode_utf16() {
        payload.extend_from_slice(&unit.to_le_bytes());
    }
    payload.push(0x42);
    assert_eq!(payload.len(), 131);

    let ch_live = OutputChannel::with_config(ChannelConfig {
        encoding: StreamEncoding::Utf16Le,
        strip_ansi: true,
        memory_cap: 16,
        tail_capacity: 64,
        spill_cap: 0,
        spill_dir: None,
        raw_tap: None,
    });
    ch_live.push(&payload);
    let tail_live = read_retained_tail_text(&ch_live, 64, true).expect("live odd-base tail");
    assert_eq!(tail_live, "A".repeat(31));
    assert!(!tail_live.contains('\u{FFFD}'));

    // 2. Finished UTF-16LE stream with even total bytes (130 B) overflowing an odd 63-byte TailRing
    //    (`base = 67`, odd!): skips leading half-unit byte and decodes clean Chinese UTF-16LE text.
    let mut cjk_bytes = vec![0xFFu8, 0xFE];
    for unit in "中文".repeat(32).encode_utf16() {
        cjk_bytes.extend_from_slice(&unit.to_le_bytes());
    }
    assert_eq!(cjk_bytes.len(), 130);
    let ch_cjk = OutputChannel::with_config(ChannelConfig {
        encoding: StreamEncoding::Utf16Le,
        strip_ansi: true,
        memory_cap: 16,
        tail_capacity: 63,
        spill_cap: 0,
        spill_dir: None,
        raw_tap: None,
    });
    ch_cjk.push(&cjk_bytes);
    ch_cjk.finish();
    let tail_cjk = read_retained_tail_text(&ch_cjk, 128, true).expect("finished odd-base tail");
    assert_eq!(tail_cjk, format!("文{}", "中文".repeat(15)));
    assert!(!tail_cjk.contains('\u{FFFD}'));

    // 3. Tiny odd-base tail (< 2 retained bytes) yields empty page without U+FFFD replacement noise.
    let ch_tiny = OutputChannel::with_config(ChannelConfig {
        encoding: StreamEncoding::Utf16Le,
        strip_ansi: true,
        memory_cap: 4,
        tail_capacity: 1,
        spill_cap: 0,
        spill_dir: None,
        raw_tap: None,
    });
    ch_tiny.push(&payload[..10]);
    ch_tiny.finish();
    let tiny_page = read_retained_tail_raw(&ch_tiny, 64, encoding_rs::UTF_8);
    assert!(tiny_page.text.is_empty());
    assert!(!tiny_page.text.contains('\u{FFFD}'));

    // 4. Direct `dispatch_window_read` with odd `min_offset` aligns to even byte boundary cleanly.
    let mut abcd = Vec::new();
    for unit in "ABCD".encode_utf16() {
        abcd.extend_from_slice(&unit.to_le_bytes());
    }
    let opts = WindowSliceOpts {
        tail: true,
        is_final: true,
        min_offset: 3,
        fallback: encoding_rs::UTF_8,
    };
    let mut read_at = |pos: u64, len: usize| -> Vec<u8> {
        let s = (pos as usize).min(abcd.len());
        let e = s.saturating_add(len).min(abcd.len());
        abcd[s..e].to_vec()
    };
    let page = dispatch_window_read(
        StreamEncoding::Utf16Le,
        &mut read_at,
        3,
        abcd.len() as u64,
        64,
        &opts,
    );
    assert_eq!(page.offset, 4);
    assert_eq!(page.text, "CD");
    assert!(!page.text.contains('\u{FFFD}'));
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn dispatch_window_read_never_panics_and_preserves_bounds(
        data in proptest::collection::vec(any::<u8>(), 0..=256),
        enc_idx in 0u8..3,
        requested in 0u64..=300,
        min_offset in 0u64..=300,
        cap in 1usize..=128,
        tail in any::<bool>(),
        is_final in any::<bool>(),
    ) {
        let encoding = match enc_idx {
            0 => StreamEncoding::Auto,
            1 => StreamEncoding::Utf16Le,
            _ => StreamEncoding::Gb18030,
        };
        let total = data.len() as u64;
        let opts = WindowSliceOpts {
            tail,
            is_final,
            min_offset,
            fallback: GB18030,
        };
        let mut read_at = |pos: u64, len: usize| -> Vec<u8> {
            let start = (pos as usize).min(data.len());
            let end = start.saturating_add(len).min(data.len());
            data[start..end].to_vec()
        };
        let page = dispatch_window_read(encoding, &mut read_at, requested, total, cap, &opts);
        prop_assert!(page.offset <= page.next_offset);
        if requested < total && min_offset < total {
            prop_assert!(page.next_offset <= total);
            prop_assert!(page.offset >= min_offset);
        }
        if encoding == StreamEncoding::Utf16Le && page.offset < page.next_offset {
            prop_assert_eq!(page.offset % 2, 0);
        }
    }

    #[test]
    fn utf16le_dispatch_with_odd_min_offset_on_valid_utf16_emits_no_replacement_char(
        char_count in 1usize..=64,
        min_offset in 0u64..=128,
        requested in 0u64..=128,
        cap in 1usize..=64,
        tail in any::<bool>(),
    ) {
        let mut data = Vec::with_capacity(char_count * 4);
        for i in 0..char_count {
            let ch = match i % 3 {
                0 => '中',
                1 => 'A',
                _ => '🚀',
            };
            let mut buf = [0u16; 2];
            for unit in ch.encode_utf16(&mut buf) {
                data.extend_from_slice(&unit.to_le_bytes());
            }
        }
        let total = data.len() as u64;
        let opts = WindowSliceOpts {
            tail,
            is_final: true,
            min_offset,
            fallback: encoding_rs::UTF_8,
        };
        let mut read_at = |pos: u64, len: usize| -> Vec<u8> {
            let start = (pos as usize).min(data.len());
            let end = start.saturating_add(len).min(data.len());
            data[start..end].to_vec()
        };
        let page = dispatch_window_read(
            StreamEncoding::Utf16Le,
            &mut read_at,
            requested,
            total,
            cap,
            &opts,
        );
        prop_assert!(!page.text.contains('\u{FFFD}'), "got U+FFFD in {:?}", page.text);
        if page.offset < page.next_offset {
            prop_assert_eq!(page.offset % 2, 0);
            prop_assert!(page.offset >= min_offset);
            prop_assert!(page.next_offset <= total);
        }
    }
}

#[test]
fn utf16le_min_offset_mid_surrogate_skips_orphaned_low_surrogate_without_replacement() {
    let mut data = Vec::new();
    for ch in ['A', '🚀', '中'] {
        let mut buf = [0u16; 2];
        for unit in ch.encode_utf16(&mut buf) {
            data.extend_from_slice(&unit.to_le_bytes());
        }
    }
    // 'A' (0..2), '🚀' (2..6: high 2..4, low 4..6), '中' (6..8)
    let total = data.len() as u64;
    let mut read_at = |pos: u64, len: usize| -> Vec<u8> {
        let start = (pos as usize).min(data.len());
        let end = start.saturating_add(len).min(data.len());
        data[start..end].to_vec()
    };

    for tail in [false, true] {
        let page = dispatch_window_read(
            StreamEncoding::Utf16Le,
            &mut read_at,
            0,
            total,
            1,
            &WindowSliceOpts {
                tail,
                is_final: true,
                min_offset: 3, // rounds to 4 (low surrogate of '🚀')
                fallback: encoding_rs::UTF_8,
            },
        );
        assert!(
            !page.text.contains('\u{FFFD}'),
            "tail={tail} emitted U+FFFD: {page:?}"
        );
        assert_eq!(page.text, "中");
        assert_eq!(page.offset, 6);
        assert_eq!(page.next_offset, 8);
    }

    // Only an orphaned low surrogate remains between min_offset and EOF.
    let rocket: Vec<u8> = '🚀'
        .encode_utf16(&mut [0u16; 2])
        .iter()
        .flat_map(|u| u.to_le_bytes())
        .collect();
    let mut read_rocket = |pos: u64, len: usize| -> Vec<u8> {
        let start = (pos as usize).min(rocket.len());
        let end = start.saturating_add(len).min(rocket.len());
        rocket[start..end].to_vec()
    };
    for tail in [false, true] {
        let page = dispatch_window_read(
            StreamEncoding::Utf16Le,
            &mut read_rocket,
            0,
            rocket.len() as u64,
            2,
            &WindowSliceOpts {
                tail,
                is_final: true,
                min_offset: 2,
                fallback: encoding_rs::UTF_8,
            },
        );
        assert_eq!(page.text, "");
        assert_eq!(page.offset, 4);
        assert_eq!(page.next_offset, 4);
    }
}

struct SpillDirGuard(std::path::PathBuf);

impl SpillDirGuard {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("agyrs-win-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp spill dir");
        Self(dir)
    }
}

impl Drop for SpillDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn live_rendered_window_keeps_a_single_capture_boundary() {
    for first_byte in [b'x', 0] {
        let prefix = vec![first_byte; OUTPUT_CAP_BYTES / 2];
        let ch = OutputChannel::new(StreamEncoding::Auto, true);
        ch.push(&prefix);
        let barrier = std::sync::Barrier::new(2);
        let page = std::thread::scope(|scope| {
            scope.spawn(|| {
                barrier.wait();
                for _ in 0..1024 {
                    ch.push(b"x");
                }
                ch.finish_interrupted();
            });
            barrier.wait();
            read_rendered_log_window(&ch, 0, OUTPUT_CAP_BYTES, None, 0)
        });
        assert_eq!(page.readable_bytes, page.total_bytes);
        assert_eq!(page.next_offset, page.total_bytes);
        if page.total_bytes < ch.total_bytes() {
            assert!(!page.log_truncated);
        }
        if first_byte == 0 {
            assert!(page.text.starts_with("[binary output omitted:"));
        } else {
            assert_eq!(page.text.len() as u64, page.total_bytes);
            assert_eq!(page.truncated, page.log_truncated);
        }
    }
}

#[test]
fn concurrent_push_and_finish_across_multibyte_boundaries_never_emits_spurious_fffd() {
    let utf8_expected = "head-你好世界-🚀-READY\n";
    let utf8_raw = utf8_expected.as_bytes().to_vec();
    let utf8_splits = [
        "head-".len() + 1,
        "head-".len() + 2,
        "head-你好世界-".len() + 2,
    ];

    let u16_expected = "head-你好-🚀-READY\n";
    let mut u16_raw = vec![0xFFu8, 0xFE];
    for unit in u16_expected.encode_utf16() {
        u16_raw.extend_from_slice(&unit.to_le_bytes());
    }
    let u16_splits = [
        2 + "head-".encode_utf16().count() * 2 + 1,
        2 + "head-你好-".encode_utf16().count() * 2 + 2,
    ];

    let gb_expected = "head-中文🚀-READY\n";
    let gb_raw = GB18030.encode(gb_expected).0.into_owned();
    let gb_splits = ["head-".len() + 1, "head-".len() + 4 + 2];

    let cases: &[(StreamEncoding, &str, &[u8], &[usize])] = &[
        (StreamEncoding::Auto, utf8_expected, &utf8_raw, &utf8_splits),
        (StreamEncoding::Utf16Le, u16_expected, &u16_raw, &u16_splits),
        (StreamEncoding::Gb18030, gb_expected, &gb_raw, &gb_splits),
    ];

    let spill_dir = SpillDirGuard::new("conc");
    for &(encoding, expected, raw, splits) in cases {
        for (spilled, memory_cap, spill_cap, rounds) in [
            (false, 1024usize, 0u64, 48usize),
            (true, 8usize, 64 * 1024u64, 12usize),
        ] {
            for &split_at in splits {
                for round in 0..rounds {
                    let ch = OutputChannel::with_config(ChannelConfig {
                        encoding,
                        strip_ansi: false,
                        memory_cap,
                        tail_capacity: 64,
                        spill_cap,
                        spill_dir: spilled.then(|| spill_dir.0.clone()),
                        raw_tap: None,
                    });
                    ch.push(&raw[..split_at]);
                    let barrier = std::sync::Barrier::new(2);
                    let use_with_raw = !round.is_multiple_of(2);
                    let page_cap = if round.is_multiple_of(3) { 9 } else { 64 };

                    let rebuilt = std::thread::scope(|scope| {
                        let writer = scope.spawn(|| {
                            barrier.wait();
                            ch.push(&raw[split_at..]);
                            ch.finish();
                        });
                        barrier.wait();
                        let mut cursor = 0u64;
                        let mut out = String::new();
                        loop {
                            let page = if use_with_raw {
                                let (page, raw_opt) = read_window_with_raw(
                                    &ch,
                                    cursor,
                                    page_cap,
                                    ch.encoding().fallback_encoding(),
                                );
                                if let Some(captured) = raw_opt {
                                    assert_eq!(
                                        captured.len() as u64,
                                        page.next_offset.saturating_sub(page.offset)
                                    );
                                }
                                page
                            } else {
                                read_window_with_fallback(
                                    &ch,
                                    Some(cursor),
                                    page_cap,
                                    false,
                                    false,
                                    GB18030,
                                )
                            };
                            assert!(
                                !page.text.contains('\u{FFFD}'),
                                "spurious U+FFFD under concurrent push+finish (enc={encoding:?}, spilled={spilled}, split={split_at}, round={round}): {page:?}"
                            );
                            assert_eq!(
                                page.readable_bytes, page.total_bytes,
                                "uncapped page mixed two capture states (spilled={spilled}): {page:?}"
                            );
                            assert!(page.next_offset <= page.readable_bytes);
                            assert_eq!(page.offset, cursor);
                            out.push_str(&page.text);
                            let advanced = page.next_offset > cursor;
                            cursor = page.next_offset;
                            let (finished, final_total) = ch.finish_and_total_bytes();
                            if finished && cursor == final_total {
                                break;
                            }
                            if !advanced {
                                std::thread::yield_now();
                            }
                        }
                        writer.join().expect("writer thread");
                        out
                    });
                    assert_eq!(
                        rebuilt, expected,
                        "lossless mismatch (enc={encoding:?}, spilled={spilled}, split={split_at}, round={round})"
                    );
                    ch.remove_spill_file();
                }
            }
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn output_channel_spill_chunked_paging_matches_whole_decode(
        char_indices in proptest::collection::vec(0usize..10, 0..=96),
        enc_idx in 0u8..5,
        with_bom in any::<bool>(),
        memory_cap in 1usize..=24,
        chunk_sizes in proptest::collection::vec(1usize..=19, 1..=64),
        page_cap in 1usize..=37,
    ) {
        const ALPHABET: [char; 10] = ['A', ' ', '\n', 'é', '中', '文', '啊', '不', '🚀', '😀'];
        let text: String = char_indices.into_iter().map(|i| ALPHABET[i]).collect();
        let encoding = match enc_idx {
            0 => StreamEncoding::Auto,
            1 => StreamEncoding::Utf16Le,
            2 => StreamEncoding::Gb18030,
            3 => StreamEncoding::Utf16Be,
            _ => StreamEncoding::Utf16Le,
        };
        let mut raw = Vec::new();
        match encoding {
            StreamEncoding::Auto => {
                if with_bom {
                    raw.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
                }
                raw.extend_from_slice(text.as_bytes());
            }
            StreamEncoding::Utf16Le | StreamEncoding::Utf16Be => {
                let bytes = if encoding == StreamEncoding::Utf16Be {
                    u16::to_be_bytes
                } else {
                    u16::to_le_bytes
                };
                if with_bom || enc_idx >= 3 {
                    raw.extend_from_slice(&bytes(0xfeff));
                }
                raw.extend(text.encode_utf16().flat_map(bytes));
            }
            StreamEncoding::Gb18030 => {
                let (encoded, _, _) = GB18030.encode(&text);
                raw.extend_from_slice(&encoded);
            }
        }
        let encoding = if enc_idx >= 3 { StreamEncoding::Auto } else { encoding };
        let reference = crate::output::encoding::decode_bytes_with_fallback(
            &raw,
            encoding,
            true,
            GB18030,
        );
        prop_assert_eq!(&reference, &text);

        let spill_dir = SpillDirGuard::new("prop");
        let ch = OutputChannel::with_config(ChannelConfig {
            encoding,
            strip_ansi: false,
            memory_cap,
            tail_capacity: 32,
            spill_cap: 1024 * 1024,
            spill_dir: Some(spill_dir.0.clone()),
            raw_tap: None,
        });

        let mut live_cursor = 0u64;
        let mut live_rebuilt = String::new();
        let mut pushed = 0usize;
        let mut chunk_idx = 0usize;
        while pushed < raw.len() {
            let step = chunk_sizes[chunk_idx % chunk_sizes.len()];
            chunk_idx += 1;
            let end = (pushed + step).min(raw.len());
            ch.push(&raw[pushed..end]);
            pushed = end;

            loop {
                let page = read_window_with_fallback(
                    &ch,
                    Some(live_cursor),
                    page_cap,
                    false,
                    false,
                    GB18030,
                );
                prop_assert!(page.spill_error.is_none());
                prop_assert!(!page.log_truncated);
                prop_assert!(!page.text.contains(char::REPLACEMENT_CHARACTER));
                prop_assert_eq!(page.offset, live_cursor);
                if page.next_offset <= live_cursor {
                    break;
                }
                live_rebuilt.push_str(&page.text);
                live_cursor = page.next_offset;
            }
        }
        ch.finish();
        if raw.len() > memory_cap {
            prop_assert!(ch.spill_path().is_some());
        }
        while live_cursor < ch.total_bytes() {
            let page = read_window_with_fallback(
                &ch,
                Some(live_cursor),
                page_cap,
                false,
                false,
                GB18030,
            );
            prop_assert!(page.next_offset > live_cursor);
            prop_assert!(!page.text.contains(char::REPLACEMENT_CHARACTER));
            prop_assert_eq!(page.offset, live_cursor);
            live_rebuilt.push_str(&page.text);
            live_cursor = page.next_offset;
        }
        prop_assert_eq!(&live_rebuilt, &reference);

        let mut cursor = 0u64;
        let mut rebuilt = String::new();
        loop {
            let page =
                read_window_with_fallback(&ch, Some(cursor), page_cap, false, false, GB18030);
            prop_assert!(page.spill_error.is_none());
            prop_assert!(!page.log_truncated);
            prop_assert_eq!(page.offset, cursor);
            prop_assert!(page.next_offset <= page.total_bytes);
            prop_assert!(page.readable_bytes <= page.total_bytes);
            prop_assert!(!page.text.contains(char::REPLACEMENT_CHARACTER));
            if cursor < page.total_bytes {
                prop_assert!(page.next_offset > cursor);
            }
            rebuilt.push_str(&page.text);
            cursor = page.next_offset;
            let has_more = page.next_offset < page.total_bytes;
            if has_more {
                prop_assert!(page.truncated);
            } else if page.offset == 0 {
                prop_assert!(!page.truncated);
            }
            if !has_more {
                break;
            }
        }
        prop_assert_eq!(cursor, raw.len() as u64);
        prop_assert_eq!(&rebuilt, &reference);
        ch.remove_spill_file();
    }
}
