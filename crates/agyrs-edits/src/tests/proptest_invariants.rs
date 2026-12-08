//! Lightweight `proptest!` property-based invariants for `eol_splice`, `patch_parse`,
//! `reindent`, and `regex_match`.

use crate::parse::patch_parse::parse_patch;
use crate::plan::diagnostics::compute_line_starts;
use crate::plan::eol_splice::apply_spans_lossless_bytes;
use crate::plan::hunk_plan::plan_hunks_for_content;
use crate::plan::matcher::{HunkMatchContext, SingleHunkOutcome, match_trailing_ws_fallback};
use crate::plan::regex_match::match_regex_hunk;
use crate::plan::reindent::{
    FileIndentStyle, detect_file_indent_step, get_leading_whitespace, reindent_replacement,
};
use crate::types::{EditHunk, MatchSpan};
use agyrs_core::encoding::{
    DetectedEncoding, RequestedEncoding, decode_text_buffer, encode_text_buffer_strict,
};
use proptest::prelude::*;
use similar::TextDiff;

fn lite_cfg() -> ProptestConfig {
    ProptestConfig {
        cases: 64,
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

fn safe_text_chars() -> impl Strategy<Value = String> {
    const CHARS: &[char] = &[
        'a', 'Z', '0', ' ', '\t', 'α', '中', '€', '😀', '$', '\\', '(', ')',
    ];
    prop::collection::vec(prop::sample::select(CHARS), 0..16).prop_map(|v| v.into_iter().collect())
}

fn indent_prefix_strategy() -> impl Strategy<Value = String> {
    const WS: &[char] = &[' ', '\t'];
    prop::collection::vec(prop::sample::select(WS), 0..10).prop_map(|v| v.into_iter().collect())
}

fn encoding_mode_strategy() -> impl Strategy<Value = (DetectedEncoding, bool)> {
    prop::sample::select(
        &[
            (DetectedEncoding::Utf8, false),
            (DetectedEncoding::Utf8, true),
            (DetectedEncoding::Utf16Le, false),
            (DetectedEncoding::Utf16Le, true),
            (DetectedEncoding::Utf16Be, false),
            (DetectedEncoding::Utf16Be, true),
            (DetectedEncoding::Gb18030, false),
        ][..],
    )
}

fn requested_for(enc: DetectedEncoding) -> RequestedEncoding {
    match enc {
        DetectedEncoding::Utf8 => RequestedEncoding::Utf8,
        DetectedEncoding::Utf16Le => RequestedEncoding::Utf16Le,
        DetectedEncoding::Utf16Be => RequestedEncoding::Utf16Be,
        DetectedEncoding::Gb18030 => RequestedEncoding::Gb18030,
    }
}

fn render_mixed_eol_lines(lines: &[(String, bool)], trailing_eol: bool) -> String {
    let mut out = String::new();
    for (idx, (body, is_crlf)) in lines.iter().enumerate() {
        out.push_str(body);
        if idx + 1 < lines.len() || trailing_eol {
            out.push_str(if *is_crlf { "\r\n" } else { "\n" });
        }
    }
    out
}

proptest! {
    #![proptest_config(lite_cfg())]

    #[test]
    fn eol_splice_preserves_mixed_eol_and_multibyte_encoding_roundtrip(
        lines in prop::collection::vec((safe_text_chars(), any::<bool>()), 2..10),
        trailing_eol in any::<bool>(),
        edit_idx_raw in 0usize..10,
        second_edit_raw in 0usize..10,
        new_body_a in safe_text_chars(),
        new_body_b in safe_text_chars(),
        whole_doc_span in any::<bool>(),
        enc_mode in encoding_mode_strategy(),
    ) {
        let (encoding, has_bom) = enc_mode;
        let idx_a = edit_idx_raw % lines.len();
        let idx_b = second_edit_raw % lines.len();

        let raw_text = render_mixed_eol_lines(&lines, trailing_eol);
        let raw_bytes = encode_text_buffer_strict(&raw_text, encoding, has_bom, "prop.txt")
            .expect("encode initial");
        let norm_orig = raw_text.replace("\r\n", "\n");

        let mut expected_lines = lines.clone();
        expected_lines[idx_a].0 = new_body_a;
        if whole_doc_span {
            expected_lines[idx_b].0 = new_body_b;
        }
        let expected_raw = render_mixed_eol_lines(&expected_lines, trailing_eol);
        let expected_norm = expected_raw.replace("\r\n", "\n");

        let span = if whole_doc_span {
            MatchSpan {
                start: 0,
                end: norm_orig.len(),
                replacement: expected_norm,
                hunk_index: 0,
            }
        } else {
            let mut offset = 0usize;
            for (i, (body, _)) in lines.iter().enumerate() {
                if i == idx_a {
                    break;
                }
                offset += body.len() + 1;
            }
            let old_len = lines[idx_a].0.len();
            MatchSpan {
                start: offset,
                end: offset + old_len,
                replacement: expected_lines[idx_a].0.clone(),
                hunk_index: 0,
            }
        };

        let out_bytes = apply_spans_lossless_bytes(
            &raw_bytes,
            &raw_text,
            &norm_orig,
            &[span],
            encoding,
            has_bom,
            "prop.txt",
        )
        .expect("lossless splice");

        let decoded = decode_text_buffer(&out_bytes, "prop.txt", requested_for(encoding), true)
            .expect("decode roundtrip");
        prop_assert_eq!(decoded.encoding, encoding);
        prop_assert_eq!(decoded.has_bom, has_bom);
        prop_assert_eq!(decoded.raw_content, expected_raw);
    }

    #[test]
    fn eol_splice_gb18030_raw_bytes_and_noop_identity(
        prefix_crlf in any::<bool>(),
        mid_crlf in any::<bool>(),
        suffix_crlf in any::<bool>(),
        new_mid in safe_text_chars(),
        enc_mode in encoding_mode_strategy(),
        noop_lines in prop::collection::vec((safe_text_chars(), any::<bool>()), 1..6),
    ) {
        // Legacy GB18030 0x80 byte on untouched lines must stay verbatim 0x80 (not [0xA2, 0xE3]).
        let mut raw_gb = vec![0x80];
        raw_gb.extend_from_slice(if prefix_crlf { b"\r\n" } else { b"\n" });
        let prefix_len = raw_gb.len();
        raw_gb.extend_from_slice(&[0xD6, 0xD0]); // "中"
        raw_gb.extend_from_slice(if mid_crlf { b"\r\n" } else { b"\n" });
        let suffix_start = raw_gb.len();
        raw_gb.push(0x80);
        raw_gb.extend_from_slice(if suffix_crlf { b"\r\n" } else { b"\n" });

        let decoded = decode_text_buffer(&raw_gb, "gb.txt", RequestedEncoding::Gb18030, true)
            .expect("decode gb");
        let norm = decoded.raw_content.replace("\r\n", "\n");
        let start = norm.find('中').expect("find CJK");
        let span = MatchSpan {
            start,
            end: start + '中'.len_utf8(),
            replacement: new_mid.clone(),
            hunk_index: 0,
        };
        let out_gb = apply_spans_lossless_bytes(
            &raw_gb,
            &decoded.raw_content,
            &norm,
            &[span],
            DetectedEncoding::Gb18030,
            false,
            "gb.txt",
        )
        .expect("gb splice");
        prop_assert_eq!(&out_gb[..prefix_len], &raw_gb[..prefix_len]);
        let suffix_len = raw_gb.len() - suffix_start;
        prop_assert_eq!(&out_gb[out_gb.len() - suffix_len..], &raw_gb[suffix_start..]);
        let round = decode_text_buffer(&out_gb, "gb.txt", RequestedEncoding::Gb18030, true)
            .expect("decode gb roundtrip");
        let expected_eol_mid = if mid_crlf { "\r\n" } else { "\n" };
        let expected_eol_pre = if prefix_crlf { "\r\n" } else { "\n" };
        let expected_eol_suf = if suffix_crlf { "\r\n" } else { "\n" };
        let expected_str = format!(
            "€{expected_eol_pre}{new_mid}{expected_eol_mid}€{expected_eol_suf}"
        );
        prop_assert_eq!(round.raw_content, expected_str);

        // No-op span must return byte-for-byte identical output across all encodings.
        let (encoding, has_bom) = enc_mode;
        let noop_raw = render_mixed_eol_lines(&noop_lines, true);
        let noop_bytes = encode_text_buffer_strict(&noop_raw, encoding, has_bom, "noop.txt")
            .expect("encode noop");
        let noop_norm = noop_raw.replace("\r\n", "\n");
        let noop_span = MatchSpan {
            start: 0,
            end: noop_norm.len(),
            replacement: noop_norm.clone(),
            hunk_index: 0,
        };
        let out_noop = apply_spans_lossless_bytes(
            &noop_bytes,
            &noop_raw,
            &noop_norm,
            &[noop_span],
            encoding,
            has_bom,
            "noop.txt",
        )
        .expect("noop splice");
        prop_assert_eq!(out_noop, noop_bytes);
    }

    #[test]
    fn patch_parse_arbitrary_input_never_panics(
        parts in prop::collection::vec(
            prop_oneof![
                Just("--- a/f\n".to_string()),
                Just("+++ b/f\n".to_string()),
                Just("diff --git a/f b/f\n".to_string()),
                Just("@@ -1,2 +1,2 @@\n".to_string()),
                Just("@@ @@\n".to_string()),
                Just("@@ -0,0 +1 @@\n".to_string()),
                Just("\\ No newline at end of file\n".to_string()),
                Just(" ".to_string()),
                Just("-".to_string()),
                Just("+".to_string()),
                Just("\r\n".to_string()),
                Just("\n".to_string()),
                safe_text_chars(),
            ],
            0..24,
        )
    ) {
        let patch_text: String = parts.concat();
        let _ = parse_patch(&patch_text);
    }

    #[test]
    fn patch_parse_valid_unified_diff_roundtrips_content(
        old_bodies in prop::collection::vec(safe_text_chars(), 1..12),
        keep_mask in prop::collection::vec(any::<bool>(), 1..12),
        old_trailing_nl in any::<bool>(),
        new_bodies in prop::collection::vec(safe_text_chars(), 0..12),
        new_trailing_nl in any::<bool>(),
        radius in 1usize..=3,
    ) {
        let old_lines: Vec<String> = old_bodies
            .iter()
            .enumerate()
            .map(|(i, b)| format!("L{i}:{b}"))
            .collect();
        let mut new_lines = Vec::new();
        for (i, line) in old_lines.iter().enumerate() {
            if keep_mask.get(i).copied().unwrap_or(false) {
                new_lines.push(line.clone());
            } else if let Some(body) = new_bodies.get(i) {
                new_lines.push(format!("N{i}:{body}"));
            }
        }
        for (j, body) in new_bodies.iter().enumerate().skip(old_lines.len()) {
            new_lines.push(format!("X{j}:{body}"));
        }

        let mut old_text = old_lines.join("\n");
        if old_trailing_nl {
            old_text.push('\n');
        }
        let mut new_text = new_lines.join("\n");
        if !new_lines.is_empty() && new_trailing_nl {
            new_text.push('\n');
        }
        prop_assume!(old_text != new_text);

        let diff = TextDiff::from_lines(&old_text, &new_text)
            .unified_diff()
            .context_radius(radius)
            .header("a/prop.txt", "b/prop.txt")
            .to_string();
        let hunks = parse_patch(&diff).expect("valid unified diff must parse");
        let planned = plan_hunks_for_content(&old_text, &hunks, "prop.txt", None);
        prop_assert!(
            planned.errors.is_empty(),
            "patch roundtrip failed: {:?}\ndiff:\n{diff}",
            planned.errors
        );
        prop_assert_eq!(planned.new_normalized, new_text);
    }

    #[test]
    fn reindent_preserves_line_count_and_trailing_newline(
        raw_lines in prop::collection::vec((indent_prefix_strategy(), safe_text_chars()), 1..12),
        trailing_nl in any::<bool>(),
        target_base in indent_prefix_strategy(),
        file_base in indent_prefix_strategy(),
        uses_tabs in any::<bool>(),
        step in 0usize..=8,
    ) {
        let joined = raw_lines
            .iter()
            .map(|(ws, body)| {
                let non_ws = body.trim_start_matches([' ', '\t']);
                format!("{ws}{non_ws}")
            })
            .collect::<Vec<_>>()
            .join("\n");
        let norm_replacement = if trailing_nl {
            format!("{joined}\n")
        } else {
            joined
        };

        let detected = detect_file_indent_step(&norm_replacement, &file_base);
        prop_assert!(detected.step >= 1);

        let out = reindent_replacement(
            &norm_replacement,
            &target_base,
            &file_base,
            FileIndentStyle { uses_tabs, step },
        );
        let last_line_non_blank = norm_replacement
            .split('\n')
            .next_back()
            .is_some_and(|line| !line.trim().is_empty());
        if trailing_nl || last_line_non_blank {
            prop_assert_eq!(out.ends_with('\n'), norm_replacement.ends_with('\n'));
        }
        prop_assert_eq!(out.split('\n').count(), norm_replacement.split('\n').count());
        for (in_line, out_line) in norm_replacement.split('\n').zip(out.split('\n')) {
            if !in_line.trim().is_empty() {
                let in_lead = get_leading_whitespace(in_line);
                let out_lead = get_leading_whitespace(out_line);
                prop_assert_eq!(&out_line[out_lead.len()..], &in_line[in_lead.len()..]);
            } else {
                prop_assert!(out_line.trim().is_empty());
            }
        }
    }

    #[test]
    fn regex_match_dollar_backslash_templates_and_utf8_never_panic(
        content_lines in prop::collection::vec(safe_text_chars(), 1..8),
        pattern_choice in prop_oneof![
            safe_text_chars(),
            prop::sample::select(&[
                "a+",
                "(a+)",
                "(?P<k>[a-z]+)",
                "(a)(0)",
                "(中|α)+",
                "^.*$",
                "[",
                "()",
                "(?=x)",
            ][..]).prop_map(str::to_string),
        ],
        rep_tokens in prop::collection::vec(
            prop_oneof![
                Just("$".to_string()),
                Just("$$".to_string()),
                Just("$&".to_string()),
                Just("$`".to_string()),
                Just("$'".to_string()),
                Just("$0".to_string()),
                Just("$1".to_string()),
                Just("$2".to_string()),
                Just("$99".to_string()),
                Just("${1}".to_string()),
                Just("$<k>".to_string()),
                Just("${k}".to_string()),
                Just("${missing}".to_string()),
                Just(r"\1".to_string()),
                Just(r"\2".to_string()),
                Just(r"\\1".to_string()),
                Just(r"\9".to_string()),
                Just("\\".to_string()),
                safe_text_chars(),
            ],
            0..12,
        ),
        flags in prop::sample::select(&[None, Some("i"), Some("m"), Some("s"), Some("g"), Some("u"), Some("ims"), Some("z")][..]),
        replace_all in any::<bool>(),
    ) {
        let content = content_lines.join("\n");
        let replacement: String = rep_tokens.concat();
        let line_starts = compute_line_starts(&content);
        let hunk = EditHunk {
            target: pattern_choice.clone(),
            replacement: replacement.clone(),
            regex: true,
            regex_flags: flags.map(str::to_string),
            replace_all,
            ..Default::default()
        };
        let ctx = HunkMatchContext {
            normalized_content: &content,
            line_starts: &line_starts,
            window_start: 0,
            window_end: content.len(),
            norm_target: &pattern_choice,
            norm_replacement: &replacement,
            hunk: &hunk,
            idx: 0,
            display_path: "prop.txt",
            has_range: false,
            range_note: "",
        };

        if let SingleHunkOutcome::Matched { spans, .. } = match_regex_hunk(&ctx) {
            let mut prev_end = 0usize;
            for sp in spans {
                prop_assert!(sp.start < sp.end);
                prop_assert!(sp.end <= content.len());
                prop_assert!(sp.start >= prev_end);
                prop_assert!(content.is_char_boundary(sp.start));
                prop_assert!(content.is_char_boundary(sp.end));
                prev_end = sp.end;
            }
        }
    }

    #[test]
    fn trailing_ws_fallback_never_splits_mid_line_or_identifier_when_target_ends_with_ws(
        lines in prop::collection::vec(
            (
                prop::collection::vec(
                    prop::sample::select(&['a', 'b', 'c', '_', '0', ' ', ';', '中'][..]),
                    1..12,
                )
                .prop_map(|v| v.into_iter().collect::<String>()),
                0usize..4,
            ),
            1..8,
        ),
        trailing_nl in any::<bool>(),
        target_word in prop::collection::vec(
            prop::sample::select(&['a', 'b', 'c', '_', '0', ' '][..]),
            0..5,
        )
        .prop_map(|v| {
            let mut s = String::from("a");
            for ch in v {
                s.push(ch);
            }
            s
        }),
        use_tab in any::<bool>(),
        replace_all in any::<bool>(),
    ) {
        let mut content = String::new();
        for (i, (body, spaces)) in lines.iter().enumerate() {
            if i > 0 {
                content.push('\n');
            }
            content.push_str(body);
            for _ in 0..*spaces {
                content.push(if use_tab { '\t' } else { ' ' });
            }
        }
        if trailing_nl {
            content.push('\n');
        }
        let target = format!("{target_word}{}", if use_tab { "\t" } else { " " });
        let trimmed_target = target.trim_end_matches([' ', '\t']);

        let line_starts = compute_line_starts(&content);
        let hunk = EditHunk {
            target: target.clone(),
            replacement: "REPLACED".to_string(),
            replace_all,
            ..Default::default()
        };
        let ctx = HunkMatchContext {
            normalized_content: &content,
            line_starts: &line_starts,
            window_start: 0,
            window_end: content.len(),
            norm_target: &target,
            norm_replacement: "REPLACED",
            hunk: &hunk,
            idx: 0,
            display_path: "prop.txt",
            has_range: false,
            range_note: "",
        };

        if let Some((spans, _)) = match_trailing_ws_fallback(&ctx) {
            let starts_word = trimmed_target
                .as_bytes()
                .first()
                .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_');
            let mut prev_end = 0usize;
            for sp in spans {
                prop_assert!(sp.start < sp.end);
                prop_assert!(sp.end <= content.len());
                prop_assert!(sp.start >= prev_end);
                prop_assert!(content.is_char_boundary(sp.start));
                prop_assert!(content.is_char_boundary(sp.end));
                prop_assert!(
                    sp.end == content.len() || content.as_bytes()[sp.end] == b'\n',
                    "trailing-ws match must end at line end/EOF: content={:?}, span={:?}",
                    content,
                    &content[sp.start..sp.end]
                );
                if starts_word && sp.start > 0 {
                    let prev = content.as_bytes()[sp.start - 1];
                    prop_assert!(
                        !(prev.is_ascii_alphanumeric() || prev == b'_'),
                        "word-start trailing-ws match split identifier: content={:?}, span={:?}",
                        content,
                        &content[sp.start..sp.end]
                    );
                }
                prev_end = sp.end;
            }
        }
    }
}
