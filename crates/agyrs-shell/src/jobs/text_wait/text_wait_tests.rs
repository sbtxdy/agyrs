use super::*;
use crate::jobs::registry::{OutputSnapshot, wait_for_job_event_since};
use crate::output::{ChannelConfig, StreamEncoding};
use crate::shared::limits::MAX_REGEX_LINE;
use encoding_rs::GB18030;
use scanner::CONTEXT_UTF16_UNITS;
use std::time::Duration;
use wait_loop::run_wait_loop_with;

async fn wait_channels_event(
    stdout: &OutputChannel,
    stderr: &OutputChannel,
    wait_ms: u64,
    cancel: CancellationToken,
    observed: OutputSnapshot,
) {
    let is_running = || !stdout.is_finished() || !stderr.is_finished();
    if wait_ms == 0 || cancel.is_cancelled() || !is_running() {
        return;
    }
    let out_notified = observed.watch_stdout.then(|| stdout.notified());
    let err_notified = observed.watch_stderr.then(|| stderr.notified());
    tokio::pin!(out_notified);
    tokio::pin!(err_notified);
    if let Some(n) = out_notified.as_mut().as_pin_mut() {
        n.enable();
    }
    if let Some(n) = err_notified.as_mut().as_pin_mut() {
        n.enable();
    }
    if !is_running() || cancel.is_cancelled() || observed.has_changed(stdout, stderr) {
        return;
    }
    let sleep = tokio::time::sleep(Duration::from_millis(wait_ms));
    tokio::pin!(sleep);
    tokio::select! {
        biased;
        () = cancel.cancelled() => {}
        () = std::future::poll_fn(|cx| match out_notified.as_mut().as_pin_mut() {
            Some(n) => std::future::Future::poll(n, cx),
            None => std::task::Poll::Pending,
        }), if observed.watch_stdout => {}
        () = std::future::poll_fn(|cx| match err_notified.as_mut().as_pin_mut() {
            Some(n) => std::future::Future::poll(n, cx),
            None => std::task::Poll::Pending,
        }), if observed.watch_stderr => {}
        () = &mut sleep => {}
    }
}

async fn run_on_channels_with_plan(
    stdout: &OutputChannel,
    stderr: &OutputChannel,
    plan: &WaitPlan<'_>,
    opts: &WaitOptions,
) -> TextWaitOutcome {
    run_wait_loop_with(
        WaitStreams {
            stdout,
            stderr,
            merge_stderr: false,
        },
        plan,
        opts,
        CancellationToken::new(),
        || !stdout.is_finished() || !stderr.is_finished(),
        |wait_ms, cancel, observed| wait_channels_event(stdout, stderr, wait_ms, cancel, observed),
    )
    .await
}

async fn run_on_channels(
    stdout: &OutputChannel,
    stderr: &OutputChannel,
    spec: &ReadyTextSpec,
    opts: &WaitOptions,
) -> TextWaitOutcome {
    let compiled = spec
        .is_regex
        .then(|| compile_log_pattern(&spec.pattern, spec.case_insensitive).unwrap());
    let ready_matcher = match compiled.as_ref() {
        Some(re) => TextMatcher::Regex(re),
        None => TextMatcher::Literal(LiteralFinder::new(
            std::slice::from_ref(&spec.pattern),
            spec.case_insensitive,
        )),
    };
    let abort_finder = (!spec.abort_on_text.is_empty())
        .then(|| LiteralFinder::new(&spec.abort_on_text, spec.case_insensitive));
    let abort = AbortQuery {
        literals: abort_finder.as_ref(),
        error_regex: spec.abort_on_error.then(error_abort_regex),
    };
    let plan = WaitPlan {
        ready_stream: Some(spec.stream),
        abort_stream: abort.is_active().then_some(StreamSelection::Both),
        query: ScanQuery {
            ready: Some(&ready_matcher),
            ready_line_end: spec.line_end,
            abort,
            strip_ansi: opts.strip_ansi,
        },
    };
    run_on_channels_with_plan(stdout, stderr, &plan, opts).await
}

fn make_channels() -> (OutputChannel, OutputChannel) {
    (
        OutputChannel::new(StreamEncoding::Auto, true),
        OutputChannel::new(StreamEncoding::Auto, true),
    )
}

proptest::proptest! {
    #[test]
    fn terminating_job_observes_last_write_on_terminal_scan(
        prefix in "[a-z]{0,16}", newline in proptest::bool::ANY,
        wide in proptest::bool::ANY,
    ) {
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        let encoding = if wide { StreamEncoding::Utf16Le } else { StreamEncoding::Auto };
        let out = OutputChannel::new(encoding, true);
        let err = OutputChannel::new(encoding, true);
        let patterns = ["READY".to_owned()];
        let matcher = TextMatcher::Literal(LiteralFinder::new(&patterns, false));
        let plan = WaitPlan {
            ready_stream: Some(StreamSelection::Stdout),
            abort_stream: None,
            query: ScanQuery {
                ready: Some(&matcher), ready_line_end: Some(true),
                abort: AbortQuery { literals: None, error_regex: None },
                strip_ansi: false,
            },
        };
        let line = format!("{prefix} READY");
        let output = format!("{line}{}", if newline { "\n" } else { "" });
        let bytes = if wide {
            output.encode_utf16().flat_map(u16::to_le_bytes).collect()
        } else {
            output.into_bytes()
        };
        let mut polls = 0;
        let res = rt.block_on(run_wait_loop_with(
            WaitStreams { stdout: &out, stderr: &err, merge_stderr: false },
            &plan, &WaitOptions::default(), CancellationToken::new(),
            || {
                polls += 1;
                if polls == 2 {
                    out.push(&bytes);
                    out.finish();
                    err.finish();
                }
                polls < 2
            },
            |_, _, _| std::future::ready(()),
        ));
        proptest::prop_assert_eq!(res.wait_reason, "matched");
        proptest::prop_assert_eq!(res.matched.unwrap().line, line);
    }
}

