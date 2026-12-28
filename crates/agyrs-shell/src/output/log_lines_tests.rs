use super::*;
use crate::shared::limits::MAX_REGEX_LINE;

fn read_forward(channel: &OutputChannel, cursor: u64) -> LineSelectResult {
    select_log_lines(
        channel,
        &LineSelectParams {
            offset: Some(cursor),
            strip_ansi: false,
            ..LineSelectParams::default()
        },
    )
}

#[test]
fn concurrent_finish_keeps_utf16_lines_and_cursors_intact() {
    let body = "head\n中文🚀\nend文";
    let bytes: Vec<_> = body.encode_utf16().flat_map(u16::to_le_bytes).collect();
    for split in 1..bytes.len() {
        for _ in 0..8 {
            let channel = OutputChannel::new(StreamEncoding::Utf16Le, false);
            channel.push(&bytes[..split]);
            let barrier = std::sync::Barrier::new(2);
            let first = std::thread::scope(|scope| {
                scope.spawn(|| {
                    barrier.wait();
                    channel.push(&bytes[split..]);
                    channel.finish();
                });
                barrier.wait();
                read_forward(&channel, 0)
            });
            let last = read_forward(&channel, first.next_offset);
            assert!(!first.selection_truncated && !last.selection_truncated);
            assert_eq!(first.readable_bytes, first.total_bytes);
            assert!(first.total_bytes == split as u64 || first.total_bytes == bytes.len() as u64);
            assert_eq!(last.readable_bytes, bytes.len() as u64);
            assert_eq!(last.next_offset, bytes.len() as u64);
            assert_eq!(first.text + &last.text, body, "split at {split}");
        }
    }
}

proptest::proptest! {
    #![proptest_config(proptest::test_runner::Config::with_cases(64))]
    #[test]
    fn line_paging_preserves_chunked_unicode_and_terminal_partial_lines(
        chars in proptest::collection::vec(proptest::sample::select(vec!['a', '文', '🚀', '\n']), 0..48),
        chunk_size in 1..=15usize,
        wide in proptest::bool::ANY,
    ) {
        let body: String = chars.into_iter().collect();
        let (encoding, bytes) = if wide {
            (StreamEncoding::Utf16Le, body.encode_utf16().flat_map(u16::to_le_bytes).collect())
        } else {
            (StreamEncoding::Auto, body.as_bytes().to_vec())
        };
        let channel = OutputChannel::new(encoding, false);
        let mut cursor = 0;
        let mut rendered = String::new();
        for chunk in bytes.chunks(chunk_size) {
            channel.push(chunk);
            let page = read_forward(&channel, cursor);
            proptest::prop_assert!(page.text.is_empty() || page.text.ends_with('\n'));
            proptest::prop_assert!(page.next_offset >= cursor && !page.selection_truncated);
            cursor = page.next_offset;
            rendered.push_str(&page.text);
        }
        channel.finish();
        let final_page = read_forward(&channel, cursor);
        rendered.push_str(&final_page.text);
        proptest::prop_assert!(!final_page.selection_truncated);
        proptest::prop_assert_eq!(final_page.next_offset, bytes.len() as u64);
        proptest::prop_assert_eq!(rendered, body);
    }
}

#[test]
fn filters_regex_with_deduplicated_context_and_ansi_stripping() {
    let ch = OutputChannel::new(StreamEncoding::Auto, true);
    ch.push(b"line0\n\x1b[31mERR1\x1b[0m\nmid\n\x1b[31mERR2\x1b[0m\nline4\nline5\n");
    ch.finish();

    let params = LineSelectParams {
        filter_regex: Some(compile_log_pattern("ERR", false).unwrap()),
        context_lines: 1,
        max_matches: 10,
        strip_ansi: true,
        ..LineSelectParams::default()
    };
    let res = select_log_lines(&ch, &params);
    // `mid` is both trailing context of ERR1 and preceding context of ERR2 -> emitted once.
    assert_eq!(res.text, "line0\nERR1\nmid\nERR2\nline4\n");
    assert_eq!(res.match_count, 2);
    assert!(!res.selection_truncated);
    assert!(res.clipped_line_start.is_none());
}

#[test]
fn block_filter_preserves_case_mode_with_a_trailing_regex_comment() {
    let ch = channel_with(b"skip\nERROR\r\nerror\nignored\n");
    for (insensitive, expected) in [(true, "ERROR\r\nerror\n"), (false, "error\n")] {
        let re = compile_log_pattern("(?x) ^error$ # severity", insensitive).unwrap();
        let result = select_log_lines(
            &ch,
            &LineSelectParams {
                filter_regex: Some(re),
                ..LineSelectParams::default()
            },
        );
        assert_eq!(result.text, expected);
        assert_eq!(result.match_count, expected.lines().count());
    }
}

#[test]
fn tail_bytes_without_offset_selects_newest_and_sets_clipped_line_start() {
    let ch = OutputChannel::new(StreamEncoding::Auto, true);
    let prefix = "header line\n";
    let long_match = format!("MATCH_START_{}_MATCH_END\n", "z".repeat(400));
    ch.push(prefix.as_bytes());
    ch.push(long_match.as_bytes());
    ch.finish();

    let params = LineSelectParams {
        filter_regex: Some(compile_log_pattern("MATCH_START", false).unwrap()),
        tail_bytes: Some(80),
        offset: None,
        strip_ansi: true,
        ..LineSelectParams::default()
    };
    let res = select_log_lines(&ch, &params);
    assert!(res.selection_truncated);
    assert!(res.text.ends_with("MATCH_END\n"));
    assert!(!res.text.starts_with("MATCH_START"));
    // Must point to the exact original byte offset where `long_match` begins.
    assert_eq!(res.clipped_line_start, Some(prefix.len() as u64));

    // Re-reading forward from `clipped_line_start` immediately recovers the head of the line.
    let retry = select_log_lines(
        &ch,
        &LineSelectParams {
            filter_regex: None,
            tail_bytes: Some(40),
            offset: res.clipped_line_start,
            strip_ansi: true,
            ..LineSelectParams::default()
        },
    );
    assert!(retry.text.starts_with("MATCH_START_"));
}

