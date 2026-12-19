//! Bound local ranking evidence to a declaration or its nearby branch.

use super::{MatchedLine, declaration_name, retrieval};
use crate::diff_impact::callers::line_calls_symbol;

fn indent_width(line: &str) -> usize {
    line.bytes()
        .take_while(|b| matches!(b, b' ' | b'\t'))
        .map(|b| if b == b'\t' { 4 } else { 1 })
        .sum()
}

fn is_python_def(raw: &str) -> bool {
    let mut words = raw.split_whitespace();
    match words.next() {
        Some("def") => true,
        Some("async") => words.next() == Some("def"),
        _ => false,
    }
}

fn strip_line_comment(raw: &str) -> &str {
    let bytes = raw.as_bytes();
    let mut in_double = false;
    let mut i = 0;
    while i < bytes.len() {
        if in_double {
            if bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i] == b'"' {
                in_double = false;
            }
            i += 1;
            continue;
        }
        if bytes[i] == b'"' {
            in_double = true;
            i += 1;
            continue;
        }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') && (i == 0 || bytes[i - 1] != b':') {
            return &raw[..i];
        }
        i += 1;
    }
    raw
}

fn update_python_triple_quote(raw: &str, active: &mut Option<&'static [u8]>) {
    let bytes = raw.as_bytes();
    let mut i = 0;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        if let Some(delim) = *active {
            if bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i..].starts_with(delim) {
                *active = None;
                i += 3;
                continue;
            }
            i += 1;
            continue;
        }
        if let Some(q) = quote {
            if bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i] == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if bytes[i] == b'#' {
            break;
        }
        if bytes[i..].starts_with(b"\"\"\"") {
            *active = Some(b"\"\"\"");
            i += 3;
            continue;
        }
        if bytes[i..].starts_with(b"'''") {
            *active = Some(b"'''");
            i += 3;
            continue;
        }
        if matches!(bytes[i], b'"' | b'\'') {
            quote = Some(bytes[i]);
        }
        i += 1;
    }
}

fn enclosing_python_def_indent(
    lines: &[MatchedLine<'_>],
    index: usize,
    lookahead: usize,
) -> Option<usize> {
    let mut min_indent = indent_width(lines[index].raw);
    if min_indent == 0 {
        return None;
    }
    let floor = index.saturating_sub(lookahead * 2);
    for i in (floor..index).rev() {
        let raw = lines[i].raw;
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let width = indent_width(raw);
        if width < min_indent {
            if is_python_def(raw) {
                return Some(width);
            }
            min_indent = width;
            if min_indent == 0 {
                break;
            }
        }
    }
    None
}

// Longer queries can use a declaration's body or a branch's setup, but must
// not collect missing terms from a neighboring function.
pub(super) fn local_context<'a>(
    lines: &'a [MatchedLine<'a>],
    index: usize,
    declaration: bool,
    lookahead: usize,
) -> &'a [MatchedLine<'a>] {
    let (start, mut stop_indent, mut indented) = if declaration {
        if strip_line_comment(lines[index].raw)
            .trim_end()
            .ends_with(['}', ';'])
        {
            return &lines[index..=index];
        }
        (
            index,
            indent_width(lines[index].raw),
            is_python_def(lines[index].raw),
        )
    } else {
        let index_indent = indent_width(lines[index].raw);
        let fallback = index.saturating_sub(8);
        if let Some(decl) = (fallback..index).rev().find(|&i| {
            let raw = lines[i].raw;
            declaration_name(raw).is_some()
                && (!is_python_def(raw) || indent_width(raw) < index_indent)
        }) {
            (
                decl,
                indent_width(lines[decl].raw),
                is_python_def(lines[decl].raw),
            )
        } else {
            (fallback, index_indent.saturating_sub(1), false)
        }
    };
    if !declaration
        && !indented
        && let Some(def_indent) = enclosing_python_def_indent(lines, index, lookahead)
    {
        indented = true;
        stop_indent = def_indent;
    }
    let end = lines.len().min(index + 1 + lookahead);
    let mut triple_quote: Option<&'static [u8]> = None;
    let mut stop = None;
    for (i, matched) in lines.iter().enumerate().take(end).skip(index + 1) {
        let raw = matched.raw;
        let line = raw.trim();
        let width = indent_width(raw);
        if indented && triple_quote.is_some() {
            update_python_triple_quote(raw, &mut triple_quote);
            continue;
        }
        // A multiline def can close its parameter list at the declaration indent.
        let dedent = indented && !line.is_empty() && !line.starts_with(['#', ')']);
        let closes_brace = strip_line_comment(raw).trim_start().starts_with('}');
        if ((closes_brace || dedent) || declaration_name(line).is_some()) && width <= stop_indent {
            stop = Some(i);
            break;
        }
        if indented {
            update_python_triple_quote(raw, &mut triple_quote);
        }
    }
    &lines[start..stop.unwrap_or(end)]
}

// A one-line wrapper can delegate the action to a nearby implementation.
// Require a call to its name before considering that declaration's body.
pub(super) fn declaration_context<'a>(
    lines: &'a [MatchedLine<'a>],
    index: usize,
    lookahead: usize,
) -> &'a [MatchedLine<'a>] {
    let body = local_context(lines, index, true, lookahead);
    let mut statements = body[1..].iter().filter(|line| {
        let trimmed = line.raw.trim();
        !trimmed.is_empty() && !retrieval::is_comment(trimmed)
    });
    if let (Some(call), None) = (statements.next(), statements.next())
        && let Some(helper) =
            (index.saturating_sub(lookahead)..lines.len().min(index + 1 + lookahead)).find(|&i| {
                i != index
                    && declaration_name(lines[i].raw)
                        .is_some_and(|name| !name.is_empty() && line_calls_symbol(call.raw, name))
            })
    {
        return local_context(lines, helper, true, lookahead);
    }
    body
}
