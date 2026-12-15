use super::*;
use crate::output::ChannelConfig;

#[test]
fn mixed_verify_lines_survive_contiguous_and_overlapping_captures() {
    let ch = OutputChannel::with_config(ChannelConfig::default());
    ch.push("中\n".as_bytes());
    ch.push(b"error: \xd6\xd0\n");
    ch.finish();
    let len = ch.total_bytes() as usize;
    for limits in [(len, 0), (1, len - 1), (2, len)] {
        let capture = decode_capture(
            &ch,
            limits,
            StreamEncoding::Auto,
            None,
            encoding_rs::GB18030,
        );
        assert_eq!(capture.text, "中\nerror: 中\n");
        assert_eq!(capture.gap, None);
    }
}

#[test]
fn large_capture_reports_the_raw_gap_between_complete_utf8_scalars() {
    let cap = crate::shared::limits::MAX_INLINE_VERIFY_STREAM_BYTES;
    let prefix = "\nerror: 中";
    let suffix = "尾部\n";
    // The head ends one byte into 文, and the tail starts two bytes into 🚀.
    let head_end = cap - MAX_COMPACT_TAIL_BYTES - 1;
    let ch = OutputChannel::with_config(ChannelConfig {
        memory_cap: head_end + 4,
        tail_capacity: MAX_COMPACT_TAIL_BYTES + 3,
        spill_cap: 0,
        ..ChannelConfig::default()
    });
    ch.push(&vec![b'x'; head_end - prefix.len()]);
    ch.push(prefix.as_bytes());
    ch.push("文🚀".as_bytes());
    ch.push(suffix.as_bytes());
    ch.push(&vec![b'y'; MAX_COMPACT_TAIL_BYTES - 2 - suffix.len()]);
    ch.finish();
    let capture = capture_stream(&ch, None);
    assert_eq!(capture.gap, Some(head_end as u64..head_end as u64 + 7));
    assert!(
        capture
            .text
            .contains("error: 中\n...[truncated 7 bytes]...\n尾部\n")
    );
}

#[test]
fn complete_gb18030_characters_at_the_gap_are_not_utf8_fragments() {
    // E4 B8 looks like a UTF-8 prefix, B0 A1 like two continuation bytes.
    let (first, _) = encoding_rs::GB18030.decode_without_bom_handling(b"\xe4\xb8");
    for context in [0, 3] {
        let ch = OutputChannel::with_config(ChannelConfig {
            memory_cap: 2 + context,
            tail_capacity: 2 + context,
            spill_cap: 0,
            ..ChannelConfig::default()
        });
        ch.push(b"\xe4\xb8---\xb0\xa1");
        ch.finish();
        for enc in [StreamEncoding::Auto, StreamEncoding::Gb18030] {
            let capture = decode_capture(&ch, (2, 2), enc, None, encoding_rs::GB18030);
            assert_eq!(
                capture.text,
                format!("{first}\n...[truncated 3 bytes]...\n啊")
            );
            assert_eq!(capture.gap, Some(2..5));
        }
    }
}

#[test]
fn mixed_capture_aligns_utf8_edges_when_the_spill_is_unavailable() {
    let prefix = "error: 中";
    let middle = "文 omitted 中";
    let suffix = "文\n";
    let head = 3 + prefix.len();
    let tail = suffix.len() + 2;
    let ch = OutputChannel::with_config(ChannelConfig {
        memory_cap: head + 1,
        tail_capacity: tail + 2,
        spill_cap: 0,
        ..ChannelConfig::default()
    });
    ch.push(b"\xd6\xd0\n");
    ch.push(format!("{prefix}{middle}{suffix}").as_bytes());
    ch.push(b"\xd6\xd0");
    ch.finish();
    let capture = decode_capture(
        &ch,
        (head + 1, tail + 2),
        StreamEncoding::Auto,
        None,
        encoding_rs::GB18030,
    );
    assert_eq!(
        capture.text,
        format!(
            "中\n{prefix}\n...[truncated {} bytes]...\n{suffix}中",
            middle.len()
        )
    );
    assert_eq!(capture.gap, Some(head as u64..(head + middle.len()) as u64));
}

