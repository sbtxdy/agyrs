//! Codex-style `@@ <anchor>` block/section scope resolution for count-free patches.

use crate::plan::anchor_literal::{LiteralFlavor, LiteralScan};
use crate::plan::anchored::is_anchor_prefix_match;
use crate::plan::matcher::get_line_info;
use crate::plan::reindent::{get_leading_whitespace, measure_indent_cols};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AnchorScope {
    pub(crate) start_row: usize,
    pub(crate) end_row: usize,
}

pub(crate) const FLAT_ANCHOR_RADIUS: usize = 30;

fn is_ini_section_header(trimmed: &str) -> bool {
    trimmed.len() >= 3 && trimmed.starts_with('[') && trimmed.ends_with(']')
}

fn markdown_heading_level(trimmed: &str) -> Option<usize> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    ((1..=6).contains(&hashes) && trimmed.as_bytes().get(hashes) == Some(&b' ')).then_some(hashes)
}

fn markdown_fence_open(trimmed: &str) -> Option<(u8, usize)> {
    let first = *trimmed.as_bytes().first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let len = trimmed.bytes().take_while(|&b| b == first).count();
    if len < 3 {
        return None;
    }
    if first == b'`' && trimmed[len..].contains('`') {
        return None;
    }
    Some((first, len))
}

fn is_markdown_fence_close(trimmed: &str, fence_char: u8, fence_len: usize) -> bool {
    let len = trimmed.bytes().take_while(|&b| b == fence_char).count();
    len >= fence_len && trimmed.len() == len
}

#[derive(Debug, Clone, Copy)]
struct AnchorLineShape {
    is_comment_or_directive: bool,
    has_unclosed_brace: bool,
    is_single_line_closed_block: bool,
    ends_with_semicolon: bool,
}

fn is_anchor_comment_or_directive(trimmed: &str) -> bool {
    trimmed.starts_with("//")
        || trimmed.starts_with("/*")
        || trimmed.starts_with('*')
        || trimmed.starts_with('#')
        || trimmed.starts_with("--")
        || trimmed.starts_with("<!--")
        || trimmed.starts_with(';')
}

fn analyze_anchor_line(trimmed: &str) -> AnchorLineShape {
    if is_anchor_comment_or_directive(trimmed) {
        return AnchorLineShape {
            is_comment_or_directive: true,
            has_unclosed_brace: false,
            is_single_line_closed_block: false,
            ends_with_semicolon: false,
        };
    }
    let bytes = trimmed.as_bytes();
    let mut i = 0usize;
    let mut in_double_quote = false;
    let mut brace_opens = 0usize;
    let mut open_depth = 0usize;
    let mut last_code_byte = None;
    while i < bytes.len() {
        if in_double_quote {
            if bytes[i] == b'\\' {
                i = (i + 2).min(bytes.len());
                continue;
            }
            if bytes[i] == b'"' {
                in_double_quote = false;
                last_code_byte = Some(b'"');
            }
            i += 1;
            continue;
        }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
            break;
        }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            if let Some(rel) = trimmed[i + 2..].find("*/") {
                i = i + 2 + rel + 2;
                continue;
            }
            break;
        }
        if bytes[i] == b'"' {
            in_double_quote = true;
            last_code_byte = Some(b'"');
            i += 1;
            continue;
        }
        if bytes[i] == b'\'' {
            if bytes.get(i + 1) == Some(&b'\\') && bytes.get(i + 3) == Some(&b'\'') {
                last_code_byte = Some(b'\'');
                i += 4;
                continue;
            }
            if bytes.get(i + 1).is_some_and(|&b| b != b'\'' && b != b'\\')
                && bytes.get(i + 2) == Some(&b'\'')
            {
                last_code_byte = Some(b'\'');
                i += 3;
                continue;
            }
        }
        let b = bytes[i];
        if !b.is_ascii_whitespace() {
            last_code_byte = Some(b);
        }
        if b == b'{' {
            brace_opens += 1;
            open_depth += 1;
        } else if b == b'}' {
            open_depth = open_depth.saturating_sub(1);
        }
        i += 1;
    }
    AnchorLineShape {
        is_comment_or_directive: false,
        has_unclosed_brace: open_depth > 0,
        is_single_line_closed_block: brace_opens > 0
            && open_depth == 0
            && matches!(last_code_byte, Some(b'}' | b';')),
        ends_with_semicolon: last_code_byte == Some(b';'),
    }
}

