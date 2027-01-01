mod code_mask;

use agyrs_core::lang::{FileLang, detect_file_lang, symbol_name_eq};
use agyrs_core::{AstAnalyzer, OutlineSymbol};
use code_mask::{
    find_decl_member_in_span, find_first_non_keyword_ident, find_qualified_member_in_line,
    find_symbol_word_in_line, identifier_at, mask_non_code_lines,
};
use std::path::Path;

pub(crate) fn validate_position(
    line: Option<usize>,
    character: Option<usize>,
    symbol: Option<&str>,
) -> Result<(), String> {
    if line == Some(0) || character.is_some() && (line.is_none() || symbol.is_some()) {
        return Err(
            "Error: use 1-based 'line' with at most one of 'character' and 'symbol'.".into(),
        );
    }
    Ok(())
}

fn utf16_col_to_byte_col(line_text: &str, utf16_col: usize) -> Result<usize, String> {
    let mut acc = 0usize;
    for (idx, ch) in line_text.char_indices() {
        if acc == utf16_col {
            return Ok(idx);
        }
        acc += ch.len_utf16();
        if acc > utf16_col {
            break;
        }
    }
    (acc == utf16_col)
        .then_some(line_text.len())
        .ok_or_else(|| {
            "Error: 'character' must be a valid UTF-16 boundary on the requested line.".into()
        })
}

fn parse_top_level_target(target: &str) -> Option<&str> {
    let rest = target.trim().strip_prefix("::")?.trim();
    (!rest.is_empty() && !rest.contains("::") && !rest.contains('.')).then_some(rest)
}

fn split_qualified_symbol(target: &str) -> (Option<&str>, &str) {
    let split = match (target.rfind("::"), target.rfind('.')) {
        (Some(c), Some(d)) if c > d => Some((&target[..c], &target[c + 2..])),
        (Some(c), Some(d)) if d > c => Some((&target[..d], &target[d + 1..])),
        (Some(c), None) => Some((&target[..c], &target[c + 2..])),
        (None, Some(d)) => Some((&target[..d], &target[d + 1..])),
        _ => None,
    };
    if let Some((parent, member)) = split {
        let (p, m) = (parent.trim(), member.trim());
        if !p.is_empty() && !m.is_empty() {
            return (Some(p), m);
        }
    }
    (None, target)
}

fn split_go_receiver_method(name: &str) -> Option<(&str, &str)> {
    let (recv, method) = name.strip_prefix('(')?.rsplit_once(')')?;
    let recv_no_gen = recv.split('[').next().unwrap_or(recv);
    let recv_ty = recv_no_gen
        .split_whitespace()
        .next_back()?
        .trim_start_matches(['*', '&'])
        .trim();
    let method_name = method.trim();
    (!recv_ty.is_empty() && !method_name.is_empty()).then_some((recv_ty, method_name))
}

fn strip_generics(s: &str) -> &str {
    let trimmed = s.trim();
    trimmed[..trimmed.find(['<', '[']).unwrap_or(trimmed.len())].trim()
}

fn split_type_segments(s: &str) -> Vec<&str> {
    strip_generics(s)
        .split("::")
        .flat_map(|seg| seg.split('.'))
        .map(str::trim)
        .filter(|seg| !seg.is_empty())
        .collect()
}

/// Returns `2` for direct container or `Trait for Type` target-type match,
/// `1` for `Trait for Type` trait-side match, `0` for no match.
fn parent_match_rank(container: &str, want_parent: &str) -> u8 {
    let (c, w) = (container.trim(), want_parent.trim());
    if c.is_empty() || w.is_empty() {
        return 0;
    }
    if c == w {
        return 2;
    }
    if let Some((tr, ty)) = c.split_once(" for ") {
        let ty_rank = parent_match_rank(ty, w);
        return if ty_rank > 0 {
            ty_rank
        } else {
            u8::from(parent_match_rank(tr, w) > 0)
        };
    }
    if w.contains(['<', '[']) {
        return u8::from(
            c.strip_suffix(w)
                .is_some_and(|prefix| prefix.ends_with("::") || prefix.ends_with('.')),
        ) * 2;
    }
    if strip_generics(c) == strip_generics(w) {
        return 2;
    }
    let (c_segs, w_segs) = (split_type_segments(c), split_type_segments(w));
    u8::from(!w_segs.is_empty() && c_segs.len() >= w_segs.len() && c_segs.ends_with(&w_segs)) * 2
}

fn ancestors_match_parent_rank(
    ancestors: &[String],
    inline_parent: Option<&str>,
    want_parent: &str,
) -> u8 {
    let mut chain: Vec<&str> = ancestors.iter().map(String::as_str).collect();
    if let Some(p) = inline_parent {
        chain.push(p);
    }
    let Some(&last) = chain.last() else {
        return 0;
    };
    let last_rank = parent_match_rank(last, want_parent);
    if last_rank > 0 {
        return last_rank;
    }
    let w_segs = split_type_segments(want_parent);
    if w_segs.len() > 1 && chain.len() >= w_segs.len() {
        let mut min_rank = 2u8;
        for (c, w) in chain[chain.len() - w_segs.len()..].iter().zip(&w_segs) {
            let r = parent_match_rank(c, w);
            if r == 0 {
                return 0;
            }
            min_rank = min_rank.min(r);
        }
        return min_rank;
    }
    0
}

