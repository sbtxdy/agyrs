use super::*;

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

    // Push > 600 KiB across multiple 256 KiB scan chunks, with an unclosed ANSI sequence spanning lines.
    let mut payload = String::new();
    for i in 0..12_000 {
        if i == 11_998 {
            payload.push_str("\x1b[31mpre-hit-open\n");
        } else if i == 11_999 {
            payload.push_str("NEEDLE-FINAL\x1b[0m\n");
        } else {
            payload.push_str(&format!(
                "noise-{i:05} abcdefghijklmnopqrstuvwxyz0123456789\n"
            ));
        }
    }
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
        memory_cap: 1024 * 1024,
        ..crate::output::channel::ChannelConfig::default()
    });
    // Emit > 512 KiB so the block prefilter spans multiple 512 KiB chunks.
    for i in 0..8_500 {
        if i == 4_200 {
            ch.push(b"pre-1\npre-2\nfoo\rbar match line\npost-1\npost-2\n");
        } else if i == 6_000 {
            // Overlong (> MAX_REGEX_LINE) non-matching line must still be counted in `long_lines_skipped`.
            let mut overlong = vec![b'x'; MAX_REGEX_LINE + 32];
            overlong.push(b'\n');
            ch.push(&overlong);
        } else if i == 7_000 {
            ch.push(b"ctx-a\r\nctx-b\r\nANCHOR_END\r\nctx-c\r\n");
        } else {
            ch.push(
                format!("normal filler line {i:06} with padding payload abcdefghijklmnop\n")
                    .as_bytes(),
            );
        }
    }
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
            crate::output::log_lines_fast::BlockPrefilter::from_regex(&re).is_none(),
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
            "pattern {pat} must still match line 7000"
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
