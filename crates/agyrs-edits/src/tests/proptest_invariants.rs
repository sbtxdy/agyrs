//! Lightweight `proptest!` property-based invariants for `eol_splice`, `patch_parse`,
//! `reindent`, and `regex_match`.

use crate::commit::fs_ops::DirCaseCache;
use crate::commit::transaction::{commit_planned_writes, rollback_committed_receipt};
use crate::lock_diagnostics::LockConflicts;
use crate::parse::patch_parse::parse_patch;
use crate::plan::anchored::{convert_spans_to_line_insertions, match_anchored_range_hunk};
use crate::plan::diagnostics::compute_line_starts;
use crate::plan::eol_splice::apply_spans_lossless_bytes;
use crate::plan::hunk_plan::plan_hunks_for_content;
use crate::plan::matcher::{
    HunkMatchContext, IgnoreIndentOutcome, SingleHunkOutcome, match_ignore_indent_fallback,
    match_trailing_ws_fallback,
};
use crate::plan::planner::{HunkOptions, HunkSource};
use crate::plan::regex_match::match_regex_hunk;
use crate::plan::reindent::{
    FileIndentStyle, detect_file_indent_step, get_leading_whitespace, measure_indent_cols,
    reindent_replacement,
};
use crate::plan::rename_plan::plan_rename_batch;
use crate::tests::TestDir;
use crate::types::{EditHunk, InsertMode, MatchSpan, MergedEditEntry};
use agyrs_core::encoding::{
    DetectedEncoding, RequestedEncoding, decode_text_buffer, encode_text_buffer_strict,
};
use proptest::prelude::*;
use similar::TextDiff;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;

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
        let planned = plan_hunks_for_content(
            &HunkSource::new(Path::new("prop.txt"), &old_text, None),
            &hunks, "prop.txt", None, false, Vec::new(), Vec::new(),
        );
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

        let file_style = FileIndentStyle { uses_tabs, step };
        let out = reindent_replacement(&norm_replacement, &target_base, &file_base, file_style);
        let last_line_non_blank = norm_replacement
            .split('\n')
            .next_back()
            .is_some_and(|line| !line.trim().is_empty());
        if trailing_nl || last_line_non_blank {
            prop_assert_eq!(out.ends_with('\n'), norm_replacement.ends_with('\n'));
        }
        prop_assert_eq!(out.split('\n').count(), norm_replacement.split('\n').count());

        let target_base_cols = measure_indent_cols(&target_base, 4);
        let file_base_cols = measure_indent_cols(&file_base, 4);
        let mut out_lead_by_in_cols: BTreeMap<usize, &str> = BTreeMap::new();
        for (in_line, out_line) in norm_replacement.split('\n').zip(out.split('\n')) {
            if !in_line.trim().is_empty() {
                let in_lead = get_leading_whitespace(in_line);
                let out_lead = get_leading_whitespace(out_line);
                prop_assert_eq!(&out_line[out_lead.len()..], &in_line[in_lead.len()..]);

                let in_cols = measure_indent_cols(in_lead, 4);
                let out_cols = measure_indent_cols(out_lead, 4);
                if let Some(prev_out_lead) = out_lead_by_in_cols.insert(in_cols, out_lead) {
                    prop_assert_eq!(out_lead, prev_out_lead);
                }

                match in_cols.cmp(&target_base_cols) {
                    std::cmp::Ordering::Equal => {
                        prop_assert_eq!(out_lead, file_base.as_str());
                        prop_assert_eq!(out_cols, file_base_cols);
                    }
                    std::cmp::Ordering::Greater => {
                        let Some(added) = out_lead.strip_prefix(file_base.as_str()) else {
                            return Err(TestCaseError::fail(format!(
                                "expected out_lead {out_lead:?} to start with file_base {file_base:?}"
                            )));
                        };
                        prop_assert!(!added.is_empty());
                        prop_assert!(out_cols > file_base_cols);
                        if uses_tabs {
                            prop_assert!(
                                added.trim_start_matches('\t').bytes().all(|b| b == b' '),
                                "tabs must precede spaces in added indent: {added:?}"
                            );
                        } else {
                            prop_assert!(
                                added.bytes().all(|b| b == b' '),
                                "space-style file must only add spaces: {added:?}"
                            );
                        }
                    }
                    std::cmp::Ordering::Less => {
                        if file_base_cols == 0 {
                            prop_assert_eq!(out_lead, "");
                        } else {
                            prop_assert!(out_cols < file_base_cols);
                        }
                        if uses_tabs {
                            let rem_spaces = out_lead.trim_start_matches('\t');
                            prop_assert!(
                                rem_spaces.bytes().all(|b| b == b' ') && rem_spaces.len() < 4,
                                "dedented tab indent must be tabs followed by <4 spaces: {out_lead:?}"
                            );
                        } else {
                            prop_assert!(
                                out_lead.bytes().all(|b| b == b' '),
                                "dedented space indent must be pure spaces: {out_lead:?}"
                            );
                        }
                    }
                }
            } else {
                prop_assert!(out_line.trim().is_empty());
            }
        }

        // Exact column-count and tab/space style assertions on canonical multi-level blocks.
        let eff_file_step = step.max(1);
        let base_levels = raw_lines.len() % 4;
        let clean_file_base = if uses_tabs {
            "\t".repeat(base_levels)
        } else {
            " ".repeat(base_levels * eff_file_step)
        };
        let level_lead = |levels: usize, rem: usize| -> String {
            if uses_tabs {
                format!("{}{}", "\t".repeat(levels), " ".repeat(rem))
            } else {
                " ".repeat(levels * eff_file_step + rem)
            }
        };
        let suffix = if trailing_nl { "\n" } else { "" };

        // 2-space source block (base=2, +2, +4, +2, +3 cont, -2 dedent)
        let space_src =
            format!("  base\n    lvl1a\n      lvl2\n    lvl1b\n     cont\ndedent{suffix}");
        let space_out = reindent_replacement(&space_src, "  ", &clean_file_base, file_style);
        let expected_space_leads = [
            level_lead(base_levels, 0),
            level_lead(base_levels + 1, 0),
            level_lead(base_levels + 2, 0),
            level_lead(base_levels + 1, 0),
            level_lead(base_levels + 1, 1),
            level_lead(base_levels.saturating_sub(1), 0),
        ];
        let expected_space_bodies = ["base", "lvl1a", "lvl2", "lvl1b", "cont", "dedent"];
        let space_out_lines: Vec<&str> = space_out
            .strip_suffix('\n')
            .unwrap_or(&space_out)
            .split('\n')
            .collect();
        prop_assert_eq!(space_out.ends_with('\n'), trailing_nl);
        prop_assert_eq!(space_out_lines.len(), expected_space_leads.len());
        for ((line, exp_lead), exp_body) in space_out_lines
            .iter()
            .zip(expected_space_leads.iter())
            .zip(expected_space_bodies.iter())
        {
            let got_lead = get_leading_whitespace(line);
            prop_assert_eq!(got_lead, exp_lead.as_str());
            prop_assert_eq!(
                measure_indent_cols(got_lead, 4),
                measure_indent_cols(exp_lead, 4)
            );
            prop_assert_eq!(&line[got_lead.len()..], *exp_body);
        }

        // Tab source block (base=\t, +4, +6 cont, -4 dedent)
        let tab_src = format!("\tbase\n\t\tlvl1\n\t\t  cont\ndedent{suffix}");
        let tab_out = reindent_replacement(&tab_src, "\t", &clean_file_base, file_style);
        let expected_tab_leads = [
            level_lead(base_levels, 0),
            level_lead(base_levels + 1, 0),
            level_lead(base_levels + 1, 2),
            level_lead(base_levels.saturating_sub(1), 0),
        ];
        let expected_tab_bodies = ["base", "lvl1", "cont", "dedent"];
        let tab_out_lines: Vec<&str> = tab_out
            .strip_suffix('\n')
            .unwrap_or(&tab_out)
            .split('\n')
            .collect();
        prop_assert_eq!(tab_out.ends_with('\n'), trailing_nl);
        prop_assert_eq!(tab_out_lines.len(), expected_tab_leads.len());
        for ((line, exp_lead), exp_body) in tab_out_lines
            .iter()
            .zip(expected_tab_leads.iter())
            .zip(expected_tab_bodies.iter())
        {
            let got_lead = get_leading_whitespace(line);
            prop_assert_eq!(got_lead, exp_lead.as_str());
            prop_assert_eq!(
                measure_indent_cols(got_lead, 4),
                measure_indent_cols(exp_lead, 4)
            );
            prop_assert_eq!(&line[got_lead.len()..], *exp_body);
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
            symbols: &|| &[],
            resolve_symbol: &|_| None,
            has_range: false,
            range_note: "",
        };

        let outcome = match_regex_hunk(&ctx);
        if matches!(flags, Some("g" | "z")) {
            match outcome {
                SingleHunkOutcome::Error(err) => {
                    prop_assert!(
                        err.contains("unsupported regex flag"),
                        "unexpected error: {err}"
                    );
                    if flags == Some("g") {
                        prop_assert!(
                            err.contains("replace_all: true"),
                            "expected replace_all: true hint for 'g': {err}"
                        );
                    }
                }
                SingleHunkOutcome::Matched { .. } => {
                    prop_assert!(false, "expected unsupported regex flag error for {:?}", flags);
                }
            }
        } else if let SingleHunkOutcome::Matched { spans, .. } = outcome {
            let mut prev_end = 0usize;
            let mut spliced = String::new();
            for sp in spans {
                prop_assert!(sp.start < sp.end);
                prop_assert!(sp.end <= content.len());
                prop_assert!(sp.start >= prev_end);
                prop_assert!(content.is_char_boundary(sp.start));
                prop_assert!(content.is_char_boundary(sp.end));
                spliced.push_str(&content[prev_end..sp.start]);
                spliced.push_str(&sp.replacement);
                prev_end = sp.end;
            }
            spliced.push_str(&content[prev_end..]);
            prop_assert!(std::str::from_utf8(spliced.as_bytes()).is_ok());
        }
    }

    #[test]
    fn regex_match_expands_dollar_and_backslash_capture_templates_and_splices_cleanly(
        prefix in "[0-9_ !?]{0,8}",
        cap1 in "[a-zα]{1,6}",
        suffix in "[0-9_ !?]{0,8}",
    ) {
        let content = format!("{prefix}TAG={cap1}{suffix}");
        let line_starts = compute_line_starts(&content);
        let cases = [
            ("[$1]", format!("{prefix}[{cap1}]{suffix}")),
            (r"[\1]", format!("{prefix}[{cap1}]{suffix}")),
            ("[$$]", format!("{prefix}[$]{suffix}")),
            ("[${1}]", format!("{prefix}[{cap1}]{suffix}")),
            (r"[$$|\1]", format!("{prefix}[$|{cap1}]{suffix}")),
        ];
        for (replacement, expected) in cases {
            let hunk = EditHunk {
                target: r"TAG=([a-zα]+)".to_string(),
                replacement: replacement.to_string(),
                regex: true,
                ..Default::default()
            };
            let ctx = HunkMatchContext {
                normalized_content: &content,
                line_starts: &line_starts,
                window_start: 0,
                window_end: content.len(),
                norm_target: &hunk.target,
                norm_replacement: &hunk.replacement,
                hunk: &hunk,
                idx: 0,
                display_path: "prop.txt",
                symbols: &|| &[],
            resolve_symbol: &|_| None,
                has_range: false,
                range_note: "",
            };
            match match_regex_hunk(&ctx) {
                SingleHunkOutcome::Matched { spans, .. } => {
                    prop_assert_eq!(spans.len(), 1);
                    let sp = &spans[0];
                    let actual = format!(
                        "{}{}{}",
                        &content[..sp.start],
                        sp.replacement,
                        &content[sp.end..]
                    );
                    prop_assert_eq!(actual, expected, "template={}", replacement);
                }
                SingleHunkOutcome::Error(err) => {
                    prop_assert!(false, "expected match for {replacement}, got error: {err}");
                }
            }
        }
    }

    #[test]
    fn multiline_trailing_ws_fallback_consumes_whole_blank_edge_lines(
        first_indent in "[ \t]{1,6}",
        last_indent in "[ \t]{1,6}",
        interior in prop::collection::vec("[a-z]{1,5}", 1..5),
        final_newline in any::<bool>(),
        include_first in any::<bool>(),
        include_last in any::<bool>(),
    ) {
        let prefix = "header\n";
        let suffix = if final_newline { "\n    neighbor\n" } else { "" };
        let mut actual_lines = Vec::new();
        let mut target_lines = Vec::new();
        if include_first {
            actual_lines.push(first_indent);
            target_lines.push("\t".to_owned());
        }
        for line in interior {
            actual_lines.push(format!("{line}  "));
            target_lines.push(format!("{line}\t"));
        }
        if include_last {
            actual_lines.push(last_indent);
            target_lines.push("\t".to_owned());
        }
        let content = format!("{prefix}{}{suffix}", actual_lines.join("\n"));
        let target = target_lines.join("\n");
        let hunk = EditHunk { target: target.clone(), replacement: "new".into(), ..Default::default() };
        let ctx = HunkMatchContext {
            normalized_content: &content,
            line_starts: &compute_line_starts(&content),
            window_start: 0,
            window_end: content.len(),
            norm_target: &target,
            norm_replacement: &hunk.replacement,
            hunk: &hunk,
            idx: 0,
            display_path: "prop.txt",
            symbols: &|| &[],
            resolve_symbol: &|_| None,
            has_range: false,
            range_note: "",
        };
        let (hits, _) = match_trailing_ws_fallback(&ctx).expect("unique full-line match");
        let hit = &hits[0];
        prop_assert_eq!(hits.len(), 1);
        prop_assert_eq!(format!("{}{}{}", &content[..hit.start], hit.replacement, &content[hit.end..]), format!("{prefix}new{suffix}"));
    }

    #[test]
    fn trailing_ws_fallback_hits_unique_line_end_when_target_ends_with_ws(
        leading_indent in "[ \t]{0,4}",
        ident in "[a-z]{2,6}_[0-9]{1,4}",
        line_ws_count in 1usize..5,
        target_ws_count in 1usize..4,
        before_lines in prop::collection::vec("[0-9;]{1,8}", 0..3),
        after_lines in prop::collection::vec("[0-9;]{1,8}", 0..3),
        trailing_nl in any::<bool>(),
        use_tab in any::<bool>(),
    ) {
        let ws_ch = if use_tab { '\t' } else { ' ' };
        let line_ws: String = std::iter::repeat_n(ws_ch, line_ws_count).collect();
        let target_ws: String = std::iter::repeat_n(ws_ch, target_ws_count).collect();

        let mut all_lines = before_lines;
        all_lines.push(format!("{leading_indent}{ident}{line_ws}"));
        all_lines.extend(after_lines);
        let mut content = all_lines.join("\n");
        if trailing_nl {
            content.push('\n');
        }
        let target = format!("{ident}{target_ws}");

        let line_starts = compute_line_starts(&content);
        let hunk = EditHunk {
            target: target.clone(),
            replacement: "REPLACED".to_string(),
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
            symbols: &|| &[],
            resolve_symbol: &|_| None,
            has_range: false,
            range_note: "",
        };

        let matched = match_trailing_ws_fallback(&ctx);
        prop_assert!(matched.is_some(), "expected hit for content={content:?}, target={target:?}");
        let (spans, _) = matched.unwrap();
        prop_assert_eq!(spans.len(), 1);
        let sp = &spans[0];
        prop_assert!(sp.start < sp.end && sp.end <= content.len());
        prop_assert!(sp.end == content.len() || content.as_bytes()[sp.end] == b'\n');
        if sp.start > 0 {
            let prev = content.as_bytes()[sp.start - 1];
            prop_assert!(!(prev.is_ascii_alphanumeric() || prev == b'_'));
        }
    }

    #[test]
    fn trailing_ws_fallback_rejects_mid_line_and_mid_identifier_prefixes(
        ident in "[a-z]{2,6}_[0-9]{1,4}",
        mid_word_prefix in "[a-z_0-9前]{1,4}",
        indent in "[ \t]{0,4}",
        final_newline in any::<bool>(),
        tail_token in "[a-z0-9]{1,5}",
        line_ws_count in 0usize..4,
        target_ws_count in 1usize..4,
        use_tab in any::<bool>(),
    ) {
        let ws_ch = if use_tab { '\t' } else { ' ' };
        let line_ws: String = std::iter::repeat_n(ws_ch, line_ws_count).collect();
        let target_ws: String = std::iter::repeat_n(ws_ch, target_ws_count).collect();
        let target = format!("{ident}{target_ws}");

        let end = if final_newline { "\n" } else { "" };
        let prefixed = format!("{indent}{mid_word_prefix}{ident}");
        for (content, target) in [
            // Followed by another token on the same line -> mid-line hit must be rejected.
            (format!("{ident} {tail_token}{line_ws}\n"), target.clone()),
            // Preceded immediately by identifier character at line end -> mid-identifier split must be rejected.
            (format!("{prefixed}{line_ws}{end}"), target.clone()),
            (format!("{prefixed}\n{tail_token}{end}"), format!("{target}\n{tail_token}")),
            (format!("{ident}\n{tail_token}{mid_word_prefix}{end}"), format!("{target}\n{tail_token}")),
            (format!("{prefixed}\n{line_ws}{end}"), format!("{target}\n\t")),
        ] {
            let line_starts = compute_line_starts(&content);
            let hunk = EditHunk {
                target: target.clone(),
                replacement: "REPLACED".to_string(),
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
                symbols: &|| &[],
            resolve_symbol: &|_| None,
                has_range: false,
                range_note: "",
            };
            prop_assert!(
                match_trailing_ws_fallback(&ctx).is_none(),
                "expected None for content={content:?}, target={target:?}"
            );
        }
    }

    #[test]
    fn anchored_range_and_line_insertion_preserve_boundaries_and_lines(
        prefix_bodies in prop::collection::vec("[a-z0-9_]{2,8}", 0..4),
        mid_bodies in prop::collection::vec("[a-z0-9_]{2,8}", 0..4),
        tail_bodies in prop::collection::vec("[a-z0-9_]{2,8}", 0..4),
        rep_bodies in prop::collection::vec("[a-z0-9_]{2,8}", 1..4),
        anchor_indent in indent_prefix_strategy(),
        target_indent in indent_prefix_strategy(),
        ignore_indentation in any::<bool>(),
        trailing_nl in any::<bool>(),
        insert_after in any::<bool>(),
    ) {
        let prefix_lines: Vec<String> = prefix_bodies
            .iter()
            .enumerate()
            .map(|(i, b)| format!("PRE_{i}_{b}"))
            .collect();
        let start_line = format!("{anchor_indent}START_ANCHOR");
        let mid_lines: Vec<String> = mid_bodies
            .iter()
            .enumerate()
            .map(|(i, b)| format!("{anchor_indent}MID_{i}_{b}"))
            .collect();
        let end_line = format!("{anchor_indent}END_ANCHOR");
        let tail_lines: Vec<String> = tail_bodies
            .iter()
            .enumerate()
            .map(|(i, b)| format!("TAIL_{i}_{b}"))
            .collect();

        let mut all_lines = Vec::new();
        all_lines.extend(prefix_lines.iter().cloned());
        all_lines.push(start_line.clone());
        all_lines.extend(mid_lines.iter().cloned());
        all_lines.push(end_line.clone());
        all_lines.extend(tail_lines.iter().cloned());

        let mut content = all_lines.join("\n");
        if trailing_nl {
            content.push('\n');
        }
        let line_starts = compute_line_starts(&content);

        // 1. Anchored range replacement (`target` + `end_target`) preserves untouched lines verbatim.
        let target_start = if ignore_indentation {
            format!("{target_indent}START_ANCHOR")
        } else {
            start_line
        };
        let target_end = if ignore_indentation {
            format!("{target_indent}END_ANCHOR")
        } else {
            end_line
        };
        let rep_raw = rep_bodies
            .iter()
            .enumerate()
            .map(|(i, b)| format!("REP_{i}_{b}"))
            .collect::<Vec<_>>()
            .join("\n");
        let hunk = EditHunk {
            target: target_start.clone(),
            end_target: Some(target_end),
            replacement: rep_raw.clone(),
            ignore_indentation,
            ..Default::default()
        };
        let ctx = HunkMatchContext {
            normalized_content: &content,
            line_starts: &line_starts,
            window_start: 0,
            window_end: content.len(),
            norm_target: &target_start,
            norm_replacement: &rep_raw,
            hunk: &hunk,
            idx: 0,
            display_path: "prop.txt",
            symbols: &|| &[],
            resolve_symbol: &|_| None,
            has_range: false,
            range_note: "",
        };
        match match_anchored_range_hunk(&ctx, hunk.end_target.as_deref().unwrap()) {
            SingleHunkOutcome::Matched { spans, .. } => {
                prop_assert_eq!(spans.len(), 1);
                let sp = &spans[0];
                let out_bytes = apply_spans_lossless_bytes(
                    content.as_bytes(),
                    &content,
                    &content,
                    &spans,
                    DetectedEncoding::Utf8,
                    false,
                    "prop.txt",
                )
                .expect("splice anchored range");
                let out_str = String::from_utf8(out_bytes).expect("utf8");
                let mut expected_lines = Vec::new();
                expected_lines.extend(prefix_lines.iter().cloned());
                for line in sp.replacement.lines() {
                    expected_lines.push(line.to_string());
                }
                expected_lines.extend(tail_lines.iter().cloned());
                let mut expected = expected_lines.join("\n");
                if trailing_nl {
                    expected.push('\n');
                }
                prop_assert_eq!(out_str, expected);
            }
            SingleHunkOutcome::Error(err) => {
                prop_assert!(false, "anchored range failed unexpectedly: {err}");
            }
        }

        // 2. Line insertion (`Before` / `After`) preserves all original lines verbatim.
        let mode = if insert_after {
            InsertMode::After
        } else {
            InsertMode::Before
        };
        let anchor_offset = content.find("START_ANCHOR").expect("start anchor");
        let ins_spans = convert_spans_to_line_insertions(
            vec![MatchSpan {
                start: anchor_offset,
                end: anchor_offset + "START_ANCHOR".len(),
                replacement: rep_raw.clone(),
                hunk_index: 0,
            }],
            &content,
            &line_starts,
            mode,
        );
        let ins_bytes = apply_spans_lossless_bytes(
            content.as_bytes(),
            &content,
            &content,
            &ins_spans,
            DetectedEncoding::Utf8,
            false,
            "prop.txt",
        )
        .expect("splice line insertion");
        let ins_str = String::from_utf8(ins_bytes).expect("utf8");
        let start_pos = prefix_lines.len();
        let insert_at = if insert_after { start_pos + 1 } else { start_pos };
        let mut expected_ins = Vec::new();
        expected_ins.extend(all_lines[..insert_at].iter().cloned());
        expected_ins.extend(rep_raw.lines().map(str::to_string));
        expected_ins.extend(all_lines[insert_at..].iter().cloned());
        let mut expected_ins_str = expected_ins.join("\n");
        if trailing_nl {
            expected_ins_str.push('\n');
        }
        prop_assert_eq!(ins_str, expected_ins_str);
    }

    #[test]
    fn ignore_indent_fallback_recovers_arbitrary_reindented_blocks_and_rejects_ambiguous(
        block_bodies in prop::collection::vec("[a-z]{2,6}_[0-9]{1,3}", 2..5),
        file_indent in indent_prefix_strategy(),
        target_indent in indent_prefix_strategy(),
        rel_nested in prop::collection::vec(0usize..=2, 2..5),
        trailing_nl in any::<bool>(),
    ) {
        let render_block = |base: &str| -> Vec<String> {
            block_bodies
                .iter()
                .enumerate()
                .map(|(i, body)| {
                    let extra = "  ".repeat(rel_nested[i % rel_nested.len()]);
                    format!("{base}{extra}BLK_{i}_{body}")
                })
                .collect()
        };
        let file_block = render_block(&file_indent);
        let target_block = render_block(&target_indent);

        let mut unique_lines = vec!["HEADER_LINE".to_string()];
        unique_lines.extend(file_block.iter().cloned());
        unique_lines.push("FOOTER_LINE".to_string());
        let mut unique_content = unique_lines.join("\n");
        if trailing_nl {
            unique_content.push('\n');
        }

        let target_str = target_block.join("\n");
        let unique_starts = compute_line_starts(&unique_content);
        let hunk = EditHunk {
            target: target_str.clone(),
            replacement: target_str.clone(),
            ignore_indentation: true,
            ..Default::default()
        };
        let ctx_unique = HunkMatchContext {
            normalized_content: &unique_content,
            line_starts: &unique_starts,
            window_start: 0,
            window_end: unique_content.len(),
            norm_target: &target_str,
            norm_replacement: &target_str,
            hunk: &hunk,
            idx: 0,
            display_path: "prop.txt",
            symbols: &|| &[],
            resolve_symbol: &|_| None,
            has_range: false,
            range_note: "",
        };
        match match_ignore_indent_fallback(&ctx_unique) {
            IgnoreIndentOutcome::Matched { spans, .. } => {
                prop_assert_eq!(spans.len(), 1);
                let sp = &spans[0];
                prop_assert_eq!(&unique_content[sp.start..sp.end], file_block.join("\n"));
            }
            other => {
                prop_assert!(
                    false,
                    "expected unique ignore_indentation match, got {:?}",
                    match other {
                        IgnoreIndentOutcome::Error(e) => e,
                        IgnoreIndentOutcome::None => "None".to_string(),
                        IgnoreIndentOutcome::Matched { .. } => unreachable!(),
                    }
                );
            }
        }

        // Duplicate block with differing indentation must return ambiguity Error (not silent pick).
        let mut dup_lines = vec!["HEADER".to_string()];
        dup_lines.extend(file_block);
        dup_lines.push("SEP".to_string());
        dup_lines.extend(render_block("    \t"));
        let dup_content = format!("{}\n", dup_lines.join("\n"));
        let dup_starts = compute_line_starts(&dup_content);
        let ctx_dup = HunkMatchContext {
            normalized_content: &dup_content,
            line_starts: &dup_starts,
            window_start: 0,
            window_end: dup_content.len(),
            norm_target: &target_str,
            norm_replacement: &target_str,
            hunk: &hunk,
            idx: 0,
            display_path: "prop.txt",
            symbols: &|| &[],
            resolve_symbol: &|_| None,
            has_range: false,
            range_note: "",
        };
        prop_assert!(
            matches!(match_ignore_indent_fallback(&ctx_dup), IgnoreIndentOutcome::Error(_)),
            "duplicate blocks under ignore_indentation must error as ambiguous"
        );
    }

    #[test]
    fn plan_rename_batch_cycles_and_chains_commit_and_rollback_losslessly(
        perm_seed in prop::collection::vec(0usize..16, 2..6),
        chain_tail in any::<bool>(),
    ) {
        let n = perm_seed.len();
        let dir = TestDir::new("prop-rename-batch");
        let mut initial_state: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        let names: Vec<String> = (0..n).map(|i| format!("f_{i}.txt")).collect();
        for (i, name) in names.iter().enumerate() {
            let bytes = format!("payload-{i}-unique\n").into_bytes();
            fs::write(dir.path().join(name), &bytes).expect("seed file");
            initial_state.insert(name.clone(), bytes);
        }

        // Build a valid permutation of 0..n via Fisher-Yates using `perm_seed`.
        let mut perm: Vec<usize> = (0..n).collect();
        for i in (1..n).rev() {
            let j = perm_seed[i] % (i + 1);
            perm.swap(i, j);
        }

        let mut entries: Vec<MergedEditEntry> = Vec::new();
        let mut expected_after: BTreeMap<String, Vec<u8>> = initial_state.clone();
        for (src_idx, &dst_idx) in perm.iter().enumerate() {
            if src_idx == dst_idx {
                continue;
            }
            let src_rel = &names[src_idx];
            let dst_rel = if chain_tail && dst_idx == 0 {
                // Redirect the target of whoever maps to 0 out to a fresh `chain_dst.txt`
                // so we cover acyclic chains simultaneously with cycles on remaining nodes.
                "chain_dst.txt".to_string()
            } else {
                names[dst_idx].clone()
            };
            let src_abs = dir.path().join(src_rel);
            let dst_abs = dir.path().join(&dst_rel);
            entries.push(MergedEditEntry {
                request_indices: vec![entries.len()],
                expected_rev: None,
                abs_path: src_abs.clone(),
                write_target_path: src_abs,
                rel_path: src_rel.clone(),
                create: None,
                overwrite: false,
                allow_truncation: false,
                delete: false,
                rename_to_abs: Some(dst_abs.clone()),
                rename_target_path: Some(dst_abs),
                rename_rel_path: Some(dst_rel),
                hunks: Vec::new(),
                symbol_ops: Vec::new(),
                ast_ops: Vec::new(),
            });
        }
        prop_assume!(!entries.is_empty());

        for e in &entries {
            expected_after.remove(&e.rel_path);
        }
        for e in &entries {
            let dst_rel = e.rename_rel_path.as_ref().unwrap().clone();
            expected_after.insert(dst_rel, initial_state[&e.rel_path].clone());
        }

        let refs: Vec<&MergedEditEntry> = entries.iter().collect();
        let mut plans = Vec::new();
        let mut vacated = HashSet::new();
        let mut errors = Vec::new();
        let conflicts = LockConflicts::default();
        let dir_cache = DirCaseCache::default();
        plan_rename_batch(
            &refs,
            &mut plans,
            &mut vacated,
            &mut errors,
            HunkOptions::default(),
            &conflicts,
            &dir_cache,
        );
        prop_assert!(errors.is_empty(), "plan_rename_batch errors: {errors:?}");
        prop_assert_eq!(plans.len(), entries.len());

        let receipt = commit_planned_writes(&plans, &conflicts).expect("commit rename batch");
        for (rel, expected_bytes) in &expected_after {
            prop_assert_eq!(
                fs::read(dir.path().join(rel)).expect("read post-commit"),
                expected_bytes.as_slice()
            );
        }
        for src_name in initial_state.keys() {
            if !expected_after.contains_key(src_name) {
                prop_assert!(!dir.path().join(src_name).exists());
            }
        }

        let rb_failures = rollback_committed_receipt(&receipt, &plans, &conflicts);
        prop_assert!(rb_failures.is_empty(), "rollback failures: {rb_failures:?}");
        for (rel, orig_bytes) in &initial_state {
            prop_assert_eq!(
                fs::read(dir.path().join(rel)).expect("read post-rollback"),
                orig_bytes.as_slice()
            );
        }
        prop_assert!(!dir.path().join("chain_dst.txt").exists());
    }

    #[test]
    fn codex_count_free_anchor_patch_with_ignore_indentation_updates_only_target_scope(
        file_uses_tabs in any::<bool>(),
        file_step in prop::sample::select(&[2usize, 4][..]),
        patch_uses_tabs in any::<bool>(),
        patch_step in prop::sample::select(&[2usize, 4][..]),
        target_second in any::<bool>(),
        use_nested_impl in any::<bool>(),
        old_val in "[a-z]{2,6}_[0-9]{1,3}",
        new_val in "[a-z]{2,6}_[0-9]{1,3}",
    ) {
        prop_assume!(old_val != new_val);
        let f_ind = |depth: usize| -> String {
            if file_uses_tabs {
                "\t".repeat(depth)
            } else {
                " ".repeat(depth * file_step)
            }
        };
        let p_ind = |depth: usize| -> String {
            if patch_uses_tabs {
                "\t".repeat(depth)
            } else {
                " ".repeat(depth * patch_step)
            }
        };

        let render_fn = |base_depth: usize, name: &str, replaced: bool| -> String {
            let d0 = f_ind(base_depth);
            let d1 = f_ind(base_depth + 1);
            let d2 = f_ind(base_depth + 2);
            let d3 = f_ind(base_depth + 3);
            let body = if replaced {
                format!("{d2}if check() {{\n{d3}work({new_val});\n{d2}}}\n")
            } else {
                format!("{d2}work({old_val});\n")
            };
            format!("{d0}fn {name}() {{\n{d1}if ready {{\n{body}{d2}keep();\n{d1}}}\n{d0}}}\n")
        };

        let render_doc = |replace_first: bool, replace_second: bool| -> String {
            if use_nested_impl {
                format!(
                    "struct A;\nstruct B;\nimpl A {{\n{}}}\nimpl B {{\n{}}}\n",
                    render_fn(1, "same", replace_first),
                    render_fn(1, "same", replace_second),
                )
            } else {
                format!(
                    "{}{}",
                    render_fn(0, "alpha", replace_first),
                    render_fn(0, "beta", replace_second),
                )
            }
        };

        let file_content = render_doc(false, false);
        let expected_content = render_doc(!target_second, target_second);
        let header = if use_nested_impl {
            let target_impl = if target_second { "impl B" } else { "impl A" };
            format!("@@ {target_impl}\n@@ fn same()\n")
        } else {
            let target_fn = if target_second {
                "fn beta()"
            } else {
                "fn alpha()"
            };
            format!("@@ {target_fn}\n")
        };
        let (p1, p2, p3) = (p_ind(1), p_ind(2), p_ind(3));
        let patch = format!(
            "{header} {p1}if ready {{\n-{p2}work({old_val});\n+{p2}if check() {{\n+{p3}work({new_val});\n+{p2}}}\n {p2}keep();\n {p1}}}\n"
        );

        let mut hunks = parse_patch(&patch).expect("parse count-free anchored patch");
        for hunk in &mut hunks {
            hunk.ignore_indentation = true;
        }
        let planned = plan_hunks_for_content(
            &HunkSource::new(Path::new("demo.rs"), &file_content, None),
            &hunks, "demo.rs", None, false, Vec::new(), Vec::new(),
        );
        prop_assert!(
            planned.errors.is_empty(),
            "anchored ignore_indentation patch failed: {:?}\nfile:\n{file_content}\npatch:\n{patch}",
            planned.errors
        );
        prop_assert_eq!(planned.new_normalized, expected_content);
    }
}