#[derive(Clone, Copy)]
struct SymbolQuery<'a> {
    lang: Option<FileLang>,
    top_level: Option<&'a str>,
    parent: Option<&'a str>,
    member: &'a str,
    raw_target: &'a str,
}

impl<'a> SymbolQuery<'a> {
    fn new(file: &Path, raw_target: &'a str) -> Self {
        let top_level = parse_top_level_target(raw_target);
        let (parent, member) =
            top_level.map_or_else(|| split_qualified_symbol(raw_target), |top| (None, top));
        Self {
            lang: detect_file_lang(file),
            top_level,
            parent,
            member,
            raw_target,
        }
    }
}

#[derive(Debug, Clone)]
struct OutlineMatch {
    ancestors: Vec<String>,
    kind: String,
    name: String,
    decl_line: usize,
    start_line: usize,
    end_line: usize,
    rank: u8,
}

fn is_bare_top_level(ancestors: &[String], sym_name: &str) -> bool {
    ancestors.is_empty()
        && split_go_receiver_method(sym_name).is_none()
        && split_qualified_symbol(sym_name).0.is_none()
}

fn decl_kind_rank(kind: &str) -> u8 {
    if matches!(kind, "impl" | "reexport") {
        1
    } else {
        2
    }
}

fn match_symbol_rank(sym: &OutlineSymbol, ancestors: &[String], q: SymbolQuery<'_>) -> u8 {
    if let Some(top) = q.top_level {
        let hit = is_bare_top_level(ancestors, &sym.name)
            && (symbol_name_eq(q.lang, &sym.name, top) || strip_generics(&sym.name) == top);
        return if hit { decl_kind_rank(&sym.kind) } else { 0 };
    }
    if let Some(want_parent) = q.parent {
        if sym.name == q.raw_target {
            return 2;
        }
        let (inline_parent, sym_member) = split_go_receiver_method(&sym.name)
            .map(|(r, m)| (Some(r), m))
            .unwrap_or_else(|| split_qualified_symbol(&sym.name));
        return if symbol_name_eq(q.lang, sym_member, q.member) {
            ancestors_match_parent_rank(ancestors, inline_parent, want_parent)
        } else {
            0
        };
    }
    let short = q.raw_target.rsplit("::").next().unwrap_or(q.raw_target);
    let short = short.rsplit('.').next().unwrap_or(short);
    let hit = symbol_name_eq(q.lang, &sym.name, q.raw_target)
        || sym.name == short
        || strip_generics(&sym.name) == short
        || split_go_receiver_method(&sym.name).is_some_and(|(_, m)| m == short)
        || split_qualified_symbol(&sym.name).1 == short;
    if hit { decl_kind_rank(&sym.kind) } else { 0 }
}

fn collect_outline_matches_in(
    symbols: &[OutlineSymbol],
    ancestors: &mut Vec<String>,
    query: SymbolQuery<'_>,
    out: &mut Vec<OutlineMatch>,
) {
    for sym in symbols {
        let rank = match_symbol_rank(sym, ancestors, query);
        if rank > 0 {
            out.push(OutlineMatch {
                ancestors: ancestors.clone(),
                kind: sym.kind.clone(),
                name: sym.name.clone(),
                decl_line: sym.decl_line_or_start(),
                start_line: sym.start_line,
                end_line: sym.end_line.max(sym.start_line),
                rank,
            });
        }
        if !sym.children.is_empty() {
            ancestors.push(sym.name.clone());
            collect_outline_matches_in(&sym.children, ancestors, query, out);
            ancestors.pop();
        }
    }
}

fn collect_best_outline_matches(
    symbols: &[OutlineSymbol],
    query: SymbolQuery<'_>,
) -> Vec<OutlineMatch> {
    let mut matches = Vec::new();
    let mut ancestors = Vec::new();
    collect_outline_matches_in(symbols, &mut ancestors, query, &mut matches);
    let max_rank = matches.iter().map(|m| m.rank).max().unwrap_or(0);
    if max_rank > 0 {
        matches.retain(|m| m.rank == max_rank);
    }
    matches
}

pub(crate) fn has_definition(file: &Path, symbols: &[OutlineSymbol], target: &str) -> bool {
    collect_best_outline_matches(symbols, SymbolQuery::new(file, target))
        .iter()
        .any(|item| decl_kind_rank(&item.kind) == 2)
}

