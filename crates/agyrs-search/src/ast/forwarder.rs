//! Optional evidence for a simple Rust self-call. Use only the outline from
//! the current scan, before transient per-file entries are released.

use super::AstFileEntry;
use super::enclosing::IndexedOutlineSymbol;
use crate::parse::types::{EnclosingTag, MethodSignature, SearchLine};
use agyrs_core::lang::{FileLang, detect_file_lang};
use std::path::Path;

impl AstFileEntry {
    pub(crate) fn mark_forwarders<'a>(
        &self,
        path: &Path,
        lines: impl Iterator<Item = &'a mut SearchLine>,
    ) {
        if detect_file_lang(path) != Some(FileLang::Rust) {
            return;
        }
        let (Some(Some(source)), Some(Some(symbols))) = (self.source.get(), self.symbols.get())
        else {
            return;
        };
        // Bound extra line lookups even for broad definition searches. Do not
        // build a second line index or retain the AST across scanned files.
        if source.text.len() > 512 * 1024 {
            return;
        }
        let candidates = lines.filter(|line| {
            matches!(&line.annotation, Some(EnclosingTag::Def { start_line, end_line, .. })
                if *start_line == line.line_number && *end_line == start_line + 2)
                && line.text.contains("self")
                && line.text.trim_end().ends_with('{')
        });
        for line in candidates.take(4) {
            if let Some(EnclosingTag::Def { signature, .. }) = &mut line.annotation {
                *signature =
                    same_impl_signature(&source.text, symbols, line.line_number).map(Box::new);
            }
        }
    }
}

// A same-named associated function (e.g. `fn run(selfish: bool)`) is
// not a method. Keep only simple one-line declarations with a receiver.
pub(super) fn method_declaration(text: &str, name: &str) -> bool {
    let Some((declared, params)) = text
        .split_once("fn ")
        .and_then(|(_, rest)| rest.split_once('('))
    else {
        return false;
    };
    declared.trim() == name
        && params.split_once([',', ')']).is_some_and(|(first, _)| {
            matches!(first.trim(), "self" | "mut self" | "&self" | "&mut self")
        })
}

fn same_impl_signature(
    source: &str,
    symbols: &[IndexedOutlineSymbol],
    line: usize,
) -> Option<MethodSignature> {
    let mut rows = source.lines();
    let declaration = rows.nth(line.checked_sub(1)?)?;
    let statement = rows.next()?.trim();
    if rows.next()?.trim() != "}" {
        return None;
    }
    let (name, args) = statement
        .strip_suffix(';')
        .unwrap_or(statement)
        .strip_prefix("self.")?
        .strip_suffix(')')?
        .split_once('(')?;
    // Exclude chained calls, closures, string contents and nested expressions.
    if !args
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"_, &.".contains(&b))
    {
        return None;
    }
    let owner = symbols.iter().find(|s| {
        s.kind == "impl" && s.start_line < line && s.end_line > line && !s.name.contains(" for ")
    })?;
    let sibling = |s: &&IndexedOutlineSymbol| {
        s.kind == "fn"
            && s.depth == owner.depth + 1
            && owner.start_line < s.decl_line
            && s.decl_line < owner.end_line
    };
    let caller = symbols
        .iter()
        .filter(sibling)
        .find(|s| s.decl_line == line)?;
    if !method_declaration(declaration, &caller.bare_name) {
        return None;
    }
    let mut matches = symbols
        .iter()
        .filter(sibling)
        .filter(|s| s.bare_name == name);
    let target = matches.next()?;
    if target.decl_line == line
        || matches.next().is_some()
        || target.inline_test != caller.inline_test
    {
        return None;
    }
    let text = source.lines().nth(target.decl_line.checked_sub(1)?)?.trim();
    if text.len() > 160
        || !text.ends_with('{')
        || text.contains(['}', '/'])
        || !method_declaration(text, name)
    {
        return None;
    }
    Some(MethodSignature {
        line: target.decl_line,
        text: text.to_owned(),
    })
}
