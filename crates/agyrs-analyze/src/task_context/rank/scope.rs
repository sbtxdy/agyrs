//! Bound local ranking evidence to a declaration or its nearby branch.

use super::{MatchedLine, declaration_name};
use crate::diff_impact::callers::line_calls_symbol;

fn indent_width(line: &str) -> usize {
    line.bytes()
        .take_while(|b| matches!(b, b' ' | b'\t'))
        .map(|b| if b == b'\t' { 4 } else { 1 })
        .sum()
}

// Longer queries can use a declaration's body or a branch's setup, but must
// not collect missing terms from a neighboring function.
pub(super) fn local_context<'a>(
    lines: &'a [MatchedLine<'a>],
    index: usize,
    declaration: bool,
    lookahead: usize,
) -> &'a [MatchedLine<'a>] {
    let (start, stop_indent) = if declaration {
        if lines[index].raw.trim_end().ends_with(['}', ';']) {
            return &lines[index..=index];
        }
        (index, indent_width(lines[index].raw))
    } else {
        let fallback = index.saturating_sub(8);
        if let Some(decl) = (fallback..index)
            .rev()
            .find(|&i| declaration_name(lines[i].raw).is_some())
        {
            (decl, indent_width(lines[decl].raw))
        } else {
            (fallback, indent_width(lines[index].raw).saturating_sub(1))
        }
    };
    let end = lines.len().min(index + 1 + lookahead);
    let mut words = lines[start].raw.split_whitespace();
    let indented = match words.next() {
        Some("def") => true,
        Some("async") => words.next() == Some("def"),
        _ => false,
    };
    let stop = (index + 1..end).find(|&i| {
        let raw = lines[i].raw;
        let line = raw.trim();
        // A multiline def can close its parameter list at the declaration indent.
        let dedent = indented && !line.is_empty() && !line.starts_with(['#', ')']);
        (line == "}" || dedent) && indent_width(raw) <= stop_indent
            || declaration_name(line).is_some()
    });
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
    if let [_, call] = body
        && !call.raw.trim_start().starts_with(['/', '#'])
        && let Some(helper) = (index.saturating_sub(32)..lines.len().min(index + 33)).find(|&i| {
            i != index
                && declaration_name(lines[i].raw)
                    .is_some_and(|name| !name.is_empty() && line_calls_symbol(call.raw, name))
        })
    {
        return local_context(lines, helper, true, lookahead);
    }
    body
}