fn format_candidate_qualified_name(
    m: &OutlineMatch,
    sep: &str,
    mark_top: bool,
    keep_trait_impl: bool,
) -> String {
    if m.ancestors.is_empty() {
        if let Some((recv, method)) = split_go_receiver_method(&m.name) {
            return format!("{recv}.{method}");
        }
        if split_qualified_symbol(&m.name).0.is_some() || !mark_top {
            return m.name.clone();
        }
        return format!("::{}", m.name);
    }
    let mut parts: Vec<String> = m
        .ancestors
        .iter()
        .map(|anc| {
            let base = if keep_trait_impl {
                anc.as_str()
            } else {
                anc.split_once(" for ").map_or(anc.as_str(), |(_, ty)| ty)
            };
            strip_generics(base).to_string()
        })
        .collect();
    parts.push(m.name.clone());
    parts.join(sep)
}

fn format_ambiguity_error(
    file: &Path,
    sym: &str,
    member: &str,
    matches: &[OutlineMatch],
) -> String {
    let sep = match detect_file_lang(file) {
        Some(FileLang::Rust | FileLang::Cpp) | None => "::",
        _ => ".",
    };
    let mark_top = matches
        .iter()
        .any(|m| is_bare_top_level(&m.ancestors, &m.name))
        && matches
            .iter()
            .any(|m| !is_bare_top_level(&m.ancestors, &m.name));
    let mut names: Vec<String> = matches
        .iter()
        .map(|m| format_candidate_qualified_name(m, sep, mark_top, false))
        .collect();
    let dup_flags: Vec<bool> = names
        .iter()
        .map(|name| names.iter().filter(|other| *other == name).count() > 1)
        .collect();
    for (i, is_dup) in dup_flags.into_iter().enumerate() {
        if is_dup {
            names[i] = format_candidate_qualified_name(&matches[i], sep, mark_top, true);
        }
    }
    let top_hint = if mark_top {
        format!(" or ::{member}")
    } else {
        String::new()
    };
    let mut msg = format!(
        "Error: ambiguous symbol '{sym}' ({} matches) in '{}'; narrow with a qualified name (e.g. Parent{sep}{member}{top_hint}) or pass explicit 1-based 'line' and 0-based 'character':",
        matches.len(),
        file.display(),
    );
    for (m, qualified) in matches.iter().zip(names) {
        msg.push_str(&format!("\n  L{}  {} {}", m.decl_line, m.kind, qualified));
    }
    msg
}

pub(crate) fn outline_short_member(sym_name: &str) -> &str {
    split_go_receiver_method(sym_name)
        .map(|(_, m)| m)
        .unwrap_or_else(|| {
            strip_generics(split_qualified_symbol(sym_name.trim_start_matches("::")).1)
        })
}

fn collect_symbols_for_line<'a>(
    symbols: &'a [OutlineSymbol],
    line1: usize,
    exact: &mut Vec<&'a OutlineSymbol>,
    header_span: &mut Vec<&'a OutlineSymbol>,
) {
    for sym in symbols {
        let decl = sym.decl_line_or_start();
        let end = sym.end_line.max(sym.start_line);
        if decl == line1 {
            exact.push(sym);
        } else if sym.start_line <= line1 && line1 <= (decl + 4).min(end) {
            header_span.push(sym);
        }
        if !sym.children.is_empty() {
            collect_symbols_for_line(&sym.children, line1, exact, header_span);
        }
    }
}

fn align_single_line_ident(
    file: &Path,
    content: &str,
    line1: usize,
    line_text: &str,
    masked_lines: &[String],
    analyzer: &dyn AstAnalyzer,
) -> usize {
    let ast_symbols = analyzer.extract_symbols_from_str(file, content);
    let (mut exact, mut header_span) = (Vec::new(), Vec::new());
    collect_symbols_for_line(&ast_symbols, line1, &mut exact, &mut header_span);

    let primary = |s: &&OutlineSymbol| decl_kind_rank(&s.kind) == 2;
    let exact_primary: Vec<&OutlineSymbol> = exact.iter().copied().filter(primary).collect();
    let exact_pick = if exact_primary.is_empty() {
        &exact
    } else {
        &exact_primary
    };
    if let [only] = exact_pick.as_slice()
        && let Some((_, col)) =
            find_decl_member_in_span(masked_lines, line1, line1, outline_short_member(&only.name))
    {
        return col;
    }

    let span_hits: Vec<usize> = header_span
        .into_iter()
        .filter(|s| decl_kind_rank(&s.kind) == 2)
        .filter_map(|sym| {
            find_decl_member_in_span(masked_lines, line1, line1, outline_short_member(&sym.name))
                .map(|(_, col)| col)
        })
        .collect();
    if let [only_col] = span_hits.as_slice() {
        return *only_col;
    }

    find_first_non_keyword_ident(&masked_lines[line1 - 1]).unwrap_or_else(|| {
        line_text
            .char_indices()
            .find(|(_, c)| !c.is_whitespace())
            .map_or(0, |(idx, _)| idx)
    })
}