#[tokio::test]
async fn literal_line_end_modes_and_case_insensitive_preserve_spelling() {
    let (out, err) = make_channels();
    let out_writer = out.clone();

    // Emit marker without LF first, then finish line after 60ms.
    tokio::spawn(async move {
        out_writer.push(b"Server Listening on ");
        tokio::time::sleep(Duration::from_millis(60)).await;
        out_writer.push(b"http://127.0.0.1:8080\n");
        out_writer.finish();
    });

    // 1. `line_end: Some(true)` waits until LF arrives and captures full URL.
    let spec_wait = ReadyTextSpec {
        pattern: "listening".to_string(),
        is_regex: false,
        case_insensitive: true,
        line_end: Some(true),
        stream: StreamSelection::Stdout,
        abort_on_text: Vec::new(),
        abort_on_error: false,
    };
    let res = run_on_channels(
        &out,
        &err,
        &spec_wait,
        &WaitOptions {
            wait_ms: 2_000,
            ..WaitOptions::default()
        },
    )
    .await;
    assert_eq!(res.wait_reason, "matched");
    let m = res.matched.expect("should match");
    assert_eq!(m.stream, "stdout");
    assert_eq!(m.text, "Listening");
    assert_eq!(m.line, "Server Listening on http://127.0.0.1:8080");
    assert!(!m.line_truncated);
    assert_eq!(m.next_offset, "Server Listening".len() as u64);

    // 2. `line_end: None` waits up to LINE_GRACE_MS (200ms) for a delayed LF and captures full line.
    let (out_grace, err_grace) = make_channels();
    let grace_writer = out_grace.clone();
    tokio::spawn(async move {
        grace_writer.push(b"Server Listening on ");
        tokio::time::sleep(Duration::from_millis(60)).await;
        grace_writer.push(b"http://127.0.0.1:3000\n");
        grace_writer.finish();
    });
    let grace_res = run_on_channels(
        &out_grace,
        &err_grace,
        &ReadyTextSpec {
            pattern: "listening".to_string(),
            is_regex: false,
            case_insensitive: true,
            line_end: None,
            stream: StreamSelection::Stdout,
            abort_on_text: Vec::new(),
            abort_on_error: false,
        },
        &WaitOptions {
            wait_ms: 2_000,
            ..WaitOptions::default()
        },
    )
    .await;
    assert_eq!(grace_res.wait_reason, "matched");
    let mg = grace_res.matched.expect("grace match");
    assert_eq!(mg.text, "Listening");
    assert_eq!(mg.line, "Server Listening on http://127.0.0.1:3000");
    assert!(!mg.line_truncated);
    assert_eq!(mg.next_offset, "Server Listening".len() as u64);

    // 3. `line_end: None` settles an unsealed partial line after ~200ms grace with line_truncated=true,
    //    while `line_end: Some(false)` returns immediately without waiting.
    let (out_unsealed, err_unsealed) = make_channels();
    out_unsealed.push(b"READY");
    let t_grace = Instant::now();
    let unsealed_grace = run_on_channels(
        &out_unsealed,
        &err_unsealed,
        &ReadyTextSpec {
            pattern: "READY".to_string(),
            is_regex: false,
            case_insensitive: false,
            line_end: None,
            stream: StreamSelection::Stdout,
            abort_on_text: Vec::new(),
            abort_on_error: false,
        },
        &WaitOptions {
            wait_ms: 2_000,
            ..WaitOptions::default()
        },
    )
    .await;
    let grace_elapsed = t_grace.elapsed();
    assert_eq!(unsealed_grace.wait_reason, "matched");
    assert!(
        grace_elapsed >= Duration::from_millis(150),
        "line_end: None must wait for LINE_GRACE_MS before settling partial line, elapsed={grace_elapsed:?}"
    );
    let mg2 = unsealed_grace.matched.expect("grace timeout match");
    assert_eq!(mg2.text, "READY");
    assert!(mg2.line_truncated);
    assert_eq!(mg2.next_offset, 5);

    // 4. `line_end: None` still observes cross-stream abort_on_text during the 200ms grace window.
    let (out_abort_grace, err_abort_grace) = make_channels();
    out_abort_grace.push(b"READY");
    let err_abort_writer = err_abort_grace.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        err_abort_writer.push(b"FATAL_DURING_GRACE\n");
    });
    let abort_during_grace = run_on_channels(
        &out_abort_grace,
        &err_abort_grace,
        &ReadyTextSpec {
            pattern: "READY".to_string(),
            is_regex: false,
            case_insensitive: false,
            line_end: None,
            stream: StreamSelection::Stdout,
            abort_on_text: vec!["FATAL_DURING_GRACE".to_string()],
            abort_on_error: false,
        },
        &WaitOptions {
            wait_ms: 2_000,
            ..WaitOptions::default()
        },
    )
    .await;
    assert_eq!(abort_during_grace.wait_reason, "aborted_on_text");
    let mag = abort_during_grace.matched.expect("abort during grace");
    assert_eq!(mag.stream, "stderr");
    assert_eq!(mag.text, "FATAL_DURING_GRACE");

    // 5. `line_end: Some(false)` matches unsealed partial line immediately without waiting 200ms.
    let (out2, err2) = make_channels();
    out2.push(b"READY");
    let t_imm = Instant::now();
    let imm = run_on_channels(
        &out2,
        &err2,
        &ReadyTextSpec {
            pattern: "READY".to_string(),
            is_regex: false,
            case_insensitive: false,
            line_end: Some(false),
            stream: StreamSelection::Stdout,
            abort_on_text: Vec::new(),
            abort_on_error: false,
        },
        &WaitOptions {
            wait_ms: 2_000,
            ..WaitOptions::default()
        },
    )
    .await;
    assert_eq!(imm.wait_reason, "matched");
    assert!(
        t_imm.elapsed() < Duration::from_millis(120),
        "line_end: Some(false) should not wait for grace"
    );
    let m2 = imm.matched.expect("immediate match");
    assert_eq!(m2.text, "READY");
    assert!(m2.line_truncated);
    assert_eq!(m2.next_offset, 5);

    // 6. `line_end: Some(true)` still settles an EOF partial line without trailing LF.
    let (out3, err3) = make_channels();
    out3.push(b"EOF_READY_NO_LF");
    out3.finish();
    err3.finish();
    let eof_res = run_on_channels(
        &out3,
        &err3,
        &ReadyTextSpec {
            pattern: "EOF_READY".to_string(),
            is_regex: false,
            case_insensitive: false,
            line_end: Some(true),
            stream: StreamSelection::Stdout,
            abort_on_text: Vec::new(),
            abort_on_error: false,
        },
        &WaitOptions {
            wait_ms: 500,
            ..WaitOptions::default()
        },
    )
    .await;
    assert_eq!(eof_res.wait_reason, "matched");
    let m3 = eof_res.matched.expect("eof line match");
    assert_eq!(m3.line, "EOF_READY_NO_LF");
    assert!(!m3.line_truncated);
    assert_eq!(m3.next_offset, "EOF_READY".len() as u64);
}