#[test]
fn compact_and_digest_disclose_only_actual_gaps() {
    struct Compactor;
    impl BuildOutputCompactor for Compactor {
        fn compact(&self, _input: &CompactCommandInput<'_>) -> Option<String> {
            Some("test summary".to_string())
        }
    }
    let ch = OutputChannel::with_config(ChannelConfig {
        memory_cap: 16,
        tail_capacity: 8,
        spill_cap: 16,
        ..ChannelConfig::default()
    });
    let empty = OutputChannel::with_config(ChannelConfig::default());
    let digest_args = super::super::DigestChannelsArgs {
        stdout: &ch,
        stderr: &empty,
        include_stdout: true,
        include_stderr: true,
        merge_stderr: false,
        screen_budget: Some(1200),
        encoding: None,
        strip_ansi: false,
    };
    assert!(super::super::digest_channels_to_budget(&digest_args, str::len).is_none());
    assert!(capture_channel_for_compact(&empty).is_empty());
    ch.push(&[b'x'; 128]);
    ch.finish();
    let args = CompactChannelsArgs {
        stdout: &ch,
        stderr: &empty,
        merge_stderr: false,
        include_stdout: true,
        include_stderr: true,
        exit_code: Some(0),
        timed_out: false,
        cwd: Path::new("."),
        compactor: &Compactor,
        screen_budget: Some(1200),
        encoding: None,
    };
    let summary = compact_channels_to_budget(&args, str::len).unwrap();
    let digest = super::super::digest_channels_to_budget(&digest_args, str::len).unwrap();
    for result in [summary, digest] {
        assert!(
            result.starts_with("[stdout bytes 16..120 not scanned]\n"),
            "{result}"
        );
    }
    ch.remove_spill_file();
}
#[test]
fn bounded_spill_capture_retains_middle_diagnostic() {
    let ch = OutputChannel::with_config(ChannelConfig::default());
    ch.push(&vec![b'x'; 600 * 1024]);
    ch.push(b"\nerror: middle diagnostic\n");
    ch.push(&vec![b'x'; 128 * 1024]);
    ch.finish();
    let text = capture_channel_for_compact(&ch);
    assert!(
        text.contains("error: middle diagnostic"),
        "middle lost in capture"
    );
    assert!(!text.contains("...[truncated"));
    ch.remove_spill_file();
}

#[test]
fn explicit_gb18030_capture_aligns_multibyte_head_and_tail_boundaries() {
    let payload = encoding_rs::GB18030
        .encode("前文中文🚀---中间内容---后文中文🚀")
        .0;
    let ch = OutputChannel::with_config(ChannelConfig {
        memory_cap: 128,
        tail_capacity: 128,
        spill_cap: 128,
        ..ChannelConfig::default()
    });
    ch.push(&payload);
    ch.finish();
    // Cut head mid-2-byte char (5 bytes = 2 chars + 1 lead byte) and tail mid-4-byte char.
    for (head_cap, tail_cap) in [(5, 7), (9, 5), (10, 6)] {
        let capture = decode_capture(
            &ch,
            (head_cap, tail_cap),
            StreamEncoding::Gb18030,
            None,
            encoding_rs::GB18030,
        );
        assert!(
            !capture.text.contains('\u{FFFD}'),
            "head_cap={head_cap} tail_cap={tail_cap} leaked replacement char: {:?}",
            capture.text
        );
        assert!(
            capture.text.starts_with("前文"),
            "unexpected head: {:?}",
            capture.text
        );
        assert!(
            capture.text.ends_with("🚀"),
            "unexpected tail: {:?}",
            capture.text
        );
    }
    ch.remove_spill_file();
}