fn is_brace_block_trivia(trimmed: &str) -> bool {
    if trimmed.starts_with("//") || trimmed.starts_with('#') || trimmed.starts_with('*') {
        return true;
    }
    trimmed.strip_prefix("/*").is_some_and(|rest| {
        rest.split_once("*/")
            .is_none_or(|(_, after)| after.trim().is_empty())
    })
}

fn strip_trailing_line_comment(trimmed: &str) -> &str {
    let bytes = trimmed.as_bytes();
    let mut in_quote: Option<u8> = None;
    let mut escaped = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = in_quote {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == q {
                in_quote = None;
            }
            i += 1;
            continue;
        }
        if matches!(b, b'"' | b'\'') {
            in_quote = Some(b);
            i += 1;
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            return trimmed[..i].trim_end();
        }
        if b == b'#' && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
            return trimmed[..i].trim_end();
        }
        i += 1;
    }
    trimmed
}

fn is_continuation_opener(trimmed: &str) -> bool {
    let code = strip_trailing_line_comment(trimmed);
    if code == "{" || code == "where" || code.starts_with("where ") || code.starts_with("->") {
        return true;
    }
    if (code.starts_with(')')
        || code.starts_with('>')
        || code.starts_with("})")
        || code.starts_with("])"))
        && (code.ends_with('{')
            || code.ends_with(':')
            || code.ends_with("=>")
            || code.ends_with('<')
            || code.contains("->")
            || code.contains("where"))
    {
        return true;
    }
    let lower = code.to_ascii_lowercase();
    lower.starts_with("else")
        || lower.starts_with("elif ")
        || lower.starts_with("elif(")
        || lower.starts_with("catch")
        || lower.starts_with("finally")
        || lower.starts_with("except")
        || lower.starts_with("} else")
        || lower.starts_with("} catch")
        || lower.starts_with("} finally")
        || lower.starts_with("} while")
}

fn is_block_closer(trimmed: &str) -> bool {
    if is_continuation_opener(trimmed) {
        return false;
    }
    trimmed.starts_with('}')
        || trimmed.starts_with(')')
        || trimmed.starts_with(']')
        || matches!(trimmed, "end" | "end;" | "fi" | "done" | "esac")
}

fn next_non_empty_row<'a>(
    content: &'a str,
    line_starts: &[usize],
    from_row: usize,
    to_row: usize,
) -> Option<(usize, usize, &'a str)> {
    for row in from_row..=to_row {
        let text = get_line_info(content, line_starts, row).text;
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            let cols = measure_indent_cols(get_leading_whitespace(text), 4);
            return Some((row, cols, trimmed));
        }
    }
    None
}

fn next_non_empty_row_skipping_brace_trivia<'a>(
    content: &'a str,
    line_starts: &[usize],
    from_row: usize,
    to_row: usize,
) -> Option<(usize, usize, &'a str)> {
    let mut in_block_comment = false;
    for row in from_row..=to_row {
        let text = get_line_info(content, line_starts, row).text;
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        if in_block_comment {
            if trimmed.contains("*/") {
                in_block_comment = false;
            }
            continue;
        }
        let cols = measure_indent_cols(get_leading_whitespace(text), 4);
        if is_brace_block_trivia(trimmed) {
            if let Some(rest) = trimmed.strip_prefix("/*")
                && !rest.contains("*/")
            {
                in_block_comment = true;
            }
            continue;
        }
        return Some((row, cols, trimmed));
    }
    None
}

