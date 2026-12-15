use super::*;
use agyrs_core::process::decode_process_segment;

#[test]
fn verify_preview_decodes_split_signatures_and_noncontiguous_utf16_fragments() {
    for encode in [u16::to_le_bytes as fn(u16) -> [u8; 2], u16::to_be_bytes] {
        let suffix = "\u{feff}tail-结束\n";
        let text = format!("A🚀omitted-🚀{suffix}");
        let raw: Vec<_> = format!("\u{feff}{text}")
            .encode_utf16()
            .flat_map(encode)
            .collect();
        // The 7-byte head and 21-byte tail both bisect surrogate pairs.
        for cap in [28, raw.len(), 4 * raw.len()] {
            let limits = preview_limits(cap);
            let ch = preview_channel(limits);
            for byte in raw.chunks(1) {
                ch.push(byte);
            }
            ch.finish();
            let (preview, truncated) = capture_verify_preview(&ch, limits, None);
            assert_eq!(
                capture_verify_preview(&ch, limits, Some(decode_process_segment)),
                (preview.clone(), truncated)
            );
            if cap < raw.len() {
                let gap = raw.len() - 4 - 2 * suffix.encode_utf16().count();
                assert_eq!(
                    preview,
                    format!("A\n...[truncated {gap} bytes]...\n{suffix}")
                );
                assert!(truncated);
            } else {
                assert_eq!(preview, text);
                assert!(!truncated);
            }
        }
    }
}

#[test]
fn verify_preview_counts_split_utf8_bytes_in_the_gap() {
    let prefix = "error: 中";
    for split in 1..=3 {
        let limits = preview_limits(4 * (prefix.len() + split));
        let suffix = "x".repeat(limits.1 - (4 - split));
        let ch = preview_channel(limits);
        ch.push(format!("{prefix}🚀omit🚀{suffix}").as_bytes());
        ch.finish();
        assert_eq!(
            capture_verify_preview(&ch, limits, None),
            (
                format!("{prefix}\n...[truncated 12 bytes]...\n{suffix}"),
                true
            )
        );
    }
}

#[test]
fn verify_preview_preserves_custom_decoder_and_seam_flags_without_a_bom() {
    let limits = preview_limits(8);
    let ch = preview_channel(limits);
    ch.push(b"abcdefghij");
    ch.finish();
    let (preview, truncated) = capture_verify_preview(
        &ch,
        limits,
        Some(|bytes, start, end| format!("{start}/{end}:{}", String::from_utf8_lossy(bytes))),
    );
    assert!(truncated);
    assert_eq!(
        preview,
        "false/true:ab\n...[truncated 2 bytes]...\ntrue/false:efghij"
    );

    let limits = preview_limits(32);
    let other = preview_channel(limits);
    other.push(&encoding_rs::GB18030.encode("错误🚀").0);
    other.finish();
    assert_eq!(
        capture_verify_preview(&other, limits, Some(decode_process_segment)),
        ("错误🚀".to_owned(), false)
    );
}