#[test]
fn explicit_offset_zero_pages_forward_while_tail_lines_picks_newest() {
    let ch = OutputChannel::new(StreamEncoding::Auto, true);
    ch.push(b"hit1\nhit2\nhit3\nhit4\n");
    ch.finish();

    // Explicit offset Some(0) + tail_bytes -> pages forward from earliest matches!
    let fwd = select_log_lines(
        &ch,
        &LineSelectParams {
            filter_regex: Some(compile_log_pattern("hit", false).unwrap()),
            tail_bytes: Some(10),
            offset: Some(0),
            ..LineSelectParams::default()
        },
    );
    assert_eq!(fwd.text, "hit1\nhit2\n");
    assert_eq!(fwd.offset, 0);
    assert_eq!(fwd.next_offset, 10);
    assert!(fwd.selection_truncated);

    // Next page from next_offset
    let page2 = select_log_lines(
        &ch,
        &LineSelectParams {
            filter_regex: Some(compile_log_pattern("hit", false).unwrap()),
            tail_bytes: Some(10),
            offset: Some(fwd.next_offset),
            ..LineSelectParams::default()
        },
    );
    assert_eq!(page2.text, "hit3\nhit4\n");

    // tail_lines without offset selects newest lines
    let tail = select_log_lines(
        &ch,
        &LineSelectParams {
            tail_lines: Some(2),
            ..LineSelectParams::default()
        },
    );
    assert_eq!(tail.text, "hit3\nhit4\n");
    assert_eq!(tail.offset, 10);
}