#[tokio::test]
async fn literal_timeout_search_resume_finds_split_marker_across_calls() {
    let (out, err) = make_channels();
    // Prefix ends halfway through "BOOT_OK" + ANSI sequence.
    out.push(b"starting \x1b[32mBOOT_");

    let spec = ReadyTextSpec {
        pattern: "BOOT_OK".to_string(),
        is_regex: false,
        case_insensitive: false,
        line_end: Some(false),
        stream: StreamSelection::Stdout,
        abort_on_text: Vec::new(),
        abort_on_error: false,
    };

    let first = run_on_channels(
        &out,
        &err,
        &spec,
        &WaitOptions {
            wait_ms: 40,
            strip_ansi: true,
            ..WaitOptions::default()
        },
    )
    .await;
    assert_eq!(first.wait_reason, "timeout");
    let sr = first
        .search_resume
        .expect("timeout must include search_resume");
    assert!(sr.offset_bytes.is_some());
    assert!(
        sr.stderr_offset_bytes.is_none(),
        "only searched stream stdout must appear in search_resume"
    );

    // Second write completes the marker.
    out.push(b"OK\x1b[0m!\n");
    out.finish();

    let resumed = run_on_channels(
        &out,
        &err,
        &spec,
        &WaitOptions {
            offset_bytes: sr.offset_bytes,
            wait_ms: 500,
            strip_ansi: true,
            ..WaitOptions::default()
        },
    )
    .await;
    assert_eq!(resumed.wait_reason, "matched");
    let m = resumed
        .matched
        .expect("resumed search must find split match");
    assert_eq!(m.text, "BOOT_OK");
    assert!(
        m.line.ends_with("BOOT_OK!"),
        "unexpected line: {:?}",
        m.line
    );
    assert!(m.line_truncated, "mid-line resume must mark line_truncated");
    // Exact raw byte right after "OK" before "\x1b[0m!\n"
    assert_eq!(m.next_offset, b"starting \x1b[32mBOOT_OK".len() as u64);
}

#[tokio::test]
async fn utf16le_odd_chunk_split_and_gb18030_map_exact_next_offsets() {
    // 1. UTF-16LE with BOM and odd-byte split across pushes.
    let out16 = OutputChannel::new(StreamEncoding::Utf16Le, true);
    let err16 = OutputChannel::new(StreamEncoding::Utf16Le, true);
    let mut raw16 = vec![0xFFu8, 0xFEu8];
    for unit in "OK=就绪!\n".encode_utf16() {
        raw16.extend_from_slice(&unit.to_le_bytes());
    }
    let split = 7; // odd byte boundary mid-character
    let writer16 = out16.clone();
    let rest16 = raw16[split..].to_vec();
    writer16.push(&raw16[..split]);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        writer16.push(&rest16);
        writer16.finish();
    });
    err16.finish();

    let res16 = run_on_channels(
        &out16,
        &err16,
        &ReadyTextSpec {
            pattern: "就绪".to_string(),
            is_regex: false,
            case_insensitive: false,
            line_end: Some(true),
            stream: StreamSelection::Stdout,
            abort_on_text: Vec::new(),
            abort_on_error: false,
        },
        &WaitOptions {
            wait_ms: 2_000,
            ..WaitOptions::default()
        },
    )
    .await;
    assert_eq!(res16.wait_reason, "matched");
    let m16 = res16.matched.unwrap();
    assert_eq!(m16.text, "就绪");
    assert_eq!(m16.line, "OK=就绪!");
    // BOM (2) + "OK=就绪" (5 UTF-16 units * 2) = 12
    assert_eq!(m16.next_offset, 12);

    // 2. GB18030 literal match maps exact raw byte cursor.
    let out_gb = OutputChannel::new(StreamEncoding::Gb18030, true);
    let err_gb = OutputChannel::new(StreamEncoding::Gb18030, true);
    let (gb_bytes, _, _) = GB18030.encode("状态:完成!\n");
    out_gb.push(&gb_bytes);
    out_gb.finish();
    err_gb.finish();

    let res_gb = run_on_channels(
        &out_gb,
        &err_gb,
        &ReadyTextSpec {
            pattern: "完成".to_string(),
            is_regex: false,
            case_insensitive: false,
            line_end: None,
            stream: StreamSelection::Stdout,
            abort_on_text: Vec::new(),
            abort_on_error: false,
        },
        &WaitOptions {
            wait_ms: 500,
            ..WaitOptions::default()
        },
    )
    .await;
    assert_eq!(res_gb.wait_reason, "matched");
    let mgb = res_gb.matched.unwrap();
    assert_eq!(mgb.text, "完成");
    assert_eq!(mgb.line, "状态:完成!");
    let (prefix_gb, _, _) = GB18030.encode("状态:完成");
    assert_eq!(mgb.next_offset, prefix_gb.len() as u64);
}

#[test]
fn regex_wait_holds_a_split_bom_and_maps_ansi_in_both_byte_orders() {
    let re = Regex::new("^值\u{0a00}\u{010a}🚀READY$").unwrap();
    let prefix = "\u{feff}值\u{0a00}\u{010a}🚀\x1b[32mREADY";
    for encode in [u16::to_le_bytes as fn(u16) -> [u8; 2], u16::to_be_bytes] {
        let bytes: Vec<_> = format!("{prefix}\x1b[0m\r\n")
            .encode_utf16()
            .flat_map(encode)
            .collect();
        let ch = OutputChannel::new(StreamEncoding::Auto, true);
        let mut state = RegexLineState::new("stdout", &ch, 0);
        let cfg = PageCfg {
            strip_ansi: true,
            fallback: encoding_rs::WINDOWS_1252,
            limit: None,
        };
        for byte in bytes[..bytes.len() - 1].chunks(1) {
            ch.push(byte);
            assert_eq!(state.scan_page(&re, cfg), (None, false));
            assert_eq!(state.cursor % 2, 0);
            assert_eq!(state.resume_offset(), 0);
        }
        ch.push(&bytes[bytes.len() - 1..]);
        let (hit, more) = state.scan_page(&re, cfg);
        assert!(!more);
        let hit = hit.unwrap();
        assert_eq!(hit.line, "值\u{0a00}\u{010a}🚀READY");
        assert_eq!(hit.next_offset, (prefix.encode_utf16().count() * 2) as u64);
        assert!(scanner::offset_starts_line(&ch, bytes.len() as u64));
        assert!(!scanner::offset_starts_line(&ch, bytes.len() as u64 - 1));
    }
}

#[tokio::test]
async fn auto_be_wait_rewinds_odd_offsets_and_limits_same_line_abort() {
    let prior = "\u{feff}skip\r\n";
    let start = (prior.encode_utf16().count() * 2) as u64;
    let opts = WaitOptions {
        offset_bytes: Some(start + 1),
        ..WaitOptions::default()
    };
    let spec = ReadyTextSpec {
        pattern: "READY".into(),
        is_regex: false,
        case_insensitive: false,
        line_end: Some(true),
        stream: StreamSelection::Stdout,
        abort_on_text: Vec::new(),
        abort_on_error: true,
    };
    for is_regex in [false, true] {
        let (out, err) = make_channels();
        let bytes: Vec<_> = format!("{prior}READY🚀\r\nError: later\n")
            .encode_utf16()
            .flat_map(u16::to_be_bytes)
            .collect();
        out.push(&bytes);
        let mut request = spec.clone();
        request.is_regex = is_regex;
        let result = run_on_channels(&out, &err, &request, &opts).await;
        assert_eq!(result.wait_reason, "matched", "{result:?}");
        let hit = result.matched.unwrap();
        assert_eq!(hit.next_offset, start + 10);
        assert_eq!(hit.line, "READY🚀");
        assert!(!hit.line_truncated);
    }
    let (out, err) = make_channels();
    let bytes: Vec<_> = format!("{prior}Error: READY\u{0a00}原因\r\n")
        .encode_utf16()
        .flat_map(u16::to_be_bytes)
        .collect();
    out.push(&bytes);
    let result = run_on_channels(&out, &err, &spec, &opts).await;
    assert_eq!(result.wait_reason, "aborted_on_error", "{result:?}");
    assert_eq!(result.matched.unwrap().line, "Error: READY\u{0a00}原因");
}