fn ok_pos(
    line0: usize,
    col: usize,
    detected: Option<String>,
) -> Result<((u32, u32), Option<String>), String> {
    Ok((
        (
            u32::try_from(line0).unwrap_or(u32::MAX),
            u32::try_from(col).unwrap_or(u32::MAX),
        ),
        detected,
    ))
}

pub(crate) fn masked_source(file: &Path, source: &str) -> Vec<String> {
    let lines: Vec<_> = source.lines().collect();
    mask_non_code_lines(file, &lines, lines.len())
}

fn before_type_arguments(prefix: &str) -> Option<&str> {
    let Some(args) = prefix.strip_suffix('>') else {
        return Some(prefix);
    };
    let mut depth = 1;
    for (offset, ch) in args.char_indices().rev() {
        match ch {
            '>' if !args[..offset].ends_with(['-', '=']) => depth += 1,
            '<' if depth == 1 => {
                let callee = &args[..offset];
                return Some(callee.strip_suffix("::").unwrap_or(callee));
            }
            '<' => depth -= 1,
            ';' => return None,
            _ => {}
        }
    }
    None
}

pub(crate) fn call_tokens(line: &str) -> impl Iterator<Item = (usize, &str)> {
    line.match_indices('(').filter_map(|(index, _)| {
        let prefix = line[..index].trim_end();
        let prefix = prefix.strip_suffix("?.").unwrap_or(prefix);
        let prefix = before_type_arguments(prefix)?;
        let prefix = prefix.strip_suffix("?.").unwrap_or(prefix);
        let prefix = prefix.strip_suffix('!').unwrap_or(prefix);
        let before =
            prefix.trim_end_matches(|ch: char| ch.is_alphanumeric() || matches!(ch, '_' | '$'));
        let name = &prefix[before.len()..];
        if name.is_empty()
            || matches!(
                name,
                "if" | "for"
                    | "while"
                    | "match"
                    | "return"
                    | "switch"
                    | "catch"
                    | "pub"
                    | "fn"
                    | "func"
                    | "function"
            )
            || matches!(
                before.split_whitespace().next_back(),
                Some("fn" | "func" | "def" | "function" | "class")
            )
        {
            return None;
        }
        Some((before.len(), name))
    })
}

fn powershell_position<'a>(
    source: &'a str,
    index: usize,
    byte: Option<usize>,
    symbol: Option<&str>,
) -> Result<Option<(usize, &'a str)>, String> {
    let Some(sites) = agyrs_outline::powershell_sites(source, index) else {
        return Ok(None);
    };
    let mut hits = sites.into_iter().filter(|(start, name)| {
        symbol.is_none_or(|wanted| symbol_name_eq(Some(FileLang::PowerShell), wanted, name))
            && byte.is_none_or(|column| (*start..*start + name.len()).contains(&column))
    });
    let first = hits.next();
    if hits.next().is_some() {
        return Err("Error: ambiguous command; specify 'character' or 'symbol'.".into());
    }
    Ok(first)
}

pub(crate) fn inspect_position(
    file: &Path,
    source: &str,
    line: Option<usize>,
    character: Option<usize>,
    symbol: Option<&str>,
    analyzer: &dyn AstAnalyzer,
) -> Result<((u32, u32), String), String> {
    if let Some(line1) = line {
        let index = line1.checked_sub(1).ok_or("Error: line must be 1-based.")?;
        let text = source
            .lines()
            .nth(index)
            .ok_or_else(|| format!("Error: line {line1} out of range."))?;
        let byte = character
            .map(|column| utf16_col_to_byte_col(text, column))
            .transpose()?;
        if detect_file_lang(file) == Some(FileLang::PowerShell)
            && let Some((offset, name)) = powershell_position(source, index, byte, symbol)?
        {
            return Ok(((index as u32, offset as u32), name.to_owned()));
        }
        let masked = masked_source(file, source);
        let code = &masked[index];
        if let Some(byte) = byte {
            if identifier_at(code, byte).is_none() {
                return Err("Error: no code identifier at requested UTF-16 column.".into());
            }
        } else if code.trim().is_empty() {
            return Err("Error: no code identifier on requested line.".into());
        } else if symbol.is_none_or(|name| !name.contains([':', '.'])) {
            let mut calls =
                call_tokens(code).filter(|(_, name)| symbol.is_none_or(|want| want == *name));
            if let Some((offset, name)) = calls.next() {
                if calls.next().is_some() {
                    return Err(
                        "Error: ambiguous call site; specify 'character' or 'symbol'.".into(),
                    );
                }
                return Ok(((index as u32, offset as u32), name.to_string()));
            }
        }
    }
    let (pos, detected) = resolve_pos0(file, source, line, character, symbol, analyzer)?;
    let detected = detected.ok_or_else(|| {
        "Error: no identifier at position; specify 'character' or 'symbol'.".to_string()
    })?;
    Ok((pos, detected))
}

