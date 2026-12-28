//! Small, complete Rust searches can expose otherwise ambiguous method names.
//! Quote nearby source lines only. Do not resolve types or load extra artifacts.

use super::AstCaches;
use super::enclosing::IndexedOutlineSymbol;
use super::forwarder::method_declaration;
use crate::parse::types::{
    DefinitionPreview, EnclosingTag, OutputMode, SearchLine, SearchQuery, TextSearchResult,
};
use agyrs_core::lang::{FileLang, detect_file_lang};

pub(crate) fn attach(query: &SearchQuery, result: &mut TextSearchResult, caches: &AstCaches) {
    if !query.enclosing
        || query.has_ast_filters()
        || query.definition_body_explicit
        || query.context_lines != 0
        || query.output_mode != OutputMode::Content
        || query.multiline
        || query.result_page.as_ref().is_some_and(|p| p.offset != 0)
        || result.total_matches > 16
    {
        return;
    }
    let mut method = None;
    for file in &result.files {
        if detect_file_lang(&file.abs_path) != Some(FileLang::Rust) {
            return;
        }
        for hit in &file.lines {
            if let Some(EnclosingTag::Def { kind, name, .. }) = &hit.annotation {
                if kind != "fn"
                    || method.is_some_and(|other| name != other)
                    || !method_declaration(&hit.text, name)
                {
                    return;
                }
                method = Some(name);
            }
        }
    }
    let Some(method) = method.cloned() else {
        return;
    };
    for file in &mut result.files {
        let entry = caches.entry(&file.abs_path, query.encoding);
        let (Some(Some(source)), Some(Some(symbols))) = (entry.source.get(), entry.symbols.get())
        else {
            continue;
        };
        if source.text.len() > 512 * 1024 || source.text.contains('\u{fffd}') {
            continue;
        }
        let text = agyrs_core::encoding::normalize_crlf_cow(&source.text);
        if agyrs_core::rev::content_rev(&text) != file.source_rev {
            continue;
        }
        let mut seen: Vec<_> = file.lines.iter().map(|hit| hit.line_number).collect();
        for hit in &mut file.lines {
            let Some((line, row)) = declaration(&text, symbols, hit, &method) else {
                continue;
            };
            if !seen.contains(&line)
                && row.len() <= 160
                && row.chars().count() <= query.max_line_chars
            {
                seen.push(line);
                hit.definition = Some(Box::new(DefinitionPreview::Scope {
                    line,
                    text: row.to_owned(),
                }));
            }
        }
    }
}

fn declaration<'a>(
    source: &'a str,
    symbols: &[IndexedOutlineSymbol],
    hit: &SearchLine,
    method: &str,
) -> Option<(usize, &'a str)> {
    let (start, end, receiver) = match hit.annotation.as_ref()? {
        EnclosingTag::Def {
            start_line,
            end_line,
            ..
        } => (*start_line, *end_line, "self"),
        EnclosingTag::RefIn {
            kind,
            start_line,
            end_line,
            ..
        } if kind == "fn" => {
            let (left, right) = (hit.match_start?, hit.match_end?);
            let prefix = hit.text.get(..left)?.strip_suffix('.')?;
            if hit.text.get(left..right)? != method
                || !hit.text.get(right..)?.starts_with('(')
                || prefix.contains(['"', '\'', '/'])
            {
                return None;
            }
            let name = prefix
                .rsplit([' ', '\t', '!', '(', '=', '&', '{', ','])
                .next()?;
            if !identifier(name) || bare_use(prefix.strip_suffix(name)?, name) {
                return None;
            }
            (*start_line, *end_line, name)
        }
        _ => return None,
    };
    let mut functions = symbols
        .iter()
        .filter(|s| s.kind == "fn" && s.start_line == start && s.end_line == end);
    let function = functions.next()?;
    if functions.next().is_some() {
        return None;
    }
    if receiver == "self" {
        let owner = symbols.iter().find(|s| {
            s.kind == "impl"
                && s.depth + 1 == function.depth
                && s.start_line < start
                && s.end_line >= end
        })?;
        let row = source.lines().nth(owner.decl_line.checked_sub(1)?)?.trim();
        return (row.starts_with("impl") && row.ends_with('{') && !row.contains('/'))
            .then_some((owner.decl_line, row));
    }
    local_declaration(source, function.decl_line, hit.line_number, receiver)
}

fn identifier(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

// Earlier field accesses are fine. A standalone occurrence could bind a new
// receiver in a let pattern, a loop, a match arm or a closure.
fn bare_use(row: &str, name: &str) -> bool {
    row.split(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '.'))
        .any(|part| part == name)
}

// Only a plain parameter or a direct field binding at the start of the body.
// Omit competing local bindings rather than choosing one by proximity.
fn local_declaration<'a>(
    source: &'a str,
    first: usize,
    at: usize,
    name: &str,
) -> Option<(usize, &'a str)> {
    if at.checked_sub(first)? > 32 {
        return None;
    }
    let mut found = None;
    let mut in_header = true;
    let mut first_statement = true;
    for (i, row) in source
        .lines()
        .enumerate()
        .take(at - 1)
        .skip(first.checked_sub(1)?)
    {
        let row = row.trim();
        if in_header {
            if row.contains(['/', '"', ';', '}']) {
                return None;
            }
            if row.split(['(', ',']).any(|part| {
                part.trim_start()
                    .strip_prefix(name)
                    .is_some_and(|s| s.starts_with(": "))
            }) {
                if found.is_some() {
                    return None;
                }
                found = Some((i + 1, row));
            }
            in_header = !row.ends_with('{');
        } else {
            if bare_use(row, name) {
                let (var, value) = row.strip_prefix("let ")?.split_once(" = ")?;
                if !first_statement
                    || found.is_some()
                    || var != name
                    || !value
                        .trim_start_matches('&')
                        .strip_suffix(';')?
                        .split('.')
                        .all(identifier)
                {
                    return None;
                }
                found = Some((i + 1, row));
            }
            first_statement = false;
        }
    }
    if in_header { None } else { found }
}