#[tokio::test]
async fn ready_on_bom_stdout_drains_gb18030_stderr_with_its_own_byte_cursor() {
    let out = OutputChannel::new(StreamEncoding::Auto, true);
    let err = OutputChannel::new(StreamEncoding::Gb18030, true);
    out.push(
        &"\u{feff}READY\n"
            .encode_utf16()
            .flat_map(u16::to_be_bytes)
            .collect::<Vec<_>>(),
    );
    err.push(&GB18030.encode("前缀 错误🚀!\n").0);
    let spec = ReadyTextSpec {
        pattern: "READY".into(),
        is_regex: true,
        case_insensitive: false,
        line_end: Some(true),
        stream: StreamSelection::Stdout,
        abort_on_text: vec!["错误🚀".into()],
        abort_on_error: false,
    };
    let result = run_on_channels(&out, &err, &spec, &WaitOptions::default()).await;
    assert_eq!(result.wait_reason, "aborted_on_text", "{result:?}");
    let hit = result.matched.unwrap();
    assert_eq!(hit.stream, "stderr");
    assert_eq!(hit.line, "前缀 错误🚀!");
    assert_eq!(
        hit.next_offset,
        GB18030.encode("前缀 错误🚀").0.len() as u64
    );
}

#[test]
fn ready_and_abort_decode_a_utf8_valid_gb18030_suffix_after_a_later_write() {
    let ready = TextMatcher::Literal(LiteralFinder::new(&["漏".into()], false));
    let abort = LiteralFinder::new(&["漏".into()], false);
    let query = ScanQuery {
        ready: Some(&ready),
        ready_line_end: Some(true),
        abort: AbortQuery {
            literals: Some(&abort),
            error_regex: None,
        },
        strip_ansi: true,
    };
    for watch_abort in [false, true] {
        let ch = OutputChannel::new(StreamEncoding::Auto, true);
        let mut scanner = StreamScanner::new("stdout", &ch, 0, !watch_abort, watch_abort, &query);
        scanner.page_cfg.fallback = GB18030;
        ch.push(b"\xd6\xd01234");
        assert!(matches!(scanner.scan_page(&query), (None, false)));
        ch.push(b"\xc2\xa9\n");
        let hit = match (watch_abort, scanner.scan_page(&query).0) {
            (false, Some(ScanHit::Ready(hit))) => hit,
            (true, Some(ScanHit::Abort(hit))) => {
                assert_eq!(hit.reason, "aborted_on_text");
                hit.matched
            }
            _ => panic!("missing GB18030 match, watch_abort={watch_abort}"),
        };
        assert_eq!(hit.text, "漏");
        assert_eq!(hit.line, "中1234漏");
        assert_eq!(hit.next_offset, 8);
        assert!(!hit.line_truncated);
    }
}

#[tokio::test]
async fn literal_timeout_after_utf16_bom_resumes_at_the_first_complete_line() {
    let spec = ReadyTextSpec {
        pattern: "READY".into(),
        is_regex: false,
        case_insensitive: false,
        line_end: Some(true),
        stream: StreamSelection::Stdout,
        abort_on_text: Vec::new(),
        abort_on_error: false,
    };
    for encode in [u16::to_le_bytes as fn(u16) -> [u8; 2], u16::to_be_bytes] {
        let (out, err) = make_channels();
        out.push(&encode(0xfeff));
        let first = run_on_channels(&out, &err, &spec, &WaitOptions::default()).await;
        assert_eq!(first.wait_reason, "timeout");
        let offset_bytes = first.search_resume.unwrap().offset_bytes;
        assert_eq!(offset_bytes, Some(2));
        out.push(
            &"READY\nX\u{feff}READY\n"
                .encode_utf16()
                .flat_map(encode)
                .collect::<Vec<_>>(),
        );
        let opts = WaitOptions {
            offset_bytes,
            ..WaitOptions::default()
        };
        let resumed = run_on_channels(&out, &err, &spec, &opts).await;
        assert_eq!(resumed.wait_reason, "matched");
        let hit = resumed.matched.unwrap();
        assert_eq!(hit.next_offset, 12);
        assert_eq!(hit.line, "READY");
        assert!(!hit.line_truncated);
        assert!(!scanner::offset_starts_line(&out, 4));
        assert!(!scanner::offset_starts_line(&out, 18));
    }
    let plain = OutputChannel::new(StreamEncoding::Utf16Le, true);
    plain.push(b"X\0");
    assert!(!scanner::offset_starts_line(&plain, 2));
}

#[test]
fn literal_wait_uses_the_same_legacy_decoder_for_text_and_offsets() {
    let ch = OutputChannel::new(StreamEncoding::Auto, true);
    ch.push(&GB18030.encode("状态:已完成🚀!\n").0);
    let finder = LiteralFinder::new(&["已完成🚀".into()], false);
    let mut state = LiteralStreamState::new("stdout", &ch, 0, finder.max_utf16());
    let cfg = PageCfg {
        strip_ansi: true,
        fallback: GB18030,
        limit: None,
    };
    let (hit, _) = state.scan_page(&finder, Some(true), cfg);
    let hit = hit.unwrap();
    assert_eq!(
        hit.next_offset,
        GB18030.encode("状态:已完成🚀").0.len() as u64
    );
    assert_eq!(hit.line, "状态:已完成🚀!");
}