pub(crate) fn resolve_pos0(
    file: &Path,
    content: &str,
    line_1based: Option<usize>,
    char_0based_utf16: Option<usize>,
    symbol: Option<&str>,
    analyzer: &dyn AstAnalyzer,
) -> Result<((u32, u32), Option<String>), String> {
    validate_position(line_1based, char_0based_utf16, symbol)?;
    let lines: Vec<&str> = content
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    if lines.is_empty() {
        return Err(format!("Error: '{}' is empty.", file.display()));
    }

    if let Some(line1) = line_1based {
        if line1 > lines.len() {
            return Err(format!(
                "Error: line {line1} out of range (1..={}) in '{}'.",
                lines.len(),
                file.display()
            ));
        }
        let line_text = lines[line1 - 1];
        let byte = char_0based_utf16
            .map(|column| utf16_col_to_byte_col(line_text, column))
            .transpose()?;
        if detect_file_lang(file) == Some(FileLang::PowerShell)
            && let Some((offset, name)) = powershell_position(content, line1 - 1, byte, symbol)?
        {
            return ok_pos(line1 - 1, offset, Some(name.to_owned()));
        }
        let byte_col = if let Some(byte) = byte {
            byte
        } else if let Some(sym) = symbol {
            let masked = mask_non_code_lines(file, &lines, line1);
            let mline = &masked[line1 - 1];
            let (parent_opt, member) = parse_top_level_target(sym)
                .map_or_else(|| split_qualified_symbol(sym), |top| (None, top));
            let found = parent_opt
                .and_then(|p| find_qualified_member_in_line(mline, p, member, sym.contains("::")))
                .or_else(|| find_symbol_word_in_line(mline, member))
                .or_else(|| find_symbol_word_in_line(mline, sym));
            found.ok_or_else(|| {
                format!(
                    "Error: symbol '{sym}' not found on line {line1} of '{}'.",
                    file.display()
                )
            })?
        } else {
            let masked = mask_non_code_lines(file, &lines, line1);
            align_single_line_ident(file, content, line1, line_text, &masked, analyzer)
        };
        let detected = symbol
            .map(str::to_string)
            .or_else(|| identifier_at(line_text, byte_col));
        return ok_pos(line1 - 1, byte_col, detected);
    }

    let sym = symbol.ok_or_else(|| {
        "Error: provide either 1-based 'line' (with optional 0-based 'character') or 'symbol'."
            .to_string()
    })?;
    let query = SymbolQuery::new(file, sym);
    let (parent, member) = (query.parent, query.member);
    let ast_symbols = analyzer.extract_symbols_from_str(file, content);
    let matches = collect_best_outline_matches(&ast_symbols, query);
    if matches.is_empty()
        && query.lang == Some(FileLang::PowerShell)
        && query.top_level.is_none()
        && parent.is_none()
        && let Some(graph) = analyzer.extract_call_graph(file, content)
    {
        let calls = graph.functions.iter().flat_map(|function| &function.calls);
        if let Some(site) = calls
            .chain(&graph.module_calls)
            .filter(|site| symbol_name_eq(query.lang, &site.name, sym))
            .min_by_key(|site| (site.line, site.byte_column0))
        {
            return ok_pos(site.line - 1, site.byte_column0, Some(site.name.clone()));
        }
    }
    let masked_lines = mask_non_code_lines(file, &lines, lines.len());

    if matches.len() > 1 {
        return Err(format_ambiguity_error(file, sym, member, &matches));
    }
    if let [only] = matches.as_slice() {
        let member = if query.lang == Some(FileLang::PowerShell) {
            &only.name
        } else {
            member
        };
        let span_end = (only.decl_line + 4)
            .min(only.end_line.max(only.decl_line))
            .min(lines.len());
        let wide_end = (only.start_line + 10)
            .min(only.end_line.max(only.start_line))
            .min(lines.len());
        let hit = find_decl_member_in_span(&masked_lines, only.decl_line, span_end, member)
            .or_else(|| find_decl_member_in_span(&masked_lines, only.start_line, wide_end, member));
        if let Some((line_idx, col)) = hit {
            return ok_pos(line_idx, col, Some(sym.to_string()));
        }
    }

    if query.top_level.is_some() && !ast_symbols.is_empty() {
        return Err(format!(
            "Error: top-level symbol '{sym}' not found in '{}'; pass explicit 1-based 'line' and 0-based 'character'.",
            file.display()
        ));
    }

    for (idx, masked_line) in masked_lines.iter().enumerate() {
        let hit = match parent {
            Some(p) => find_qualified_member_in_line(masked_line, p, member, sym.contains("::")),
            None => find_symbol_word_in_line(masked_line, sym),
        };
        if let Some(col) = hit {
            return ok_pos(idx, col, Some(sym.to_string()));
        }
    }

    Err(format!(
        "Error: symbol '{sym}' not found in '{}'; pass explicit 1-based 'line' and 0-based 'character'.",
        file.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use agyrs_core::NoopAstAnalyzer;
    use agyrs_outline::TreeSitterAstAnalyzer;

    fn parent_matches(container: &str, want_parent: &str) -> bool {
        parent_match_rank(container, want_parent) > 0
    }

    #[test]
    fn lsp_positions_reject_conflicting_selectors_and_invalid_utf16_offsets() {
        let resolve = |line, column, symbol| {
            resolve_pos0(
                Path::new("test.ts"),
                "foo(); bar();\n'🦀'; foo();",
                line,
                Some(column),
                symbol,
                &TreeSitterAstAnalyzer,
            )
        };
        for line in [None, Some(1)] {
            assert!(
                resolve(line, 7, Some("foo"))
                    .unwrap_err()
                    .contains("at most one")
            );
        }
        assert_eq!(resolve(Some(1), 7, None).unwrap().1.as_deref(), Some("bar"));
        for column in [2, 100] {
            assert!(
                resolve(Some(2), column, None)
                    .unwrap_err()
                    .contains("UTF-16")
            );
        }
        assert_eq!(resolve(Some(2), 6, None).unwrap().0, (1, 8));
    }

    #[test]
    fn powershell_position_keeps_call_columns_and_skips_noise() {
        let file = Path::new("sync.ps1");
        let src = "function Private:Get-Data { }\n& GET-DATA\n# Get-Data\n'Get-Data'\n";
        let analyzer = TreeSitterAstAnalyzer;
        let (pos, _) = resolve_pos0(file, src, None, None, Some("get-data"), &analyzer).unwrap();
        assert_eq!(pos, (0, 9));
        let (pos, _) = resolve_pos0(file, src, Some(2), None, Some("get-data"), &analyzer).unwrap();
        assert_eq!(pos, (1, 2));
        for line in [3, 4] {
            assert!(inspect_position(file, src, Some(line), Some(3), None, &analyzer).is_err());
        }
    }

    #[test]
    fn resolve_pos0_locates_qualified_impl_methods_and_trait_impls() {
        let analyzer = TreeSitterAstAnalyzer;
        let file = Path::new("sample.rs");
        let src = "\
pub struct LspManager<T>(T);
impl<T> LspManager<T> {
    pub fn warmup_at(&self) {}
}
pub trait Runner {
    fn run(&self);
}
pub struct Alpha;
pub struct Beta;
impl Alpha {
    pub fn run(&self) {}
}
impl Runner for Beta {
    fn run(&self) {}
}
";
        let (pos_mgr, _) = resolve_pos0(
            file,
            src,
            None,
            None,
            Some("LspManager::warmup_at"),
            &analyzer,
        )
        .expect("locate LspManager::warmup_at");
        assert_eq!(pos_mgr, (2, "    pub fn ".len() as u32));

        let (pos_alpha, _) = resolve_pos0(file, src, None, None, Some("Alpha::run"), &analyzer)
            .expect("locate Alpha::run");
        assert_eq!(pos_alpha, (10, "    pub fn ".len() as u32));

        let (pos_beta, _) = resolve_pos0(file, src, None, None, Some("Beta::run"), &analyzer)
            .expect("locate Beta::run via Trait for Beta");
        assert_eq!(pos_beta, (13, "    fn ".len() as u32));

        let (pos_trait, _) = resolve_pos0(file, src, None, None, Some("Runner::run"), &analyzer)
            .expect("locate Runner::run");
        assert_eq!(pos_trait, (5, "    fn ".len() as u32));

        let (pos_line, _) = resolve_pos0(
            file,
            src,
            Some(3),
            None,
            Some("LspManager::warmup_at"),
            &analyzer,
        )
        .expect("line + qualified symbol");
        assert_eq!(pos_line, (2, "    pub fn ".len() as u32));
    }

    #[test]
    fn resolve_pos0_qualified_callsite_column_and_rejection_without_container() {
        let analyzer = TreeSitterAstAnalyzer;
        let file = Path::new("caller.rs");
        let src = "\
pub fn run() {}
fn caller() {
    Alpha::run(); Beta::run();
}
";
        let (pos_beta, _) = resolve_pos0(file, src, None, None, Some("Beta::run"), &analyzer)
            .expect("locate Beta::run callsite");
        let expected_col = "    Alpha::run(); Beta::".len() as u32;
        assert_eq!(pos_beta, (2, expected_col));

        let (pos_line, _) = resolve_pos0(file, src, Some(3), None, Some("Beta::run"), &analyzer)
            .expect("line + Beta::run callsite");
        assert_eq!(pos_line, (2, expected_col));

        let err = resolve_pos0(file, src, None, None, Some("Gamma::run"), &analyzer)
            .expect_err("Gamma::run must not match unrelated run()");
        assert!(err.contains("Gamma::run"), "{err}");
    }

    #[test]
    fn split_qualified_and_go_receiver_and_parent_matches() {
        assert_eq!(
            split_qualified_symbol("crate::lsp::LspManager::warmup_at"),
            (Some("crate::lsp::LspManager"), "warmup_at")
        );
        assert_eq!(
            split_qualified_symbol("Server.Start"),
            (Some("Server"), "Start")
        );
        assert_eq!(split_qualified_symbol("::top_fn"), (None, "::top_fn"));
        assert_eq!(split_qualified_symbol("Foo::"), (None, "Foo::"));

        assert!(parent_matches("LspManager<T>", "LspManager"));
        assert!(parent_matches("Trait for LspManager", "LspManager"));
        assert!(parent_matches(
            "crate::mod_a::LspManager",
            "mod_a::LspManager"
        ));
        assert!(!parent_matches("Alpha", "Beta"));

        let analyzer = TreeSitterAstAnalyzer;
        let go_file = Path::new("srv.go");
        let go_src = "package main\ntype Server struct{}\nfunc (s *Server) Start() {}\n";
        let (pos_go, _) =
            resolve_pos0(go_file, go_src, None, None, Some("Server.Start"), &analyzer)
                .expect("locate Go receiver method");
        assert_eq!(pos_go, (2, "func (s *Server) ".len() as u32));

        let non_ascii_line = "let α1 = α;";
        assert_eq!(
            find_symbol_word_in_line(non_ascii_line, "α"),
            Some("let α1 = ".len())
        );
    }

    #[test]
    fn resolve_pos0_rejects_ambiguous_methods_and_disambiguates_qualified_and_top_level() {
        let analyzer = TreeSitterAstAnalyzer;
        let file = Path::new("ambig.rs");
        let src = "\
pub struct Alpha;
pub struct Beta;
pub fn compute_value() -> i32 { 0 }
impl Alpha {
    pub fn compute_value(&self) -> i32 { 1 }
}
impl Beta {
    pub fn compute_value(&self) -> i32 { 2 }
}
";
        let err = resolve_pos0(file, src, None, None, Some("compute_value"), &analyzer)
            .expect_err("ambiguous compute_value must fail");
        assert!(
            err.contains("ambiguous symbol 'compute_value' (3 matches)"),
            "{err}"
        );
        assert!(
            err.contains("L3") && err.contains("::compute_value"),
            "{err}"
        );
        assert!(
            err.contains("L5") && err.contains("Alpha::compute_value"),
            "{err}"
        );
        assert!(
            err.contains("L8") && err.contains("Beta::compute_value"),
            "{err}"
        );

        let (pos_top, _) = resolve_pos0(file, src, None, None, Some("::compute_value"), &analyzer)
            .expect("top-level ::compute_value");
        assert_eq!(pos_top, (2, "pub fn ".len() as u32));

        let (pos_alpha, _) = resolve_pos0(
            file,
            src,
            None,
            None,
            Some("Alpha::compute_value"),
            &analyzer,
        )
        .expect("Alpha::compute_value");
        assert_eq!(pos_alpha, (4, "    pub fn ".len() as u32));

        let (pos_beta, _) = resolve_pos0(
            file,
            src,
            None,
            None,
            Some("Beta::compute_value"),
            &analyzer,
        )
        .expect("Beta::compute_value");
        assert_eq!(pos_beta, (7, "    pub fn ".len() as u32));

        // struct Alpha vs impl Alpha must resolve cleanly to struct Alpha without ambiguity.
        let (pos_struct, _) = resolve_pos0(file, src, None, None, Some("Alpha"), &analyzer)
            .expect("struct Alpha beats impl Alpha");
        assert_eq!(pos_struct, (0, "pub struct ".len() as u32));
    }

    #[test]
    fn resolve_pos0_skips_comments_nested_blocks_raw_strings_and_python_triple_quotes() {
        let analyzer = TreeSitterAstAnalyzer;
        let rs_file = Path::new("noise.rs");
        let rs_src = "\
//! Doc comment mentioning target_sym
/* outer /* nested target_sym */ still inside comment target_sym */
const RAW: &str = r#\"target_sym inside raw string\"#;
const MSG: &str = \"target_sym in string\"; // target_sym in line comment
fn use_lt<'a>(s: &'a str) {
    let ch = 'a';
    let _ = (s, ch, \"target_sym\"); target_sym();
}
";
        let (pos_call, _) =
            resolve_pos0(rs_file, rs_src, None, None, Some("target_sym"), &analyzer)
                .expect("locate real call skipping comments and strings");
        assert_eq!(
            pos_call,
            (6, "    let _ = (s, ch, \"target_sym\"); ".len() as u32)
        );

        let (pos_on_line, _) = resolve_pos0(
            rs_file,
            rs_src,
            Some(7),
            None,
            Some("target_sym"),
            &analyzer,
        )
        .expect("line lookup skips string literal on same line");
        assert_eq!(
            pos_on_line,
            (6, "    let _ = (s, ch, \"target_sym\"); ".len() as u32)
        );

        // Lifetime `'a` and char literal `'a'` must not break subsequent string/code scanning.
        let (pos_lt, _) = resolve_pos0(rs_file, rs_src, None, None, Some("use_lt"), &analyzer)
            .expect("locate use_lt");
        assert_eq!(pos_lt, (4, "fn ".len() as u32));

        let py_file = Path::new("noise.py");
        let py_src = "\
# target_py in hash comment
\"\"\"
target_py inside triple double quotes
\"\"\"
'''target_py inside triple single quotes'''
label = 'target_py'
def caller():
    return target_py()
";
        let (pos_py, _) = resolve_pos0(py_file, py_src, None, None, Some("target_py"), &analyzer)
            .expect("locate python call skipping comments and triple quotes");
        assert_eq!(pos_py, (7, "    return ".len() as u32));
    }

    #[test]
    fn resolve_pos0_single_line_aligns_identifier_skipping_keywords_and_using_outline() {
        let ts_analyzer = TreeSitterAstAnalyzer;
        let noop = NoopAstAnalyzer;

        let rs_file = Path::new("handlers.rs");
        let rs_src = "\
pub async fn handle_req(req: i32) -> i32 {
    req
}
pub(crate) unsafe extern \"C\" fn ffi_entry() {}
";
        for analyzer in [&ts_analyzer as &dyn AstAnalyzer, &noop as &dyn AstAnalyzer] {
            let (pos1, sym1) =
                resolve_pos0(rs_file, rs_src, Some(1), None, None, analyzer).expect("line 1 align");
            assert_eq!(pos1, (0, "pub async fn ".len() as u32));
            assert_eq!(sym1.as_deref(), Some("handle_req"));

            let (pos4, sym4) =
                resolve_pos0(rs_file, rs_src, Some(4), None, None, analyzer).expect("line 4 align");
            assert_eq!(pos4, (3, "pub(crate) unsafe extern \"C\" fn ".len() as u32));
            assert_eq!(sym4.as_deref(), Some("ffi_entry"));
        }

        let ts_file = Path::new("api.ts");
        let ts_src = "export default async function fetchUser(id: string) { return id; }\n";
        let (pos_ts, sym_ts) = resolve_pos0(ts_file, ts_src, Some(1), None, None, &ts_analyzer)
            .expect("ts line align");
        assert_eq!(pos_ts, (0, "export default async function ".len() as u32));
        assert_eq!(sym_ts.as_deref(), Some("fetchUser"));

        let py_file = Path::new("worker.py");
        let py_src = "async def process_batch(items):\n    return items\n";
        let (pos_py, sym_py) = resolve_pos0(py_file, py_src, Some(1), None, None, &ts_analyzer)
            .expect("py line align");
        assert_eq!(pos_py, (0, "async def ".len() as u32));
        assert_eq!(sym_py.as_deref(), Some("process_batch"));

        let go_file = Path::new("srv.go");
        let go_src = "package main\nfunc (s *Server) Handle() {}\n";
        let (pos_go, sym_go) = resolve_pos0(go_file, go_src, Some(2), None, None, &noop)
            .expect("go line align without AST");
        assert_eq!(pos_go, (1, "func (s *Server) ".len() as u32));
        assert_eq!(sym_go.as_deref(), Some("Handle"));
    }

    #[test]
    fn resolve_pos0_handles_attributes_multiline_signatures_and_avoids_type_annotations() {
        let analyzer = TreeSitterAstAnalyzer;
        let file = Path::new("attrs.rs");
        let src = "\
#[inline]
#[cfg(feature = \"handle_req\")]
pub async fn
    handle_req(
        x: handle_req,
    ) -> handle_req {
    let _ = x;
}
fn foo(x: foo) -> foo { x }
";
        let (pos_multi, _) = resolve_pos0(file, src, None, None, Some("handle_req"), &analyzer)
            .expect("locate handle_req across attributes and multiline signature");
        assert_eq!(pos_multi, (3, "    ".len() as u32));

        let (pos_foo, _) = resolve_pos0(file, src, None, None, Some("foo"), &analyzer)
            .expect("locate fn foo avoiding type annotations");
        assert_eq!(pos_foo, (8, "fn ".len() as u32));
    }

    #[test]
    fn ambiguity_error_qualifies_all_colliding_trait_impl_methods() {
        let analyzer = TreeSitterAstAnalyzer;
        let file = Path::new("traits.rs");
        let src = "\
trait TraitA { fn run(&self); }
trait TraitB { fn run(&self); }
struct Beta;
impl TraitA for Beta { fn run(&self) {} }
impl TraitB for Beta { fn run(&self) {} }
";
        let err = resolve_pos0(file, src, None, None, Some("Beta::run"), &analyzer)
            .expect_err("colliding trait impl methods on same type must be ambiguous");
        assert!(
            err.contains("TraitA for Beta::run") && err.contains("TraitB for Beta::run"),
            "both colliding trait impls should keep trait qualification:\n{err}"
        );
    }
}