#[test]
fn skips_lines_exceeding_max_regex_line() {
    let dir = std::env::temp_dir().join(format!("agyrs-longline-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let ch = OutputChannel::with_config(crate::output::channel::ChannelConfig {
        spill_dir: Some(dir.clone()),
        ..crate::output::channel::ChannelConfig::default()
    });
    let huge = "a".repeat(MAX_REGEX_LINE + 10) + "\n";
    ch.push(huge.as_bytes());
    ch.push(b"needle\n");
    ch.finish();

    let res = select_log_lines(
        &ch,
        &LineSelectParams {
            filter_regex: Some(compile_log_pattern("needle", false).unwrap()),
            ..LineSelectParams::default()
        },
    );
    assert_eq!(res.text, "needle\n");
    assert_eq!(res.long_lines_skipped, 1);
    assert_eq!(res.match_count, 1);
    assert!(res.selection_truncated);
    drop(ch);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn filters_multi_chunk_spilled_log_preserving_alignment_and_ansi() {
    let dir = std::env::temp_dir().join(format!("agyrs-multichunk-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let ch = OutputChannel::with_config(crate::output::channel::ChannelConfig {
        memory_cap: 16 * 1024,
        spill_dir: Some(dir.clone()),
        ..crate::output::channel::ChannelConfig::default()
    });

    // Split the preceding ANSI line exactly at the read boundary. The hit follows it
    // in the next block and must retain the context decoded by the line scanner.
    let noise = "noise abcdefghijklmnopqrstuvwxyz0123456789\n";
    let prefix = "\n\x1b[31mpre-hit-";
    let mut payload = noise.repeat(SCAN_CHUNK_BYTES / noise.len() + 1);
    payload.truncate(SCAN_CHUNK_BYTES - prefix.len());
    payload.push_str(prefix);
    payload.push_str("open\nNEEDLE-FINAL\x1b[0m\n");
    ch.push(payload.as_bytes());
    ch.finish();
    assert!(ch.spill_path().is_some());

    // 1. Regex filter across all chunks finds ANSI-stripped match and preserves context.
    let res = select_log_lines(
        &ch,
        &LineSelectParams {
            filter_regex: Some(compile_log_pattern("NEEDLE-FINAL", false).unwrap()),
            context_lines: 1,
            strip_ansi: true,
            ..LineSelectParams::default()
        },
    );
    assert_eq!(res.match_count, 1);
    assert_eq!(res.text, "pre-hit-open\nNEEDLE-FINAL\n");

    // 2. Starting mid-line on a non-matching line still aligns `offset` cleanly.
    // A successful reopen also clears any prior transient spill read error.
    ch.record_spill_read_error("transient read error".into());
    let mid = select_log_lines(
        &ch,
        &LineSelectParams {
            filter_regex: Some(compile_log_pattern("NEEDLE-FINAL", false).unwrap()),
            offset: Some(3),
            strip_ansi: true,
            ..LineSelectParams::default()
        },
    );
    assert_eq!(mid.offset, 3);
    assert_eq!(mid.text, "NEEDLE-FINAL\n");
    assert!(mid.spill_error.is_none());
    assert!(!mid.log_truncated && !mid.selection_truncated);

    drop(ch);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn max_matches_with_context_never_leaks_over_quota_match_into_trailing_context() {
    let cases: &[(&str, &str, &str, usize, &str)] = &[
        (
            "gap_0",
            "line0\nERR1\nERR2\nafter\n",
            "line0\nERR1\n",
            11,
            "ERR2\nafter\n",
        ),
        (
            "gap_1",
            "line0\nERR1\nmid1\nERR2\nafter\n",
            "line0\nERR1\nmid1\n",
            16,
            "ERR2\nafter\n",
        ),
        (
            "gap_2",
            "line0\nERR1\nmid1\nmid2\nERR2\nafter\n",
            "line0\nERR1\nmid1\nmid2\n",
            21,
            "ERR2\nafter\n",
        ),
        (
            "gap_5_preserves_leading_context",
            "line0\nERR1\nmid1\nmid2\ngap1\ngap2\ngap3\nERR2\nafter\n",
            "line0\nERR1\nmid1\nmid2\n",
            26,
            "gap2\ngap3\nERR2\nafter\n",
        ),
    ];

    for &(name, payload, expected_page1, expected_next, expected_page2) in cases {
        let ch = OutputChannel::new(StreamEncoding::Auto, true);
        ch.push(payload.as_bytes());
        ch.finish();

        let page1 = select_log_lines(
            &ch,
            &LineSelectParams {
                filter_regex: Some(compile_log_pattern("ERR", false).unwrap()),
                context_lines: 2,
                max_matches: 1,
                offset: Some(0),
                ..LineSelectParams::default()
            },
        );
        assert_eq!(page1.text, expected_page1, "{name}: page1 text mismatch");
        assert_eq!(page1.match_count, 1, "{name}: page1 match_count mismatch");
        assert!(
            page1.selection_truncated,
            "{name}: page1 must mark truncated"
        );
        assert_eq!(
            page1.next_offset, expected_next as u64,
            "{name}: page1 next_offset mismatch"
        );
        assert!(
            !page1.text.contains("ERR2"),
            "{name}: over-quota match must never leak into trailing context"
        );

        let page2 = select_log_lines(
            &ch,
            &LineSelectParams {
                filter_regex: Some(compile_log_pattern("ERR", false).unwrap()),
                context_lines: 2,
                max_matches: 1,
                offset: Some(page1.next_offset),
                ..LineSelectParams::default()
            },
        );
        assert_eq!(page2.text, expected_page2, "{name}: page2 text mismatch");
        assert_eq!(page2.match_count, 1, "{name}: page2 match_count mismatch");
        assert!(
            !page2.selection_truncated,
            "{name}: page2 must reach EOF cleanly"
        );
    }
}

#[test]
fn tail_max_matches_excludes_older_hits_from_leading_context() {
    for (log, context_lines, max_matches, expected) in [
        ("ERR1\nERR2\nafter\n", 1, 1, "ERR2\nafter\n"),
        (
            "ERR1\nmid\nERR2\nERR3\nafter\n",
            2,
            2,
            "mid\nERR2\nERR3\nafter\n",
        ),
        ("ERR1\nold\npre\nERR2\nafter\n", 1, 1, "pre\nERR2\nafter\n"),
    ] {
        let ch = channel_with(log.as_bytes());
        for (tail_lines, tail_bytes) in [(Some(log.lines().count()), None), (None, Some(128))] {
            let params = LineSelectParams {
                filter_regex: Some(compile_log_pattern("ERR", false).unwrap()),
                tail_lines,
                tail_bytes,
                context_lines,
                max_matches,
                ..Default::default()
            };
            let (tail, snapshot) = select_log_lines_with_snapshot(&ch, &params);
            assert_eq!(tail.match_count, max_matches, "{tail:?}");
            assert_eq!(tail.text, expected);
            assert_eq!(tail.offset, (log.len() - expected.len()) as u64);
            assert_eq!(tail.next_offset, log.len() as u64);
            assert!(tail.selection_truncated);
            assert_eq!(snapshot.unwrap().render_for_tail_bytes(64), tail);
        }
    }
}

#[test]
fn forward_selection_stops_early_on_tail_bytes_and_max_matches_over_large_log() {
    let dir = std::env::temp_dir().join(format!("agyrs-earlystop-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();

    // 1. Sentinel oversized line at the end proves early stop skips scanning trailing chunks.
    let ch_probe = OutputChannel::with_config(crate::output::channel::ChannelConfig {
        memory_cap: 16 * 1024,
        spill_dir: Some(dir.clone()),
        ..crate::output::channel::ChannelConfig::default()
    });
    for i in 0..5500 {
        let line = if i < 20 {
            format!("HIT_{i:04} alpha beta gamma delta\n")
        } else {
            format!("noise_{i:05} abcdefghijklmnopqrstuvwxyz0123456789\n")
        };
        ch_probe.push(line.as_bytes());
    }
    let huge_sentinel = "x".repeat(MAX_REGEX_LINE + 16) + "\n";
    ch_probe.push(huge_sentinel.as_bytes());
    ch_probe.finish();
    assert!(ch_probe.spill_path().is_some());

    let by_matches = select_log_lines(
        &ch_probe,
        &LineSelectParams {
            filter_regex: Some(compile_log_pattern("HIT_", false).unwrap()),
            max_matches: 3,
            offset: Some(0),
            ..LineSelectParams::default()
        },
    );
    assert_eq!(by_matches.match_count, 3);
    assert!(by_matches.selection_truncated);
    assert_eq!(
        by_matches.long_lines_skipped, 0,
        "max_matches early stop must not scan trailing sentinel chunk"
    );
    assert!(by_matches.text.contains("HIT_0002") && !by_matches.text.contains("HIT_0003"));

    let by_bytes = select_log_lines(
        &ch_probe,
        &LineSelectParams {
            tail_bytes: Some(128),
            offset: Some(0),
            ..LineSelectParams::default()
        },
    );
    assert!(by_bytes.selection_truncated);
    assert_eq!(
        by_bytes.long_lines_skipped, 0,
        "tail_bytes early stop must not scan trailing sentinel chunk"
    );
    assert!(by_bytes.next_offset < 256);

    // 2. Full forward pagination across 5200 lines reconstructs all lines and all matches cleanly.
    let ch_full = OutputChannel::with_config(crate::output::channel::ChannelConfig {
        memory_cap: 16 * 1024,
        spill_dir: Some(dir.clone()),
        ..crate::output::channel::ChannelConfig::default()
    });
    let mut expected_all = String::new();
    let mut expected_hits = String::new();
    for i in 0..5200 {
        let line = if i % 26 == 0 {
            let l = format!("HIT_{:04} payload_line_{i:04}\n", i / 26);
            expected_hits.push_str(&l);
            l
        } else {
            format!("row_{i:04} steady_log_padding_text\n")
        };
        expected_all.push_str(&line);
    }
    ch_full.push(expected_all.as_bytes());
    ch_full.finish();

    let mut cursor = 0u64;
    let mut reconstructed_hits = String::new();
    let mut total_hits = 0usize;
    while cursor < ch_full.total_bytes() {
        let page = select_log_lines(
            &ch_full,
            &LineSelectParams {
                filter_regex: Some(compile_log_pattern("HIT_", false).unwrap()),
                max_matches: 50,
                offset: Some(cursor),
                ..LineSelectParams::default()
            },
        );
        assert!(page.next_offset > cursor);
        reconstructed_hits.push_str(&page.text);
        total_hits += page.match_count;
        cursor = page.next_offset;
    }
    assert_eq!(total_hits, 200);
    assert_eq!(reconstructed_hits, expected_hits);

    let mut byte_cursor = 0u64;
    let mut reconstructed_all = String::new();
    while byte_cursor < ch_full.total_bytes() {
        let page = select_log_lines(
            &ch_full,
            &LineSelectParams {
                tail_bytes: Some(8192),
                offset: Some(byte_cursor),
                ..LineSelectParams::default()
            },
        );
        assert!(page.next_offset > byte_cursor);
        reconstructed_all.push_str(&page.text);
        byte_cursor = page.next_offset;
    }
    assert_eq!(reconstructed_all, expected_all);

    drop(ch_probe);
    drop(ch_full);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn block_prefilter_handles_overlong_lines_bare_cr_case_insensitive_and_cross_chunk_context() {
    let ch = OutputChannel::with_config(crate::output::channel::ChannelConfig {
        memory_cap: 2 * SCAN_CHUNK_BYTES,
        ..crate::output::channel::ChannelConfig::default()
    });
    ch.push(b"pre-1\npre-2\nfoo\rbar match line\npost-1\npost-2\n");
    // A skipped line must be reported even when a later block can use the prefilter.
    let mut overlong = vec![b'x'; MAX_REGEX_LINE + 32];
    overlong.push(b'\n');
    ch.push(&overlong);
    let filler = b"normal filler line\n";
    ch.push(&filler.repeat(SCAN_CHUNK_BYTES / filler.len() + 1));
    ch.push(b"ctx-a\r\nctx-b\r\nANCHOR_END\r\nctx-c\r\n");
    ch.finish();

    // 1. Bare `\r` inside line matched by `.` under raw mode (`strip_ansi: false`) must not be missed by CRLF prefilter.
    let res_dot = select_log_lines(
        &ch,
        &LineSelectParams {
            filter_regex: Some(compile_log_pattern("foo.bar", false).unwrap()),
            context_lines: 2,
            strip_ansi: false,
            ..LineSelectParams::default()
        },
    );
    assert_eq!(res_dot.match_count, 1);
    assert_eq!(res_dot.long_lines_skipped, 1);
    assert!(res_dot.selection_truncated);
    assert!(
        res_dot
            .text
            .contains("pre-1\npre-2\nfoo\rbar match line\npost-1\npost-2\n")
    );

    // 2. Case-insensitive `$` anchor on CRLF line.
    let res_ci = select_log_lines(
        &ch,
        &LineSelectParams {
            filter_regex: Some(compile_log_pattern("^anchor_end$", true).unwrap()),
            context_lines: 1,
            ..LineSelectParams::default()
        },
    );
    assert_eq!(res_ci.match_count, 1);
    assert_eq!(res_ci.long_lines_skipped, 1);
    assert!(res_ci.text.contains("ctx-b\r\nANCHOR_END\r\nctx-c\r\n"));

    // 3. Cross-line ANSI state preserved with zero-alloc preceding context ring.
    let ansi_ch = OutputChannel::new(StreamEncoding::Auto, true);
    ansi_ch.push(
        b"plain-0\n\x1b]0;open-osc\nstill-hidden\x07visible-ctx\n\x1b[31mTARGET_HIT\x1b[0m\npost-hit\n",
    );
    ansi_ch.finish();
    let res_ansi = select_log_lines(
        &ansi_ch,
        &LineSelectParams {
            filter_regex: Some(compile_log_pattern("^TARGET_HIT$", false).unwrap()),
            context_lines: 2,
            strip_ansi: true,
            ..LineSelectParams::default()
        },
    );
    assert_eq!(res_ansi.match_count, 1);
    assert_eq!(res_ansi.text, "visible-ctx\nTARGET_HIT\npost-hit\n");

    // 4. Combined inline flags disabling multiline (`(?i-m)^...`, `(?s-m)^...`, `(?-im)^...`)
    // must bypass BlockPrefilter so matches on later lines are never silently skipped.
    for pat in [
        "(?i-m)^anchor_end$",
        "(?s-m)^ANCHOR_END$",
        "(?-im)^ANCHOR_END$",
    ] {
        let re = compile_log_pattern(pat, false).unwrap();
        assert!(
            super::BlockPrefilter::from_regex(&re).is_none(),
            "inline -m flag pattern {pat} must bypass block prefilter"
        );
        let res = select_log_lines(
            &ch,
            &LineSelectParams {
                filter_regex: Some(re),
                ..LineSelectParams::default()
            },
        );
        assert_eq!(
            res.match_count, 1,
            "pattern {pat} must still match the later block"
        );
        assert!(res.text.contains("ANCHOR_END"));
    }
}

#[test]
fn block_prefilter_terminates_cleanly_on_empty_matching_regexes() {
    let ch = OutputChannel::new(StreamEncoding::Auto, true);
    ch.push(b"alpha\n\nbeta\nERR line\ngamma\n");
    ch.finish();

    for (pat, expected_matches) in [(".*", 5), ("^$", 1), ("$", 5), ("^", 5), ("ERR|", 5)] {
        let re = compile_log_pattern(pat, false).expect("compile regex");
        let res = select_log_lines(
            &ch,
            &LineSelectParams {
                filter_regex: Some(re),
                ..LineSelectParams::default()
            },
        );
        assert_eq!(
            res.match_count, expected_matches,
            "empty-matching pattern {pat:?} must terminate with exact match count"
        );
    }
}

fn channel_with(bytes: &[u8]) -> OutputChannel {
    let ch = OutputChannel::new(StreamEncoding::Auto, true);
    ch.push(bytes);
    ch.finish();
    ch
}

fn collect_rendered_pages(ch: &OutputChannel, mut params: LineSelectParams) -> (String, usize) {
    let mut position = (params.offset.unwrap_or_default(), 0);
    let mut text = String::new();
    let mut matches = 0;
    while position.0 < ch.total_bytes() {
        params.offset = Some(position.0);
        let page = select_log_lines_from(ch, &params, position.1);
        let next = (
            page.next_offset,
            page.next_visible_offset.unwrap_or_default(),
        );
        assert!(next > position, "stalled at {position:?}: {page:?}");
        assert!(page.text.len() <= params.tail_bytes.unwrap().max(4));
        text.push_str(&page.text);
        matches += page.match_count;
        position = next;
    }
    assert_eq!(position, (ch.total_bytes(), 0));
    (text, matches)
}

#[test]
fn rendered_pages_preserve_visible_characters_and_line_endings_at_tiny_budgets() {
    let input = concat!(
        "ignored\n",
        "old\rERR中文🚀\r\n",
        "ERR\x1b[40C!\n",
        "obsolete\x1b[1GERRx\x08界\x1b[K\n",
        "old\rERR末尾",
    );
    let expected = format!("ERR中文🚀\r\nERR{}!\nERR界\nERR末尾", " ".repeat(40));
    for encoding in [StreamEncoding::Auto, StreamEncoding::Utf16Le] {
        let bytes = if encoding == StreamEncoding::Utf16Le {
            input.encode_utf16().flat_map(u16::to_le_bytes).collect()
        } else {
            input.as_bytes().to_vec()
        };
        let ch = channel_with(&bytes);
        let params = LineSelectParams {
            offset: Some(0),
            encoding: Some(encoding),
            filter_regex: Some(compile_log_pattern("^ERR", false).unwrap()),
            ..Default::default()
        };
        let whole = select_log_lines(&ch, &params);
        assert_eq!(whole.text, expected);
        assert_eq!(whole.match_count, 4);
        for budget in [1, 2, 3, 4, 7, 13, 41] {
            let (text, matches) = collect_rendered_pages(
                &ch,
                LineSelectParams {
                    tail_bytes: Some(budget),
                    ..params.clone()
                },
            );
            assert_eq!(text, whole.text, "{encoding:?}, budget={budget}");
            assert_eq!(matches, whole.match_count);
        }
    }
}

#[test]
fn long_rendered_context_and_snapshot_resume_from_the_same_raw_line() {
    let prefix = "ignore this line\n";
    let context = "警告🚀".repeat(2400);
    let error = "error detail ".repeat(1200);
    let input =
        format!("{prefix}old\r{context}\nold\r\x1b[2KERR {error}END\r\nold\rafter\nignored\n");
    let ch = channel_with(input.as_bytes());
    let params = LineSelectParams {
        offset: Some(prefix.len() as u64),
        filter_regex: Some(compile_log_pattern("^ERR .*END$", false).unwrap()),
        context_lines: 1,
        tail_bytes: Some(OUTPUT_CAP_BYTES),
        ..Default::default()
    };
    let (whole, snapshot) = select_log_lines_with_snapshot(&ch, &params);
    assert_eq!(whole.text, format!("{context}\nERR {error}END\r\nafter\n"));
    let small = LineSelectParams {
        tail_bytes: Some(257),
        ..params
    };
    let first = select_log_lines(&ch, &small);
    assert_eq!(first.next_offset, prefix.len() as u64);
    assert_eq!(first.next_visible_offset, Some(first.text.len()));
    assert_eq!(snapshot.unwrap().render_for_tail_bytes(257), first);
    assert_eq!(collect_rendered_pages(&ch, small), (whole.text, 1));
}

#[test]
fn random_utf16_offset_preserves_the_aligned_render_origin_across_pages() {
    let prefix = "older\nignored\rERR";
    let input = format!("{prefix}你好🚀\x1b[K\r\n");
    let bytes: Vec<_> = input.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let ch = channel_with(&bytes);
    let origin = (prefix.encode_utf16().count() * 2) as u64;
    let params = LineSelectParams {
        offset: Some(origin + 1),
        encoding: Some(StreamEncoding::Utf16Le),
        tail_bytes: Some(1),
        ..Default::default()
    };
    let first = select_log_lines(&ch, &params);
    assert_eq!(first.text, "你");
    assert_eq!(first.offset, origin);
    assert_eq!(first.next_offset, origin);
    assert_eq!(first.next_visible_offset, Some("你".len()));
    let aligned = LineSelectParams {
        offset: Some(origin),
        ..params
    };
    assert_eq!(collect_rendered_pages(&ch, aligned).0, "你好🚀\r\n");
}

#[test]
fn random_progress_offsets_restore_csi_and_osc_before_rendering_the_suffix() {
    for (prefix, rest) in [
        ("old\r\x1b[3", "1mERR中\x1b[0m\r\n"),
        ("old\r\x1b]0;hi", "dden\x07ERR中\r\n"),
        ("\x1b]0;open\nstill\rhi", "dden\x1b\\ERR中\r\n"),
    ] {
        let input = format!("{prefix}{rest}");
        for encoding in [StreamEncoding::Auto, StreamEncoding::Utf16Le] {
            let wide = encoding == StreamEncoding::Utf16Le;
            let (bytes, origin) = if wide {
                let bytes = input.encode_utf16().flat_map(u16::to_le_bytes).collect();
                (bytes, prefix.encode_utf16().count() * 2)
            } else {
                (input.as_bytes().to_vec(), prefix.len())
            };
            let ch = channel_with(&bytes);
            let params = LineSelectParams {
                offset: Some(origin as u64 + u64::from(wide)),
                encoding: Some(encoding),
                filter_regex: Some(compile_log_pattern("^ERR中$", false).unwrap()),
                tail_bytes: Some(2),
                ..Default::default()
            };
            let first = select_log_lines(&ch, &params);
            assert_eq!(first.text, "ER", "{prefix:?} {encoding:?}");
            assert_eq!(
                (first.offset, first.next_offset),
                (origin as u64, origin as u64)
            );
            assert_eq!(first.next_visible_offset, Some(2));
            let aligned = LineSelectParams {
                offset: Some(first.offset),
                ..params
            };
            assert_eq!(
                collect_rendered_pages(&ch, aligned),
                ("ERR中\r\n".into(), 1)
            );
        }
    }
}

#[test]
fn plain_match_counts_once_across_body_and_newline_cursors_and_snapshot_refits() {
    let ch = channel_with(b"ERR 7\nERR 8\n");
    let params = LineSelectParams {
        filter_regex: Some(compile_log_pattern("^ERR [78]$", false).unwrap()),
        offset: Some(0),
        tail_bytes: Some(5),
        max_matches: 1,
        ..Default::default()
    };
    let first = select_log_lines(&ch, &params);
    assert_eq!(first.text, "ERR 7");
    assert_eq!(first.match_count, 1);
    assert_eq!(first.next_offset, 5);
    assert_eq!(first.next_visible_offset, None);
    let resume = LineSelectParams {
        offset: Some(first.next_offset),
        tail_bytes: Some(7),
        ..params.clone()
    };
    let (both, snapshot) = select_log_lines_with_snapshot(&ch, &resume);
    assert_eq!(both.text, "\nERR 8\n");
    assert_eq!(both.match_count, 1);
    let newline = snapshot.unwrap().render_for_tail_bytes(1);
    assert_eq!(newline.text, "\n");
    assert_eq!(newline.match_count, 0);
    assert_eq!(newline.next_offset, 6);
    for budget in [1, 2, 3, 5] {
        let small = LineSelectParams {
            tail_bytes: Some(budget),
            ..params.clone()
        };
        assert_eq!(
            collect_rendered_pages(&ch, small),
            ("ERR 7\nERR 8\n".into(), 2)
        );
    }
}

#[test]
fn dense_progress_is_one_visible_line_for_filter_context_tail_and_snapshot() {
    let frames = "obsolete\r".repeat(MAX_REGEX_LINE / 9 + 1);
    let input = format!("{frames}\x1b[32m准备就绪\x1b[0m\r   \r\nERR 7\n");
    let ch = channel_with(input.as_bytes());
    let params = LineSelectParams {
        filter_regex: Some(compile_log_pattern("^ERR 7$|obsolete", false).unwrap()),
        offset: Some(0),
        context_lines: 1,
        ..Default::default()
    };
    let (whole, snapshot) = select_log_lines_with_snapshot(&ch, &params);
    assert_eq!(whole.text, "准备就绪\r\nERR 7\n");
    assert_eq!(whole.match_count, 1);
    assert_eq!(whole.long_lines_skipped, 0);
    assert!(!whole.selection_truncated);
    let small = LineSelectParams {
        tail_bytes: Some(5),
        ..params.clone()
    };
    let first = select_log_lines(&ch, &small);
    assert_eq!(first.next_offset, 0);
    assert_eq!(first.next_visible_offset, Some("准".len()));
    assert_eq!(snapshot.unwrap().render_for_tail_bytes(5), first);
    assert_eq!(collect_rendered_pages(&ch, small), (whole.text, 1));

    let tail = select_log_lines(
        &ch,
        &LineSelectParams {
            tail_lines: Some(2),
            tail_bytes: Some(10),
            filter_regex: Some(compile_log_pattern("^准备就绪$", false).unwrap()),
            ..Default::default()
        },
    );
    assert_eq!(tail.text, "就绪\r\n");
    assert_eq!(tail.clipped_line_start, Some(0));
    assert_eq!(tail.match_count, 1);
    let raw = select_log_lines(
        &ch,
        &LineSelectParams {
            strip_ansi: false,
            ..params
        },
    );
    assert_eq!(raw.long_lines_skipped, 1);
    assert!(raw.selection_truncated);
}

#[test]
fn spilled_progress_crosses_the_raw_cap_and_resumes_inside_the_last_escape() {
    let frames = "obsolete\r".repeat(MAX_RAW_LINE_BYTES / 9 + 40);
    let prefix = format!("{frames}\x1b]0;hi");
    let ch = OutputChannel::new(StreamEncoding::Auto, true);
    ch.push(prefix.as_bytes());
    ch.push(b"dden\x07\x1b[2KERR\x1b[3C");
    ch.push("完\x1b[K".as_bytes());
    let params = LineSelectParams {
        offset: Some(0),
        filter_regex: Some(compile_log_pattern("^ERR   完$", false).unwrap()),
        ..Default::default()
    };
    let open = select_log_lines(&ch, &params);
    assert_eq!((open.text.as_str(), open.next_offset), ("", 0));
    ch.finish();
    assert!(ch.spill_path().is_some());
    let whole = select_log_lines(&ch, &params);
    assert_eq!(whole.text, "ERR   完");
    assert_eq!(whole.long_lines_skipped, 0);
    assert_eq!(whole.next_offset, ch.total_bytes());
    assert_eq!(whole.match_count, 1);
    let partial = LineSelectParams {
        offset: Some(prefix.len() as u64),
        tail_bytes: Some(4),
        ..params
    };
    assert_eq!(collect_rendered_pages(&ch, partial), (whole.text, 1));
    ch.remove_spill_file();
}

#[test]
fn wide_progress_carries_cursor_cells_over_aligned_chunks_and_preserves_crlf() {
    // The low byte of 不 is 0x0D. Only an aligned CR code unit can end a block.
    let frames = "ABCDE\r不\r".repeat(MAX_RAW_LINE_BYTES / 16);
    let input = format!("{frames}不\x1b[1D完\r\n");
    let bytes: Vec<_> = input.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let ch = OutputChannel::new(StreamEncoding::Utf16Le, true);
    ch.push(&bytes);
    ch.finish();
    let params = LineSelectParams {
        offset: Some(0),
        tail_bytes: Some(5),
        filter_regex: Some(compile_log_pattern("^完BCDE$", false).unwrap()),
        ..Default::default()
    };
    assert_eq!(
        collect_rendered_pages(&ch, params),
        ("完BCDE\r\n".into(), 1)
    );
    ch.remove_spill_file();
}

#[test]
fn cursor_erase_keeps_long_real_text_and_end_anchor_across_progress_pages() {
    let expected = format!("{}END\r\n", "界".repeat(17_000));
    for frames in ["old\r".to_owned(), "busy\r".repeat(MAX_REGEX_LINE / 5 + 1)] {
        let ch = channel_with(format!("{frames}\x1b[2K{expected}").as_bytes());
        let params = LineSelectParams {
            offset: Some(0),
            filter_regex: Some(compile_log_pattern("END$", false).unwrap()),
            tail_bytes: Some(OUTPUT_CAP_BYTES),
            ..Default::default()
        };
        let whole = select_log_lines(&ch, &params);
        assert_eq!(whole.match_count, 1);
        assert_eq!(whole.long_lines_skipped, 0);
        assert_eq!(whole.text, expected);
        let pages = LineSelectParams {
            tail_bytes: Some(32 * 1024),
            ..params
        };
        assert_eq!(collect_rendered_pages(&ch, pages), (whole.text, 1));
    }
}

#[test]
fn cursor_frames_honor_the_utf16_limit_and_report_expanded_overflow() {
    let params = LineSelectParams {
        tail_lines: Some(1),
        tail_bytes: Some(8),
        filter_regex: Some(compile_log_pattern("END$", false).unwrap()),
        ..Default::default()
    };
    // CSI and SGR bytes are not real columns. A supplementary character costs two units.
    let exact = format!(
        "old\r\x1b[2K\x1b[32m{}🚀END\x1b[0m\n",
        "x".repeat(MAX_REGEX_LINE - 5)
    );
    let page = select_log_lines(&channel_with(exact.as_bytes()), &params);
    assert_eq!(page.text, "🚀END\n");
    assert_eq!(page.match_count, 1);
    assert_eq!(page.long_lines_skipped, 0);

    for input in [
        exact.replace("🚀", "x🚀"),
        format!("\x1b[999999C{}END\n", "x".repeat(MAX_REGEX_LINE - 10_000)),
    ] {
        let page = select_log_lines(&channel_with(input.as_bytes()), &params);
        assert_eq!(page.long_lines_skipped, 1);
        assert!(page.selection_truncated);
        assert_eq!(page.match_count, 0);
        assert!(page.text.is_empty());
    }
}

#[test]
fn progress_does_not_hide_oversized_frames_or_count_osc_payload_as_redraws() {
    let huge = "x".repeat(MAX_REGEX_LINE + 1);
    let hidden = "redraw\r".repeat(MAX_REGEX_LINE / 7 + 1);
    let input =
        format!("{huge}\r\nshort\r\x1b[2K{huge}\n{huge}\rshort\n\x1b]0;{hidden}\x07hidden\nOK\n");
    let ch = channel_with(input.as_bytes());
    let page = select_log_lines(&ch, &LineSelectParams::default());
    assert_eq!(page.text, "OK\n");
    assert_eq!(page.long_lines_skipped, 4);
    assert!(page.selection_truncated);
    assert_eq!(page.next_offset, ch.total_bytes());
    ch.remove_spill_file();
}

#[test]
fn ansi_block_fast_path_matches_exact_selection_with_context_and_osc_fallback() {
    let mut payload = String::new();
    for i in 0..2000 {
        if i == 500 || i == 1500 {
            payload.push_str(&format!("\x1b[31;1mERROR\x1b[0m: failure #{i} 中文\n"));
        } else {
            payload.push_str(&format!("\x1b[32mCompiling\x1b[0m crate_{i:04} v0.1.0\n"));
        }
    }
    let ch = channel_with(payload.as_bytes());
    let re = compile_log_pattern("ERROR: failure #\\d+", false).expect("compile");
    let res = select_log_lines(
        &ch,
        &LineSelectParams {
            filter_regex: Some(re),
            context_lines: 1,
            max_matches: 10,
            strip_ansi: true,
            ..LineSelectParams::default()
        },
    );
    assert_eq!(res.match_count, 2);
    assert!(res.text.contains(
        "Compiling crate_0499 v0.1.0\nERROR: failure #500 中文\nCompiling crate_0501 v0.1.0\n"
    ));
    assert!(res.text.contains(
        "Compiling crate_1499 v0.1.0\nERROR: failure #1500 中文\nCompiling crate_1501 v0.1.0\n"
    ));
    assert!(!res.text.contains('\x1b'));

    // Cross-line OSC sequence falls back cleanly to exact per-line ANSI state tracking.
    let osc_payload =
        "\x1b]0;title line 1\nhidden line 2\x07visible\n\x1b[31mERROR\x1b[0m: after osc\n";
    let osc_ch = channel_with(osc_payload.as_bytes());
    let osc_res = select_log_lines(
        &osc_ch,
        &LineSelectParams {
            filter_regex: Some(compile_log_pattern("ERROR: after osc|hidden", false).unwrap()),
            strip_ansi: true,
            ..LineSelectParams::default()
        },
    );
    assert_eq!(osc_res.match_count, 1);
    assert_eq!(osc_res.text, "ERROR: after osc\n");
}

#[test]
fn tail_selection_snapshot_matches_fresh_select_log_lines_across_budgets() {
    let mut payload = String::new();
    for i in 0..400 {
        payload.push_str(&format!(
            "\x1b[33mWARN\x1b[0m #{i:03}: payload-中文-item-{:04}\n",
            i * 7
        ));
    }
    let ch = channel_with(payload.as_bytes());
    let re = compile_log_pattern("WARN #\\d+", false).expect("compile");
    let base_params = LineSelectParams {
        filter_regex: Some(re),
        tail_bytes: Some(8192),
        context_lines: 1,
        max_matches: 100,
        offset: None,
        strip_ansi: true,
        tail_lines: None,
        encoding: None,
    };
    let (base_res, snap) = select_log_lines_with_snapshot(&ch, &base_params);
    let snap = snap.expect("from_end selection must yield TailSelectionSnapshot");
    assert_eq!(snap.render_for_tail_bytes(8192), base_res);

    for budget in [1, 16, 48, 64, 150, 512, 1500, 4096] {
        let fresh = select_log_lines(
            &ch,
            &LineSelectParams {
                tail_bytes: Some(budget),
                ..base_params.clone()
            },
        );
        let cached = snap.render_for_tail_bytes(budget);
        assert_eq!(
            cached, fresh,
            "TailSelectionSnapshot must match fresh select_log_lines for budget={budget}"
        );
    }
}

#[test]
fn tail_selection_snapshot_forward_handles_multibyte_line_over_1_byte_budget() {
    let ch = channel_with("中\n中\n".as_bytes());
    let re = compile_log_pattern("中", false).expect("compile");
    let params = LineSelectParams {
        filter_regex: Some(re),
        tail_bytes: None,
        context_lines: 0,
        max_matches: 10,
        offset: Some(0),
        strip_ansi: true,
        tail_lines: None,
        encoding: None,
    };
    let (base, snap) = select_log_lines_with_snapshot(&ch, &params);
    assert_eq!(base.text, "中\n中\n");
    let snap = snap.expect("forward filtered selection must yield TailSelectionSnapshot");

    let fresh_one = select_log_lines(
        &ch,
        &LineSelectParams {
            tail_bytes: Some(1),
            ..params
        },
    );
    let cached_one = snap.render_for_tail_bytes(1);
    assert_eq!(cached_one, fresh_one);
    assert!(cached_one.selection_truncated);
    assert_eq!(cached_one.text, "中");
}

#[test]
fn select_log_lines_from_nonzero_offset_ignores_leading_binary_header_and_redecodes_encoding() {
    let mut payload = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x01\x02\x03\n".to_vec();
    let text_start = payload.len() as u64;
    payload.extend_from_slice(b"INFO: startup ok\nERROR: clean text after binary prefix\n");
    let ch = channel_with(&payload);

    // Reading from byte 0 still guards the binary header.
    let at_zero = select_log_lines(
        &ch,
        &LineSelectParams {
            filter_regex: Some(compile_log_pattern("ERROR", false).expect("compile")),
            offset: Some(0),
            strip_ansi: true,
            ..LineSelectParams::default()
        },
    );
    assert!(at_zero.text.starts_with("[binary output omitted:"));

    // Reading from `offset > 0` past the binary prefix probes the requested window (never byte 0).
    let after_prefix = select_log_lines(
        &ch,
        &LineSelectParams {
            filter_regex: Some(compile_log_pattern("ERROR", false).expect("compile")),
            offset: Some(text_start),
            strip_ansi: true,
            ..LineSelectParams::default()
        },
    );
    assert_eq!(after_prefix.match_count, 1);
    assert_eq!(after_prefix.text, "ERROR: clean text after binary prefix\n");

    // `tail_lines` at the clean tail also avoids falsely rejecting due to byte-0 binary prefix.
    let tail = select_log_lines(
        &ch,
        &LineSelectParams {
            tail_lines: Some(1),
            strip_ansi: true,
            ..LineSelectParams::default()
        },
    );
    assert_eq!(tail.text, "ERROR: clean text after binary prefix\n");

    // On-demand encoding override decodes retained UTF-16LE bytes captured under `Auto`.
    let mut u16_bytes = vec![0xFF, 0xFE];
    for unit in "alpha ok\nFATAL: utf16 hit\n".encode_utf16() {
        u16_bytes.extend_from_slice(&unit.to_le_bytes());
    }
    let ch_u16 = channel_with(&u16_bytes);
    let filtered = select_log_lines(
        &ch_u16,
        &LineSelectParams {
            filter_regex: Some(compile_log_pattern("FATAL", false).expect("compile")),
            strip_ansi: true,
            encoding: Some(StreamEncoding::Utf16Le),
            ..LineSelectParams::default()
        },
    );
    assert_eq!(filtered.match_count, 1);
    assert_eq!(filtered.text, "FATAL: utf16 hit\n");
}
