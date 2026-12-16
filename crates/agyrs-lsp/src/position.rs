use crate::types::LspError;

/// Negotiated LSP offset encoding unit (`utf-16` default per LSP 3.16, `utf-8` when negotiated).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum PositionEncoding {
    #[default]
    Utf16,
    Utf8,
}

impl PositionEncoding {
    pub fn from_server_cap(raw: Option<&str>) -> Self {
        match raw {
            Some("utf-8") => Self::Utf8,
            _ => Self::Utf16,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawTextEdit {
    pub start_line: u32,
    pub start_char: u32,
    pub end_line: u32,
    pub end_char: u32,
    pub new_text: String,
}

/// Converts a 0-based UTF-8 byte offset within `line_text` into an LSP character column.
pub fn byte_col_to_lsp_col(line_text: &str, byte_col: usize, encoding: PositionEncoding) -> u32 {
    let clamped = floor_char_boundary(line_text, byte_col.min(line_text.len()));
    let prefix = &line_text[..clamped];
    match encoding {
        PositionEncoding::Utf8 => u32::try_from(prefix.len()).unwrap_or(u32::MAX),
        PositionEncoding::Utf16 => prefix.chars().map(|c| c.len_utf16() as u32).sum::<u32>(),
    }
}

/// Converts an LSP character column on `line_text` to a 0-based UTF-8 byte offset on a valid scalar boundary.
pub fn lsp_col_to_byte_col(line_text: &str, lsp_col: u32, encoding: PositionEncoding) -> usize {
    match encoding {
        PositionEncoding::Utf8 => {
            let target = (lsp_col as usize).min(line_text.len());
            floor_char_boundary(line_text, target)
        }
        PositionEncoding::Utf16 => {
            let mut acc = 0u32;
            for (byte_idx, ch) in line_text.char_indices() {
                if acc >= lsp_col {
                    return byte_idx;
                }
                let units = ch.len_utf16() as u32;
                if acc.saturating_add(units) > lsp_col {
                    return byte_idx;
                }
                acc += units;
            }
            line_text.len()
        }
    }
}

/// Converts a 0-based `(line, lsp_col)` position in `text` to a UTF-8 byte offset.
pub fn line_col_to_byte_offset(
    text: &str,
    target_line: u32,
    target_col: u32,
    encoding: PositionEncoding,
) -> Option<usize> {
    let mut cur_line = 0u32;
    let mut line_start = 0usize;
    let bytes = text.as_bytes();
    while cur_line < target_line {
        let Some(rel_nl) = bytes[line_start..].iter().position(|&b| b == b'\n') else {
            // Allow clamping exactly one past final newline if target_line == total_lines && col == 0
            if cur_line + 1 == target_line && target_col == 0 && line_start == text.len() {
                return Some(text.len());
            }
            return None;
        };
        line_start = line_start + rel_nl + 1;
        cur_line += 1;
    }
    let line_end_raw = bytes[line_start..]
        .iter()
        .position(|&b| b == b'\n')
        .map_or(text.len(), |rel| line_start + rel);
    let line_no_cr_end = if line_end_raw > line_start && bytes[line_end_raw - 1] == b'\r' {
        line_end_raw - 1
    } else {
        line_end_raw
    };
    let line_slice = &text[line_start..line_no_cr_end];
    let byte_col = lsp_col_to_byte_col(line_slice, target_col, encoding);
    Some(line_start + byte_col)
}

/// Converts a 0-based `(line, lsp_col)` into 1-based `(line, utf8_byte_col)` for display/tool outputs.
pub fn lsp_pos_to_one_based_utf8(
    text: Option<&str>,
    line0: u32,
    col0: u32,
    encoding: PositionEncoding,
) -> (u32, u32) {
    let Some(content) = text else {
        return (line0.saturating_add(1), col0.saturating_add(1));
    };
    let line_slice = nth_line_without_eol(content, line0);
    let byte_col = match line_slice {
        Some(line) => lsp_col_to_byte_col(line, col0, encoding),
        None => col0 as usize,
    };
    (
        line0.saturating_add(1),
        u32::try_from(byte_col)
            .unwrap_or(u32::MAX)
            .saturating_add(1),
    )
}

pub fn nth_line_without_eol(text: &str, target_line: u32) -> Option<&str> {
    let mut line = text.split('\n').nth(target_line as usize)?;
    if let Some(stripped) = line.strip_suffix('\r') {
        line = stripped;
    }
    Some(line)
}

/// Applies non-overlapping LSP `TextEdit`s to `original` cleanly in reverse offset order.
pub fn apply_text_edits_to_string(
    original: &str,
    edits: &[RawTextEdit],
    encoding: PositionEncoding,
) -> Result<String, LspError> {
    if edits.is_empty() {
        return Ok(original.to_string());
    }
    let mut resolved: Vec<(usize, usize, usize, &str)> = Vec::with_capacity(edits.len());
    for (idx, edit) in edits.iter().enumerate() {
        let start = line_col_to_byte_offset(original, edit.start_line, edit.start_char, encoding)
            .ok_or_else(|| LspError::Protocol {
            method: "workspace_edit".into(),
            message: format!(
                "Edit start {}:{} out of bounds",
                edit.start_line, edit.start_char
            ),
        })?;
        let end = line_col_to_byte_offset(original, edit.end_line, edit.end_char, encoding)
            .ok_or_else(|| LspError::Protocol {
                method: "workspace_edit".into(),
                message: format!("Edit end {}:{} out of bounds", edit.end_line, edit.end_char),
            })?;
        if start > end {
            return Err(LspError::Protocol {
                method: "workspace_edit".into(),
                message: format!("Invalid reversed edit range {start}..{end}"),
            });
        }
        resolved.push((start, end, idx, edit.new_text.as_str()));
    }

    resolved.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    for pair in resolved.windows(2) {
        if pair[0].1 > pair[1].0 {
            return Err(LspError::Protocol {
                method: "workspace_edit".into(),
                message: format!(
                    "Overlapping LSP edits at byte offsets {}..{} and {}..{}",
                    pair[0].0, pair[0].1, pair[1].0, pair[1].1
                ),
            });
        }
    }

    let mut out = original.to_string();
    for (start, end, _, new_text) in resolved.into_iter().rev() {
        out.replace_range(start..end, new_text);
    }
    Ok(out)
}

fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_conversion_handles_cjk_and_surrogate_pair_emoji() {
        // "🦀a中文b" -> '🦀' is 2 UTF-16 units (4 UTF-8 bytes), 'a' is 1, '中'/'文' are 1 each (3 bytes each)
        let line = "🦀a中文b";
        assert_eq!(byte_col_to_lsp_col(line, 4, PositionEncoding::Utf16), 2);
        assert_eq!(byte_col_to_lsp_col(line, 5, PositionEncoding::Utf16), 3);
        assert_eq!(byte_col_to_lsp_col(line, 8, PositionEncoding::Utf16), 4);
        assert_eq!(byte_col_to_lsp_col(line, 11, PositionEncoding::Utf16), 5);
        assert_eq!(lsp_col_to_byte_col(line, 2, PositionEncoding::Utf16), 4);
        assert_eq!(lsp_col_to_byte_col(line, 3, PositionEncoding::Utf16), 5);
        assert_eq!(lsp_col_to_byte_col(line, 4, PositionEncoding::Utf16), 8);
        assert_eq!(
            lsp_col_to_byte_col(line, 99, PositionEncoding::Utf16),
            line.len()
        );
        // UTF-8 mode preserves exact byte offset
        assert_eq!(byte_col_to_lsp_col(line, 8, PositionEncoding::Utf8), 8);
        assert_eq!(lsp_col_to_byte_col(line, 8, PositionEncoding::Utf8), 8);
    }

    #[test]
    fn apply_edits_handles_reverse_order_and_rejects_overlap() {
        let src = "let old_x = 1;\nlet y = old_x + 2;\n";
        let edits = vec![
            RawTextEdit {
                start_line: 1,
                start_char: 8,
                end_line: 1,
                end_char: 13,
                new_text: "new_x".into(),
            },
            RawTextEdit {
                start_line: 0,
                start_char: 4,
                end_line: 0,
                end_char: 9,
                new_text: "new_x".into(),
            },
        ];
        let updated = apply_text_edits_to_string(src, &edits, PositionEncoding::Utf16)
            .expect("apply non-overlapping edits");
        assert_eq!(updated, "let new_x = 1;\nlet y = new_x + 2;\n");

        let overlapping = vec![
            RawTextEdit {
                start_line: 0,
                start_char: 4,
                end_line: 0,
                end_char: 9,
                new_text: "a".into(),
            },
            RawTextEdit {
                start_line: 0,
                start_char: 7,
                end_line: 0,
                end_char: 10,
                new_text: "b".into(),
            },
        ];
        assert!(apply_text_edits_to_string(src, &overlapping, PositionEncoding::Utf16).is_err());
    }

    use proptest::prelude::*;

    fn lite_cfg() -> ProptestConfig {
        ProptestConfig {
            cases: 64,
            failure_persistence: None,
            ..ProptestConfig::default()
        }
    }

    fn arb_unicode_line() -> impl Strategy<Value = String> {
        proptest::collection::vec(
            prop_oneof![
                Just("a"),
                Just("x_1"),
                Just(" "),
                Just("\t"),
                Just("中"),
                Just("文"),
                Just("🦀"),
                Just("😀"),
                Just("é"),
            ],
            0..18,
        )
        .prop_map(|parts| parts.concat())
    }

    fn arb_unicode_lines() -> impl Strategy<Value = (String, Vec<String>)> {
        (
            proptest::collection::vec(arb_unicode_line(), 1..7),
            proptest::collection::vec(prop_oneof![Just("\n"), Just("\r\n")], 0..6),
            any::<bool>(),
        )
            .prop_map(|(lines, seps, trailing_eol)| {
                let mut text = String::new();
                for (idx, line) in lines.iter().enumerate() {
                    text.push_str(line);
                    if idx + 1 < lines.len() {
                        let sep = seps.get(idx).copied().unwrap_or("\n");
                        text.push_str(sep);
                    }
                }
                if trailing_eol {
                    let sep = seps.last().copied().unwrap_or("\n");
                    text.push_str(sep);
                }
                (text, lines)
            })
    }

    #[derive(Debug, Clone)]
    struct PosEntry {
        global_byte: usize,
        line: u32,
        byte_col: usize,
    }

    fn collect_line_positions(lines: &[String], text: &str) -> Vec<PosEntry> {
        let mut out = Vec::new();
        let mut cursor = 0usize;
        let bytes = text.as_bytes();
        for (line_idx, line) in lines.iter().enumerate() {
            for (b, _) in line.char_indices() {
                out.push(PosEntry {
                    global_byte: cursor + b,
                    line: line_idx as u32,
                    byte_col: b,
                });
            }
            out.push(PosEntry {
                global_byte: cursor + line.len(),
                line: line_idx as u32,
                byte_col: line.len(),
            });
            cursor += line.len();
            if cursor < bytes.len() {
                if bytes[cursor] == b'\r' && bytes.get(cursor + 1) == Some(&b'\n') {
                    cursor += 2;
                } else if bytes[cursor] == b'\n' {
                    cursor += 1;
                }
            }
        }
        out
    }

    fn reference_apply_byte_edits(
        original: &str,
        mut byte_edits: Vec<(usize, usize, String)>,
    ) -> String {
        byte_edits.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
        let mut out = String::with_capacity(original.len());
        let mut cursor = 0usize;
        for (start, end, replacement) in byte_edits {
            out.push_str(&original[cursor..start]);
            out.push_str(&replacement);
            cursor = end;
        }
        out.push_str(&original[cursor..]);
        out
    }

    proptest! {
        #![proptest_config(lite_cfg())]

        #[test]
        fn prop_col_conversion_roundtrips_char_boundaries_and_is_monotonic(
            line in arb_unicode_line(),
            raw_cols in proptest::collection::vec(0u32..80, 1..8),
        ) {
            for enc in [PositionEncoding::Utf16, PositionEncoding::Utf8] {
                let boundaries: Vec<usize> = line
                    .char_indices()
                    .map(|(idx, _)| idx)
                    .chain(std::iter::once(line.len()))
                    .collect();

                let mut prev_lsp = 0u32;
                for &b in &boundaries {
                    let lsp_col = byte_col_to_lsp_col(&line, b, enc);
                    prop_assert!(lsp_col >= prev_lsp);
                    prev_lsp = lsp_col;
                    prop_assert_eq!(lsp_col_to_byte_col(&line, lsp_col, enc), b);
                }

                // Arbitrary intermediate byte offsets clamp cleanly without breaking UTF-8 boundaries.
                for probe_byte in 0..=line.len().saturating_add(4) {
                    let lsp_col = byte_col_to_lsp_col(&line, probe_byte, enc);
                    let back = lsp_col_to_byte_col(&line, lsp_col, enc);
                    prop_assert!(back <= line.len());
                    prop_assert!(line.is_char_boundary(back));
                }

                let mut sorted_cols = raw_cols.clone();
                sorted_cols.sort_unstable();
                let mut prev_byte = 0usize;
                for col in sorted_cols {
                    let b = lsp_col_to_byte_col(&line, col, enc);
                    prop_assert!(b <= line.len());
                    prop_assert!(line.is_char_boundary(b));
                    prop_assert!(b >= prev_byte);
                    prev_byte = b;
                }
                prop_assert_eq!(lsp_col_to_byte_col(&line, u32::MAX, enc), line.len());
            }
        }

        #[test]
        fn prop_line_col_to_byte_offset_matches_multiline_lf_crlf(
            (text, lines) in arb_unicode_lines(),
            probe_line in 0u32..10,
            probe_col in 0u32..40,
        ) {
            let entries = collect_line_positions(&lines, &text);
            for enc in [PositionEncoding::Utf16, PositionEncoding::Utf8] {
                for entry in &entries {
                    let slice = &lines[entry.line as usize];
                    let lsp_col = byte_col_to_lsp_col(slice, entry.byte_col, enc);
                    prop_assert_eq!(
                        line_col_to_byte_offset(&text, entry.line, lsp_col, enc),
                        Some(entry.global_byte)
                    );
                }
                if let Some(off) = line_col_to_byte_offset(&text, probe_line, probe_col, enc) {
                    prop_assert!(off <= text.len());
                    prop_assert!(text.is_char_boundary(off));
                }
            }
        }

        #[test]
        fn prop_apply_text_edits_matches_reference_model_and_rejects_overlap(
            (text, lines) in arb_unicode_lines(),
            cut_seeds in proptest::collection::vec(0usize..1000, 2..12),
            replacements in proptest::collection::vec(arb_unicode_line(), 1..6),
            reverse_input in any::<bool>(),
            use_utf8 in any::<bool>(),
        ) {
            let enc = if use_utf8 { PositionEncoding::Utf8 } else { PositionEncoding::Utf16 };
            let positions = collect_line_positions(&lines, &text);
            prop_assume!(positions.len() >= 3);

            // Pick strictly ascending pairs so adjacent/non-overlapping ranges and single
            // zero-width insertions never share the exact same zero-width point.
            let max_idx = positions.len() - 1;
            let mut idxs: Vec<usize> = cut_seeds.into_iter().map(|s| s % (max_idx + 1)).collect();
            idxs.sort_unstable();
            idxs.dedup();
            prop_assume!(idxs.len() >= 2);

            let mut edits = Vec::new();
            let mut byte_edits = Vec::new();
            let mut pair_idx = 0usize;
            while pair_idx + 1 < idxs.len() {
                let a = &positions[idxs[pair_idx]];
                let b = &positions[idxs[pair_idx + 1]];
                let rep = replacements[edits.len() % replacements.len()].clone();
                let start_char = byte_col_to_lsp_col(&lines[a.line as usize], a.byte_col, enc);
                let end_char = byte_col_to_lsp_col(&lines[b.line as usize], b.byte_col, enc);
                edits.push(RawTextEdit {
                    start_line: a.line,
                    start_char,
                    end_line: b.line,
                    end_char,
                    new_text: rep.clone(),
                });
                byte_edits.push((a.global_byte, b.global_byte, rep));
                pair_idx += 2;
            }
            prop_assume!(!edits.is_empty());

            let expected = reference_apply_byte_edits(&text, byte_edits);
            let mut input_edits = edits.clone();
            if reverse_input {
                input_edits.reverse();
            }
            let actual = apply_text_edits_to_string(&text, &input_edits, enc)
                .expect("non-overlapping edits must succeed");
            prop_assert_eq!(&actual, &expected);

            // Adding a strictly overlapping edit spanning across two distinct boundaries must error.
            if idxs.len() >= 3 {
                let p0 = &positions[idxs[0]];
                let p1 = &positions[idxs[1]];
                let p2 = &positions[idxs[2]];
                if p0.global_byte < p1.global_byte && p1.global_byte < p2.global_byte {
                    let overlap_first = RawTextEdit {
                        start_line: p0.line,
                        start_char: byte_col_to_lsp_col(&lines[p0.line as usize], p0.byte_col, enc),
                        end_line: p2.line,
                        end_char: byte_col_to_lsp_col(&lines[p2.line as usize], p2.byte_col, enc),
                        new_text: "X".into(),
                    };
                    let overlap_second = RawTextEdit {
                        start_line: p1.line,
                        start_char: byte_col_to_lsp_col(&lines[p1.line as usize], p1.byte_col, enc),
                        end_line: p2.line,
                        end_char: byte_col_to_lsp_col(&lines[p2.line as usize], p2.byte_col, enc),
                        new_text: "Y".into(),
                    };
                    prop_assert!(apply_text_edits_to_string(&text, &[overlap_first, overlap_second], enc).is_err());
                }
            }
        }
    }
}