fn compute_anchor_scope(
    content: &str,
    line_starts: &[usize],
    anchor_row: usize,
    outer_end_row: usize,
    flavor: LiteralFlavor,
) -> AnchorScope {
    let anchor_text = get_line_info(content, line_starts, anchor_row).text;
    let anchor_trimmed = anchor_text.trim();
    let anchor_cols = measure_indent_cols(get_leading_whitespace(anchor_text), 4);

    if is_ini_section_header(anchor_trimmed) {
        let mut end_row = outer_end_row;
        for row in (anchor_row + 1)..=outer_end_row {
            let text = get_line_info(content, line_starts, row).text;
            let trimmed = text.trim();
            if !trimmed.is_empty()
                && measure_indent_cols(get_leading_whitespace(text), 4) <= anchor_cols
                && is_ini_section_header(trimmed)
            {
                end_row = row - 1;
                break;
            }
        }
        return AnchorScope {
            start_row: anchor_row,
            end_row,
        };
    }

    if let Some(level) = markdown_heading_level(anchor_trimmed) {
        let mut end_row = outer_end_row;
        let mut active_fence: Option<(u8, usize)> = None;
        for row in (anchor_row + 1)..=outer_end_row {
            let trimmed = get_line_info(content, line_starts, row).text.trim();
            if let Some((fence_char, fence_len)) = active_fence {
                if is_markdown_fence_close(trimmed, fence_char, fence_len) {
                    active_fence = None;
                }
                continue;
            }
            if let Some(fence) = markdown_fence_open(trimmed) {
                active_fence = Some(fence);
                continue;
            }
            if let Some(next_level) = markdown_heading_level(trimmed)
                && next_level <= level
            {
                end_row = row - 1;
                break;
            }
        }
        return AnchorScope {
            start_row: anchor_row,
            end_row,
        };
    }

    let anchor_shape = analyze_anchor_line(anchor_trimmed);
    let first_body = next_non_empty_row_skipping_brace_trivia(
        content,
        line_starts,
        anchor_row + 1,
        outer_end_row,
    );
    let closes_before_continuation = |row: usize, line: &str| {
        strip_trailing_line_comment(line) == ")"
            && next_non_empty_row_skipping_brace_trivia(
                content,
                line_starts,
                row + 1,
                outer_end_row,
            )
            .is_some_and(|(_, cols, next)| cols == anchor_cols && is_continuation_opener(next))
    };
    let has_indented_or_allman_body = matches!(
        first_body,
        Some((_, cols, trimmed)) if cols > anchor_cols || (cols == anchor_cols && strip_trailing_line_comment(trimmed) == "{")
    );
    if !anchor_shape.is_comment_or_directive
        && !has_indented_or_allman_body
        && (anchor_shape.is_single_line_closed_block || anchor_shape.ends_with_semicolon)
    {
        return AnchorScope {
            start_row: anchor_row,
            end_row: anchor_row,
        };
    }

    let opens_allman = first_body.is_some_and(|(_, cols, line)| {
        cols == anchor_cols && strip_trailing_line_comment(line) == "{"
    });
    let scan_from = if anchor_shape.has_unclosed_brace {
        Some(anchor_row + 1)
    } else if opens_allman {
        first_body.map(|(row, _, _)| row + 1)
    } else {
        first_body
            .filter(|(row, cols, trimmed)| {
                *cols > anchor_cols
                    || (*cols == anchor_cols
                        && (is_continuation_opener(trimmed)
                            || closes_before_continuation(*row, trimmed)))
            })
            .map(|(row, _, _)| row)
    };

    if let Some(start_scan) = scan_from {
        let mut in_brace_body = anchor_shape.has_unclosed_brace || opens_allman;
        let mut literals = LiteralScan::default();
        if anchor_shape.has_unclosed_brace {
            literals.structural_text(anchor_text, flavor);
        }
        for row in start_scan..=outer_end_row {
            let text = get_line_info(content, line_starts, row).text;
            let trimmed = if in_brace_body {
                let Some(structural) = literals.structural_text(text, flavor) else {
                    continue;
                };
                structural
            } else {
                text.trim()
            };
            if trimmed.is_empty()
                || is_brace_block_trivia(trimmed)
                || (literals.is_open() && !trimmed.starts_with('}'))
            {
                continue;
            }
            let cols = measure_indent_cols(get_leading_whitespace(text), 4);
            if cols < anchor_cols {
                return AnchorScope {
                    start_row: anchor_row,
                    end_row: row - 1,
                };
            }
            if cols == anchor_cols {
                // A multiline argument list may close on its own line before a
                // Rust where clause, return type or Allman opening brace.
                if !in_brace_body && closes_before_continuation(row, trimmed) {
                    continue;
                }
                if is_continuation_opener(trimmed) {
                    if analyze_anchor_line(trimmed).has_unclosed_brace {
                        in_brace_body = true;
                    }
                    continue;
                }
                if is_block_closer(trimmed) {
                    if let Some((_, next_cols, next_trimmed)) =
                        next_non_empty_row(content, line_starts, row + 1, outer_end_row)
                        && next_cols == anchor_cols
                        && is_continuation_opener(next_trimmed)
                    {
                        continue;
                    }
                    return AnchorScope {
                        start_row: anchor_row,
                        end_row: row,
                    };
                }
                return AnchorScope {
                    start_row: anchor_row,
                    end_row: row - 1,
                };
            }
        }
        return AnchorScope {
            start_row: anchor_row,
            end_row: if literals.is_open() {
                anchor_row
            } else {
                outer_end_row
            },
        };
    }

    AnchorScope {
        start_row: anchor_row,
        end_row: if !anchor_shape.is_comment_or_directive
            && anchor_trimmed
                .split(|c: char| !c.is_alphanumeric() && c != '_')
                .any(|word| {
                    matches!(
                        (flavor, word),
                        (LiteralFlavor::Rust, "fn") | (LiteralFlavor::JavaScript, "function")
                    )
                }) {
            anchor_row
        } else {
            anchor_row
                .saturating_add(FLAT_ANCHOR_RADIUS)
                .min(outer_end_row)
        },
    }
}

