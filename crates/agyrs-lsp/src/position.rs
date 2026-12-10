use crate::types::LspError;

/// Negotiated LSP offset encoding unit (`utf-16` default per LSP 3.16, `utf-8` when negotiated).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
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
}