#[tokio::test]
async fn regex_skips_overlong_lines_handles_zero_width_and_clips_context() {
    let spill_dir = std::env::temp_dir().join(format!("agyrs-tw-long-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&spill_dir).unwrap();
    let out = OutputChannel::with_config(ChannelConfig {
        spill_dir: Some(spill_dir.clone()),
        ..ChannelConfig::default()
    });
    let err = OutputChannel::new(StreamEncoding::Auto, true);

    let huge = format!("{}\n", "x".repeat(MAX_REGEX_LINE + 32));
    let long_ctx = format!("{}PORT=9090{}\n", "a".repeat(2500), "b".repeat(2500));
    out.push(huge.as_bytes());
    out.push(long_ctx.as_bytes());
    out.finish();

    let spec = ReadyTextSpec {
        pattern: r"PORT=\d+".to_string(),
        is_regex: true,
        case_insensitive: false,
        line_end: Some(false),
        stream: StreamSelection::Stdout,
        abort_on_text: Vec::new(),
        abort_on_error: false,
    };
    let res = run_on_channels(
        &out,
        &err,
        &spec,
        &WaitOptions {
            wait_ms: 1_000,
            ..WaitOptions::default()
        },
    )
    .await;
    assert_eq!(res.wait_reason, "matched");
    assert_eq!(res.long_lines_skipped, 1);
    let m = res.matched.expect("should match after skipping huge line");
    assert_eq!(m.text, "PORT=9090");
    assert!(m.line_truncated);
    assert_eq!(
        m.line.encode_utf16().count(),
        CONTEXT_UTF16_UNITS + "PORT=9090".len() + CONTEXT_UTF16_UNITS
    );

    // Zero-width regex advances to line end and does not loop forever at EOF.
    let (zw_out, zw_err) = make_channels();
    zw_out.push(b"abc\n");
    zw_out.finish();
    zw_err.finish();
    let zw_spec = ReadyTextSpec {
        pattern: r"^".to_string(),
        is_regex: true,
        case_insensitive: false,
        line_end: None,
        stream: StreamSelection::Stdout,
        abort_on_text: Vec::new(),
        abort_on_error: false,
    };
    let zw1 = run_on_channels(
        &zw_out,
        &zw_err,
        &zw_spec,
        &WaitOptions {
            wait_ms: 500,
            ..WaitOptions::default()
        },
    )
    .await;
    assert_eq!(zw1.wait_reason, "matched");
    let next = zw1.matched.unwrap().next_offset;
    assert_eq!(next, 4);

    let zw2 = run_on_channels(
        &zw_out,
        &zw_err,
        &zw_spec,
        &WaitOptions {
            offset_bytes: Some(next),
            wait_ms: 500,
            ..WaitOptions::default()
        },
    )
    .await;
    assert_eq!(zw2.wait_reason, "exited");
    assert!(zw2.matched.is_none());

    out.remove_spill_file();
    let _ = std::fs::remove_dir_all(&spill_dir);
}

#[tokio::test]
async fn ready_and_abort_arbitration_same_stream_and_cross_stream() {
    // 1. Earlier same-stream ready beats later abort on same line and subsequent line.
    let (out, err) = make_channels();
    out.push(b"READY then ERR\n");
    out.finish();
    err.finish();
    let spec = ReadyTextSpec {
        pattern: "READY".to_string(),
        is_regex: false,
        case_insensitive: false,
        line_end: None,
        stream: StreamSelection::Stdout,
        abort_on_text: vec!["ERR".to_string()],
        abort_on_error: false,
    };
    let res = run_on_channels(&out, &err, &spec, &WaitOptions::default()).await;
    assert_eq!(res.wait_reason, "matched");
    assert_eq!(res.matched.unwrap().text, "READY");

    // 2. Earlier abort beats later ready on the same line.
    let (out2, err2) = make_channels();
    out2.push(b"ERR then READY\n");
    out2.finish();
    err2.finish();
    let res2 = run_on_channels(&out2, &err2, &spec, &WaitOptions::default()).await;
    assert_eq!(res2.wait_reason, "aborted_on_text");
    assert_eq!(res2.matched.unwrap().text, "ERR");

    // 3. Buffered abort on stderr beats ready on stdout (cross-stream abort always wins).
    let (out3, err3) = make_channels();
    out3.push(b"READY\n");
    err3.push(b"ERR on stderr\n");
    out3.finish();
    err3.finish();
    let res3 = run_on_channels(&out3, &err3, &spec, &WaitOptions::default()).await;
    assert_eq!(res3.wait_reason, "aborted_on_text");
    let m3 = res3.matched.unwrap();
    assert_eq!(m3.stream, "stderr");
    assert_eq!(m3.text, "ERR");
}

#[tokio::test]
async fn ready_and_abort_on_error_same_line_aborts_instead_of_matching() {
    let spec = ReadyTextSpec {
        pattern: "3000".to_string(),
        is_regex: false,
        case_insensitive: false,
        line_end: None,
        stream: StreamSelection::Stdout,
        abort_on_text: Vec::new(),
        abort_on_error: true,
    };

    // 1. Exact same-line LF case while process is still running (`ready.text: "3000"`, `abort_on_error: true`).
    let (out, err) = make_channels();
    out.push(b"Error: listen EADDRINUSE: address already in use :::3000\n");
    let res = run_on_channels(&out, &err, &spec, &WaitOptions::default()).await;
    assert_eq!(res.wait_reason, "aborted_on_error", "res={res:?}");
    let matched = res.matched.expect("aborted_on_error match");
    assert!(matched.line.contains("EADDRINUSE"));
    assert!(matched.line.contains("3000"));

    // 2. CRLF ending and multi-line chunks still abort on the error line.
    let (out_crlf, err_crlf) = make_channels();
    out_crlf.push(b"booting server\r\nError: listen EADDRINUSE: address already in use :::3000\r\nlistening 3000\r\n");
    let res_crlf = run_on_channels(&out_crlf, &err_crlf, &spec, &WaitOptions::default()).await;
    assert_eq!(res_crlf.wait_reason, "aborted_on_error", "res={res_crlf:?}");

    // 3. Partial line without trailing '\n' while process is still running (`line_end: false`).
    let (out_partial, err_partial) = make_channels();
    out_partial.push(b"Error: listen EADDRINUSE: address already in use :::3000");
    let partial_spec = ReadyTextSpec {
        line_end: Some(false),
        ..spec.clone()
    };
    let res_partial = run_on_channels(
        &out_partial,
        &err_partial,
        &partial_spec,
        &WaitOptions::default(),
    )
    .await;
    assert_eq!(
        res_partial.wait_reason, "aborted_on_error",
        "res={res_partial:?}"
    );

    // 4. An error on a SUBSEQUENT line must NOT invalidate an earlier clean ready line.
    let (out_next, err_next) = make_channels();
    out_next.push(b"listening on 3000\nError: follow-up failure\n");
    out_next.finish();
    err_next.finish();
    let res_next = run_on_channels(&out_next, &err_next, &spec, &WaitOptions::default()).await;
    assert_eq!(res_next.wait_reason, "matched", "res={res_next:?}");
    assert_eq!(res_next.matched.unwrap().text, "3000");
}

#[tokio::test]
async fn literal_ready_and_abort_match_overlong_single_lines_without_skipping() {
    let spill_dir =
        std::env::temp_dir().join(format!("agyrs-tw-overlong-lit-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&spill_dir).unwrap();

    // Test both >300 KiB (> MAX_REGEX_LINE) and >1.2 MiB (> max_raw_line = 4 * MAX_REGEX_LINE + 8)
    // single lines without any '\n', with target literal at start and at end.
    for filler_len in [320 * 1024usize, 1_300 * 1024usize] {
        let filler = "a".repeat(filler_len);

        // 1. Literal ready.text at START of overlong line without LF.
        let out_start = OutputChannel::with_config(ChannelConfig {
            spill_dir: Some(spill_dir.clone()),
            ..ChannelConfig::default()
        });
        let err_empty = OutputChannel::new(StreamEncoding::Auto, true);
        out_start.push(b"START_READY");
        out_start.push(filler.as_bytes());
        out_start.finish();
        err_empty.finish();

        let res_start = run_on_channels(
            &out_start,
            &err_empty,
            &ReadyTextSpec {
                pattern: "START_READY".to_string(),
                is_regex: false,
                case_insensitive: false,
                line_end: None,
                stream: StreamSelection::Stdout,
                abort_on_text: Vec::new(),
                abort_on_error: false,
            },
            &WaitOptions {
                wait_ms: 2_000,
                ..WaitOptions::default()
            },
        )
        .await;
        assert_eq!(res_start.wait_reason, "matched");
        assert_eq!(res_start.long_lines_skipped, 0);
        let ms = res_start.matched.expect("start match");
        assert_eq!(ms.text, "START_READY");
        assert_eq!(ms.next_offset, "START_READY".len() as u64);
        assert!(ms.line_truncated);
        out_start.remove_spill_file();

        // 2. Literal ready.text at END of overlong line without LF.
        let out_end = OutputChannel::with_config(ChannelConfig {
            spill_dir: Some(spill_dir.clone()),
            ..ChannelConfig::default()
        });
        out_end.push(filler.as_bytes());
        out_end.push(b"END_READY");
        out_end.finish();

        let res_end = run_on_channels(
            &out_end,
            &err_empty,
            &ReadyTextSpec {
                pattern: "END_READY".to_string(),
                is_regex: false,
                case_insensitive: false,
                line_end: None,
                stream: StreamSelection::Stdout,
                abort_on_text: Vec::new(),
                abort_on_error: false,
            },
            &WaitOptions {
                wait_ms: 2_000,
                ..WaitOptions::default()
            },
        )
        .await;
        assert_eq!(res_end.wait_reason, "matched");
        assert_eq!(res_end.long_lines_skipped, 0);
        let me = res_end.matched.expect("end match");
        assert_eq!(me.text, "END_READY");
        assert_eq!(me.next_offset, (filler_len + "END_READY".len()) as u64);
        assert!(me.line_truncated);
        assert!(me.line.ends_with("END_READY"));
        assert_eq!(
            me.line.encode_utf16().count(),
            CONTEXT_UTF16_UNITS + "END_READY".len()
        );

        // 3. Literal abort_on_text at END of overlong line without LF (literal ready never hits).
        let res_abort_lit = run_on_channels(
            &out_end,
            &err_empty,
            &ReadyTextSpec {
                pattern: "NEVER_APPEARS".to_string(),
                is_regex: false,
                case_insensitive: false,
                line_end: None,
                stream: StreamSelection::Stdout,
                abort_on_text: vec!["END_READY".to_string()],
                abort_on_error: false,
            },
            &WaitOptions {
                wait_ms: 2_000,
                ..WaitOptions::default()
            },
        )
        .await;
        assert_eq!(res_abort_lit.wait_reason, "aborted_on_text");
        assert_eq!(res_abort_lit.long_lines_skipped, 0);
        let ma = res_abort_lit.matched.expect("abort match at end");
        assert_eq!(ma.text, "END_READY");
        assert_eq!(ma.next_offset, (filler_len + "END_READY".len()) as u64);

        // 4. Regex ready on SAME stream skips the >300 KiB / >1.2 MiB line, but literal
        //    abort_on_text on that same stream MUST STILL match it!
        let res_abort_with_regex = run_on_channels(
            &out_end,
            &err_empty,
            &ReadyTextSpec {
                pattern: r"PORT=\d+".to_string(),
                is_regex: true,
                case_insensitive: false,
                line_end: None,
                stream: StreamSelection::Stdout,
                abort_on_text: vec!["END_READY".to_string()],
                abort_on_error: false,
            },
            &WaitOptions {
                wait_ms: 2_000,
                ..WaitOptions::default()
            },
        )
        .await;
        assert_eq!(res_abort_with_regex.wait_reason, "aborted_on_text");
        assert_eq!(res_abort_with_regex.matched.unwrap().text, "END_READY");
        out_end.remove_spill_file();

        // 5. Pure regex on >300 KiB / >1.2 MiB single line without LF skips and reports long_lines_skipped == 1.
        let out_re = OutputChannel::with_config(ChannelConfig {
            spill_dir: Some(spill_dir.clone()),
            ..ChannelConfig::default()
        });
        out_re.push(filler.as_bytes());
        out_re.push(b"PORT=8080");
        out_re.finish();

        let res_re = run_on_channels(
            &out_re,
            &err_empty,
            &ReadyTextSpec {
                pattern: r"PORT=\d+".to_string(),
                is_regex: true,
                case_insensitive: false,
                line_end: None,
                stream: StreamSelection::Stdout,
                abort_on_text: Vec::new(),
                abort_on_error: false,
            },
            &WaitOptions {
                wait_ms: 2_000,
                ..WaitOptions::default()
            },
        )
        .await;
        assert_eq!(res_re.wait_reason, "exited");
        assert!(res_re.matched.is_none());
        assert_eq!(res_re.long_lines_skipped, 1);
        out_re.remove_spill_file();
    }

    let _ = std::fs::remove_dir_all(&spill_dir);
}

#[tokio::test]
async fn abort_on_text_aborts_live_job_wait() {
    use crate::exec::Runtime;
    use crate::jobs::registry::{
        AuditTarget, JobMode, JobRegistration, JobRegistry, RegistryLimits,
    };
    use crate::jobs::service::test_support::{spawn_test_handle, system_exe};
    use std::sync::Arc;

    let handle = spawn_test_handle(
        system_exe("cmd.exe"),
        vec![
            "/d".to_string(),
            "/c".to_string(),
            "echo FATAL: bind failed 1>&2 & ping -n 10 127.0.0.1 >nul".to_string(),
        ],
        false,
        None,
    );

    let reg = JobRegistry::with_limits(RegistryLimits {
        audit_target: AuditTarget::Disabled,
        ..RegistryLimits::default()
    });
    let job = reg
        .register_job(JobRegistration {
            mode: JobMode::Background,
            audit_id: None,
            runtime: Runtime::Bash,
            command: "fatal test".to_string(),
            cwd: r"C:\Temp".to_string(),
            handle: Arc::clone(&handle),
            requested_timeout_ms: 0,
            queued_ms: 0,
            warnings: Vec::new(),
            spawn_error: None,
        })
        .unwrap();

    let ready_spec = ReadyTextSpec {
        pattern: "SERVER_READY".to_string(),
        is_regex: false,
        case_insensitive: false,
        line_end: None,
        stream: StreamSelection::Stdout,
        abort_on_text: vec!["FATAL:".to_string()],
        abort_on_error: false,
    };
    let outcome = wait_for_text(
        &job,
        &ready_spec,
        None,
        &WaitOptions {
            wait_ms: 5_000,
            ..WaitOptions::default()
        },
        CancellationToken::new(),
    )
    .await;
    assert_eq!(outcome.wait_reason, "aborted_on_text");
    let m = outcome.matched.expect("abort match");
    assert_eq!(m.stream, "stderr");
    assert_eq!(m.text, "FATAL:");

    reg.kill_all_jobs().await;
}

#[tokio::test]
async fn abort_on_error_wakes_immediately_on_first_error_and_ignores_green_lines() {
    let (out, err) = make_channels();
    let out_w = out.clone();
    let err_w = err.clone();
    tokio::spawn(async move {
        out_w.push(b"Compiling demo v0.1.0\n");
        out_w.push(b"Found 0 errors. 0 failed.\n");
        tokio::time::sleep(Duration::from_millis(25)).await;
        err_w.push(b"error[E0308]: mismatched types\n  --> src/lib.rs:4:5\n");
        // Keep channels open to prove early abort wakes without waiting for exit.
        tokio::time::sleep(Duration::from_millis(4_000)).await;
        out_w.finish();
        err_w.finish();
    });

    let opts = WaitOptions {
        wait_ms: 2_500,
        ..WaitOptions::default()
    };
    let plan = build_abort_plan(None, true, StreamSelection::Both, &opts);
    let started = Instant::now();
    let outcome = run_on_channels_with_plan(&out, &err, &plan, &opts).await;
    assert_eq!(outcome.wait_reason, "aborted_on_error");
    assert!(
        started.elapsed() < Duration::from_millis(1_000),
        "abort_on_error must wake early before process exit"
    );
    let m = outcome.matched.expect("error match");
    assert_eq!(m.stream, "stderr");
    assert!(m.line.contains("error[E0308]: mismatched types"));
}

#[tokio::test]
async fn text_wait_stops_spinning_on_spill_cap_saturation_and_preserves_port_abort_wait() {
    use crate::exec::{ProcessHandle, ProcessHandleArgs, Runtime};
    use crate::jobs::port_wait::{ReadyPortSpec, wait_for_port};
    use crate::jobs::registry::{
        AuditTarget, JobMode, JobRegistration, JobRegistry, RegistryLimits,
    };
    use crate::jobs::service::test_support::system_exe;
    use crate::win32::{SpawnSpec, spawn_process};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let ping_exe = system_exe("ping.exe");
    assert!(ping_exe.is_file(), "ping.exe must exist");

    let reg = JobRegistry::with_limits(RegistryLimits {
        audit_target: AuditTarget::Disabled,
        ..RegistryLimits::default()
    });
    let spawned = spawn_process(&SpawnSpec {
        executable: ping_exe,
        args: vec!["-n".into(), "30".into(), "127.0.0.1".into()],
        cwd: std::env::temp_dir(),
        env: Vec::new(),
        has_stdin: false,
        merge_stderr: false,
        use_job: true,
    })
    .expect("spawn sleeping ping process");
    let handle = ProcessHandle::from_spawned(ProcessHandleArgs {
        spawned,
        runtime: Runtime::Pwsh,
        cwd: std::env::temp_dir(),
        merge_stderr: false,
        stdout_encoding: StreamEncoding::Auto,
        stderr_encoding: StreamEncoding::Auto,
        strip_ansi: true,
        spill_dir: None,
        stdout_tap: None,
        stderr_tap: None,
        stdin_bytes: None,
        temp_script: None,
    })
    .expect("wrap handle");
    let job = reg
        .register_job(JobRegistration {
            mode: JobMode::Background,
            audit_id: None,
            runtime: Runtime::Pwsh,
            command: "text wait spill saturation".into(),
            cwd: std::env::temp_dir().display().to_string(),
            handle,
            requested_timeout_ms: 15_000,
            queued_ms: 0,
            warnings: Vec::new(),
            spawn_error: None,
        })
        .expect("register job");

    // Pre-cap stdout contains a complete line hit and an unsealed trailing marker at the cap.
    let mut pre_cap = b"PRE_CAP_MARKER\n".to_vec();
    pre_cap.resize(4096 - b"READY_AT_CAP".len(), b'A');
    pre_cap.extend_from_slice(b"READY_AT_CAP");
    job.handle
        .stdout()
        .saturate_without_spill_for_test(&pre_cap);
    assert!(job.handle.stdout().log_truncated());

    let spam_job = Arc::clone(&job);
    let stop_spam = CancellationToken::new();
    let spam_cancel = stop_spam.clone();
    let spammer = tokio::spawn(async move {
        while !spam_cancel.is_cancelled() {
            spam_job.handle.stdout().push(b"noisy-bytes-past-cap\n");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });

    // 1a. Target already inside pre-truncation readable region still matches accurately.
    let hit_spec = ReadyTextSpec {
        pattern: "PRE_CAP_MARKER".to_string(),
        is_regex: false,
        case_insensitive: false,
        line_end: Some(true),
        stream: StreamSelection::Stdout,
        abort_on_text: Vec::new(),
        abort_on_error: false,
    };
    let hit_res = wait_for_text(
        &job,
        &hit_spec,
        None,
        &WaitOptions {
            wait_ms: 5_000,
            ..WaitOptions::default()
        },
        CancellationToken::new(),
    )
    .await;
    assert_eq!(hit_res.wait_reason, "matched");
    assert_eq!(
        hit_res.matched.expect("pre-cap match").text,
        "PRE_CAP_MARKER"
    );

    // 1b. Unsealed trailing literal at cap with `line_end: Some(true)` settles immediately.
    let cap_hit_spec = ReadyTextSpec {
        pattern: "READY_AT_CAP".to_string(),
        is_regex: false,
        case_insensitive: false,
        line_end: Some(true),
        stream: StreamSelection::Stdout,
        abort_on_text: Vec::new(),
        abort_on_error: false,
    };
    let cap_hit = wait_for_text(
        &job,
        &cap_hit_spec,
        None,
        &WaitOptions {
            wait_ms: 5_000,
            ..WaitOptions::default()
        },
        CancellationToken::new(),
    )
    .await;
    assert_eq!(cap_hit.wait_reason, "matched");
    let cap_match = cap_hit.matched.expect("cap pending match");
    assert_eq!(cap_match.text, "READY_AT_CAP");
    assert!(cap_match.line_truncated);

    // 1c. Missing target on saturated stdout exits early as `"log_truncated"` without spinning.
    let miss_spec = ReadyTextSpec {
        pattern: "NEVER_APPEARS".to_string(),
        is_regex: false,
        case_insensitive: false,
        line_end: None,
        stream: StreamSelection::Stdout,
        abort_on_text: vec!["FATAL_NEVER".to_string()],
        abort_on_error: true,
    };
    let t_miss = Instant::now();
    let miss_res = wait_for_text(
        &job,
        &miss_spec,
        None,
        &WaitOptions {
            wait_ms: 5_000,
            ..WaitOptions::default()
        },
        CancellationToken::new(),
    )
    .await;
    assert_eq!(miss_res.wait_reason, "log_truncated");
    assert!(miss_res.matched.is_none());
    assert!(
        t_miss.elapsed() < Duration::from_secs(1),
        "saturated wait_for_text must exit early instead of spinning: {:?}",
        t_miss.elapsed()
    );
    let resume_off = miss_res
        .search_resume
        .and_then(|sr| sr.offset_bytes)
        .expect("log_truncated must preserve search_resume");
    assert!(
        resume_off > 0 && resume_off <= pre_cap.len() as u64,
        "unexpected search_resume offset: {resume_off} (cap={})",
        pre_cap.len()
    );

    // 2. Dual-stream Both: saturated stdout keeps spamming while stderr emits target after 80ms;
    //    wait_event count stays minimal (no busy wakeup loop on stdout).
    let err_job = Arc::clone(&job);
    let err_writer = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        err_job.handle.stderr().push(b"READY_ON_STDERR\n");
    });
    let both_matcher =
        TextMatcher::Literal(LiteralFinder::new(&["READY_ON_STDERR".to_string()], false));
    let both_abort_finder = LiteralFinder::new(&["FATAL_BOTH".to_string()], false);
    let both_plan = WaitPlan {
        ready_stream: Some(StreamSelection::Both),
        abort_stream: Some(StreamSelection::Both),
        query: ScanQuery {
            ready: Some(&both_matcher),
            ready_line_end: None,
            abort: AbortQuery {
                literals: Some(&both_abort_finder),
                error_regex: Some(error_abort_regex()),
            },
            strip_ansi: true,
        },
    };
    let wait_calls = AtomicUsize::new(0);
    let job_ref: &JobRecord = &job;
    let both_res = run_wait_loop_with(
        WaitStreams::from_job(job_ref),
        &both_plan,
        &WaitOptions {
            wait_ms: 5_000,
            ..WaitOptions::default()
        },
        CancellationToken::new(),
        || job_ref.is_running(),
        |wait_ms, cancel, observed| {
            wait_calls.fetch_add(1, Ordering::Relaxed);
            async move {
                wait_for_job_event_since(job_ref, wait_ms, &cancel, Some(observed)).await;
            }
        },
    )
    .await;
    assert_eq!(both_res.wait_reason, "matched");
    let bm = both_res.matched.expect("stderr ready match");
    assert_eq!(bm.stream, "stderr");
    assert_eq!(bm.text, "READY_ON_STDERR");
    let wait_calls = wait_calls.load(Ordering::Relaxed);
    assert!(
        wait_calls <= 4,
        "expected minimal wait_event calls with capped stdout, got {wait_calls}"
    );

    let _ = err_writer.await;
    stop_spam.cancel();
    let _ = spammer.await;
    reg.kill_all_jobs().await;

    // 3. `wait_for_port` + `abort_on_text` with saturated spamming stdout continues waiting for
    //    the TCP port and returns `"listening"` when the port binds ~80ms later.
    let ps_exe = system_exe(r"WindowsPowerShell\v1.0\powershell.exe");
    if !ps_exe.is_file() {
        let _ = crate::shared::require_env_test(
            "text_wait_stops_spinning_on_spill_cap_saturation_and_preserves_port_abort_wait: Windows PowerShell unavailable",
        );
        return;
    }

    let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("bind probe port");
    let port = probe.local_addr().expect("probe addr").port();
    drop(probe);

    let script = format!(
        "Start-Sleep -Milliseconds 80; \
         $l = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, {port}); \
         $l.Start(); Start-Sleep -Seconds 15; $l.Stop()"
    );
    let spawned_ps = spawn_process(&SpawnSpec {
        executable: ps_exe,
        args: vec![
            "-NoProfile".to_string(),
            "-NonInteractive".to_string(),
            "-Command".to_string(),
            script,
        ],
        cwd: std::env::temp_dir(),
        env: Vec::new(),
        has_stdin: false,
        merge_stderr: false,
        use_job: true,
    })
    .expect("spawn powershell listener");
    let ps_handle = ProcessHandle::from_spawned(ProcessHandleArgs {
        spawned: spawned_ps,
        runtime: Runtime::Pwsh,
        cwd: std::env::temp_dir(),
        merge_stderr: false,
        stdout_encoding: StreamEncoding::Auto,
        stderr_encoding: StreamEncoding::Auto,
        strip_ansi: true,
        spill_dir: None,
        stdout_tap: None,
        stderr_tap: None,
        stdin_bytes: None,
        temp_script: None,
    })
    .expect("wrap ps handle");
    let port_job = reg
        .register_job(JobRegistration {
            mode: JobMode::Background,
            audit_id: None,
            runtime: Runtime::Pwsh,
            command: "port wait spill saturation".into(),
            cwd: std::env::temp_dir().display().to_string(),
            handle: ps_handle,
            requested_timeout_ms: 20_000,
            queued_ms: 0,
            warnings: Vec::new(),
            spawn_error: None,
        })
        .expect("register port job");

    port_job
        .handle
        .stdout()
        .saturate_without_spill_for_test(b"SATURATED_PORT_STDOUT\n");
    let port_spam_job = Arc::clone(&port_job);
    let stop_port_spam = CancellationToken::new();
    let port_spam_cancel = stop_port_spam.clone();
    let port_spammer = tokio::spawn(async move {
        while !port_spam_cancel.is_cancelled() {
            port_spam_job
                .handle
                .stdout()
                .push(b"noisy-port-bytes-past-cap\n");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });

    let port_spec_stdout = ReadyPortSpec {
        port,
        abort_on_text: vec!["FATAL_PORT_ABORT".to_string()],
        abort_on_error: true,
        abort_stream: StreamSelection::Stdout,
        case_insensitive: false,
    };
    let port_out = wait_for_port(
        &port_job,
        &port_spec_stdout,
        &WaitOptions {
            wait_ms: 10_000,
            ..WaitOptions::default()
        },
        CancellationToken::new(),
    )
    .await;
    assert_eq!(
        port_out.wait_reason, "listening",
        "log_truncated abort monitor must not abort or short-circuit port wait: {port_out:?}"
    );
    assert_eq!(port_out.port, port);
    assert_eq!(port_out.owned_by_job, Some(true));

    let port_spec_both = ReadyPortSpec {
        abort_stream: StreamSelection::Both,
        ..port_spec_stdout
    };
    let port_out_both = wait_for_port(
        &port_job,
        &port_spec_both,
        &WaitOptions {
            wait_ms: 5_000,
            ..WaitOptions::default()
        },
        CancellationToken::new(),
    )
    .await;
    assert_eq!(port_out_both.wait_reason, "listening");

    stop_port_spam.cancel();
    let _ = port_spammer.await;
    reg.kill_all_jobs().await;
}