fn find_anchor_rows_in_range(
    content: &str,
    line_starts: &[usize],
    from_row: usize,
    to_row: usize,
    anchor: &str,
) -> Vec<usize> {
    if from_row > to_row {
        return Vec::new();
    }
    let mut exact = Vec::new();
    let mut prefix = Vec::new();
    for row in from_row..=to_row {
        let trimmed = get_line_info(content, line_starts, row).text.trim();
        if trimmed == anchor {
            exact.push(row);
        } else if exact.is_empty() && is_anchor_prefix_match(trimmed, anchor) {
            prefix.push(row);
        }
    }
    if exact.is_empty() { prefix } else { exact }
}

pub(crate) fn resolve_anchor_scopes<'a>(
    content: &str,
    line_starts: &[usize],
    line_count: usize,
    anchors: &'a [String],
    path: &str,
) -> Result<Vec<AnchorScope>, &'a str> {
    let flavor = LiteralFlavor::for_path(path);
    if line_count == 0 {
        return Err(anchors.first().map_or("", String::as_str));
    }
    let mut scopes = vec![AnchorScope {
        start_row: 1,
        end_row: line_count,
    }];
    for (depth, anchor) in anchors.iter().enumerate() {
        let mut next_scopes = Vec::new();
        for scope in &scopes {
            let search_from = if depth == 0 {
                scope.start_row
            } else {
                scope.start_row.saturating_add(1)
            };
            for row in
                find_anchor_rows_in_range(content, line_starts, search_from, scope.end_row, anchor)
            {
                let child = compute_anchor_scope(content, line_starts, row, scope.end_row, flavor);
                if !next_scopes.contains(&child) {
                    next_scopes.push(child);
                }
            }
        }
        if next_scopes.is_empty() {
            return Err(anchor.as_str());
        }
        scopes = next_scopes;
    }
    Ok(scopes)
}
