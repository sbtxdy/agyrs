//! Word-boundary helpers and `AstAnalyzer`-backed `enclosing` annotation.

use super::{AstCaches, LineNoise};
use crate::parse::types::{
    DefinitionPreview, DefinitionRead, EnclosingTag, OutputMode, SearchLine, SearchQuery,
    SearchQueryType, TextCost, TextSearchResult, measure_cost,
};
use crate::pattern::SpanRegex;
use crate::render::format::{format_annotated_line, line_prefix, symbol_label};
use agyrs_core::lang::{FileLang, detect_file_lang};
use agyrs_core::{AstAnalyzer, OutlineSymbol};
use rayon::prelude::*;
use std::path::Path;

#[derive(Debug, Clone)]
pub struct IndexedOutlineSymbol {
    pub name: String,
    pub owner: Option<String>,
    pub qualified_name: String,
    pub bare_name: String,
    pub exported: bool,
    pub inline_test: bool,
    pub kind: String,
    pub start_line: usize,
    pub end_line: usize,
    pub depth: usize,
    pub decl_line: usize,
}

/// Normalize path separators and ignore generic arguments, including nested paths inside them.
pub(crate) fn normalized_symbol_path(raw: &str) -> String {
    let name = raw.trim().trim_start_matches("::");
    if let Some((receiver, method)) = name.strip_prefix('(').and_then(|s| s.split_once(')'))
        && !method.trim().is_empty()
    {
        // Go: `(s *Server[K, V]) Serve`.
        let ty = receiver.split('[').next().unwrap_or(receiver);
        if let Some(ty) = ty.split_whitespace().next_back() {
            return format!("{}::{}", ty.trim_start_matches(['*', '&']), method.trim());
        }
    }
    if !name.contains(['<', '.']) && !name.contains(" ::") && !name.contains(":: ") {
        return name.to_owned();
    }
    let mut path = String::with_capacity(name.len());
    let mut depth = 0;
    for ch in name.chars() {
        match ch {
            '<' => {
                // The separator before Rust turbofish arguments belongs to the
                // generics, otherwise Type::<T>::method becomes Type::::method.
                if depth == 0 && path.ends_with("::") {
                    path.truncate(path.len() - 2);
                }
                depth += 1;
            }
            '>' if depth > 0 => depth -= 1,
            _ if depth > 0 => {}
            '.' => path.push_str("::"),
            _ => path.push(ch),
        }
    }
    if depth != 0 || path.trim().is_empty() {
        return name.to_owned();
    }
    if path.contains(" ::") || path.contains(":: ") {
        return path
            .split("::")
            .map(str::trim)
            .collect::<Vec<_>>()
            .join("::");
    }
    path.truncate(path.trim_end().len());
    path
}

fn has_ident_boundary(text: &str, start: usize, end: usize) -> bool {
    let is_ident = |ch: char| ch.is_alphanumeric() || ch == '_' || ch == '$';
    let before_ok = text[..start]
        .chars()
        .next_back()
        .is_none_or(|c| !is_ident(c));
    let after_ok = text[end..].chars().next().is_none_or(|c| !is_ident(c));
    before_ok && after_ok
}

fn contains_whole_token(haystack: &str, needle: &str, case_sensitive: bool) -> bool {
    if needle.is_empty() || haystack.len() < needle.len() {
        return false;
    }
    if case_sensitive {
        if haystack == needle {
            return true;
        }
        let mut offset = 0;
        while let Some(pos) = haystack[offset..].find(needle) {
            let start = offset + pos;
            let end = start + needle.len();
            if has_ident_boundary(haystack, start, end) {
                return true;
            }
            let step = haystack[start..].chars().next().map_or(1, char::len_utf8);
            offset = start + step;
        }
        false
    } else if haystack.is_ascii() && needle.is_ascii() {
        if haystack.eq_ignore_ascii_case(needle) {
            return true;
        }
        let hay_bytes = haystack.as_bytes();
        let needle_bytes = needle.as_bytes();
        for start in 0..=hay_bytes.len() - needle_bytes.len() {
            let end = start + needle_bytes.len();
            if hay_bytes[start..end].eq_ignore_ascii_case(needle_bytes)
                && has_ident_boundary(haystack, start, end)
            {
                return true;
            }
        }
        false
    } else {
        let hay_lo = haystack.to_lowercase();
        let needle_lo = needle.to_lowercase();
        contains_whole_token(&hay_lo, &needle_lo, true)
    }
}

pub(crate) fn matches_qualified_path(path: &str, suffix: &str) -> bool {
    path.strip_suffix(suffix)
        .is_some_and(|rest| rest.is_empty() || rest.ends_with("::"))
}

fn matches_symbol_token(symbol: &IndexedOutlineSymbol, token: &str, case_sensitive: bool) -> bool {
    if token.is_empty() {
        return false;
    }
    if token.contains("::") || token.contains('.') {
        let path = normalized_symbol_path(token.trim_end_matches(['(', ')', ';', ',']));
        if path.contains("::")
            && path.split("::").all(|part| {
                !part.is_empty()
                    && part
                        .chars()
                        .all(|c| c.is_alphanumeric() || matches!(c, '_' | '$' | '#'))
            })
        {
            return if case_sensitive {
                matches_qualified_path(&symbol.qualified_name, &path)
            } else {
                matches_qualified_path(&symbol.qualified_name.to_lowercase(), &path.to_lowercase())
            };
        }
    }
    contains_whole_token(token, &symbol.name, case_sensitive)
        || (symbol.bare_name != symbol.name
            && contains_whole_token(token, &symbol.bare_name, case_sensitive))
}

// Tree-sitter emits the property as a top-level export. Restore its receiver
// from the declaration, without treating arbitrary exported functions as CJS.
fn commonjs_owner(line: &str, name: &str) -> Option<&'static str> {
    line.split(';').find_map(|statement| {
        let (lhs, rhs) = statement.split_once('=')?;
        if rhs.starts_with(['=', '>']) {
            return None;
        }
        let lhs = lhs.trim();
        let (owner, lhs) = if let Some(module) = lhs.strip_prefix("module") {
            (
                "module::exports",
                module.trim_start().strip_prefix('.')?.trim_start(),
            )
        } else {
            ("exports", lhs)
        };
        let property = lhs.strip_prefix("exports")?.trim_start();
        let member = if let Some(key) = property.strip_prefix('.') {
            key.trim()
        } else {
            let key = property.strip_prefix('[')?.strip_suffix(']')?.trim();
            key.strip_prefix('\'')
                .and_then(|key| key.strip_suffix('\''))
                .or_else(|| key.strip_prefix('"')?.strip_suffix('"'))?
        };
        (member == name).then_some(owner)
    })
}

fn flatten_symbols(
    symbols: &[OutlineSymbol],
    parent: Option<usize>,
    script_lines: &[&str],
    out: &mut Vec<IndexedOutlineSymbol>,
) {
    for sym in symbols {
        let parent_symbol = parent.map(|idx| &out[idx]);
        let name = normalized_symbol_path(&sym.name);
        // Rust trait implementations are displayed as `Trait for Type`. Their methods
        // belong to Type, including when it is generic or itself module-qualified.
        let name = if sym.kind == "impl" {
            let ty = name
                .rsplit_once(" for ")
                .map_or(name.as_str(), |(_, ty)| ty);
            ty.split_whitespace()
                .next_back()
                .unwrap_or(ty)
                .trim_start_matches(['&', '*'])
        } else {
            name.as_str()
        };
        let prefix = parent_symbol
            .map(|symbol| symbol.qualified_name.as_str())
            .or_else(|| {
                if !sym.exported {
                    return None;
                }
                let line = script_lines.get(sym.decl_line_or_start().checked_sub(1)?)?;
                commonjs_owner(line, name)
            });
        let qualified_name = match prefix {
            Some(owner) => format!("{owner}::{name}"),
            None => name.to_owned(),
        };
        let mut parts = qualified_name.rsplit("::");
        let bare_name = parts.next().unwrap_or(name).trim().to_owned();
        let owner = parts.next().map(|segment| segment.trim().to_owned());
        let index = out.len();
        out.push(IndexedOutlineSymbol {
            name: sym.name.clone(),
            owner,
            qualified_name,
            bare_name,
            exported: sym.exported,
            inline_test: sym.inline_test || parent_symbol.is_some_and(|parent| parent.inline_test),
            kind: sym.kind.clone(),
            start_line: sym.start_line,
            end_line: sym.end_line,
            depth: parent_symbol.map_or(0, |parent| parent.depth + 1),
            decl_line: sym.decl_line_or_start(),
        });
        if !sym.children.is_empty() {
            flatten_symbols(&sym.children, Some(index), script_lines, out);
        }
    }
}

fn compare_narrowest(a: &IndexedOutlineSymbol, b: &IndexedOutlineSymbol) -> std::cmp::Ordering {
    a.end_line
        .saturating_sub(a.start_line)
        .cmp(&b.end_line.saturating_sub(b.start_line))
        .then_with(|| b.depth.cmp(&a.depth))
        .then_with(|| b.start_line.cmp(&a.start_line))
}

pub(super) fn classify_matched_line<'a>(
    line: &mut SearchLine,
    symbols: &'a [IndexedOutlineSymbol],
    query: &SearchQuery,
    line_regex: Option<&SpanRegex>,
    noise: &LineNoise,
) -> Option<&'a IndexedOutlineSymbol> {
    let first_token: &str = match query.query_type {
        SearchQueryType::Text => &query.pattern,
        _ => match (line.match_start, line.match_end) {
            (Some(s), Some(e))
                if e > s
                    && e <= line.text.len()
                    && line.text.is_char_boundary(s)
                    && line.text.is_char_boundary(e) =>
            {
                &line.text[s..e]
            }
            _ => "",
        },
    };

    let line_num = line.line_number;
    let mut best_enclosing: Option<&IndexedOutlineSymbol> = None;
    let mut best_def: Option<&IndexedOutlineSymbol> = None;
    let mut has_decl_on_line = false;

    for entry in symbols {
        if entry.start_line <= line_num && line_num <= entry.end_line {
            if best_enclosing.is_none_or(|cur| compare_narrowest(entry, cur).is_lt()) {
                best_enclosing = Some(entry);
            }
            if entry.decl_line == line_num {
                has_decl_on_line = true;
                if matches_symbol_token(entry, first_token, query.case_sensitive)
                    && best_def.is_none_or(|cur| compare_narrowest(entry, cur).is_lt())
                {
                    best_def = Some(entry);
                }
            }
        }
    }

    // Check additional matches on a declaration line in case an earlier match precedes the declared name.
    if best_def.is_none() && has_decl_on_line {
        let mut extra_tokens: Vec<&str> = Vec::new();
        if query.query_type == SearchQueryType::Regex
            && let Some(re) = line_regex
        {
            extra_tokens.extend(
                re.spans(&line.text)
                    .skip(1)
                    .filter(|&(s, e)| !noise.covers(s, e))
                    .map(|(s, e)| &line.text[s..e]),
            );
        } else if !line.extra_match_spans.is_empty() {
            for &(s, e) in &line.extra_match_spans {
                if e > s
                    && e <= line.text.len()
                    && line.text.is_char_boundary(s)
                    && line.text.is_char_boundary(e)
                {
                    extra_tokens.push(&line.text[s..e]);
                }
            }
        }
        if !extra_tokens.is_empty() {
            for entry in symbols {
                if entry.start_line <= line_num
                    && line_num <= entry.end_line
                    && entry.decl_line == line_num
                    && extra_tokens
                        .iter()
                        .any(|tok| matches_symbol_token(entry, tok, query.case_sensitive))
                    && best_def.is_none_or(|cur| compare_narrowest(entry, cur).is_lt())
                {
                    best_def = Some(entry);
                }
            }
        }
    }

    // Content annotations are presentation only. Counts still group by full identity.
    let annotation_name = |name: &str| {
        if query.output_mode == OutputMode::Content {
            symbol_label(name, 80)
        } else {
            name.to_owned()
        }
    };
    if let Some(def_sym) = best_def {
        line.annotation = Some(EnclosingTag::Def {
            kind: def_sym.kind.clone(),
            name: annotation_name(&def_sym.name),
            start_line: def_sym.start_line,
            end_line: def_sym.end_line,
            signature: None,
        });
        return Some(def_sym);
    }

    if let Some(inner) = best_enclosing {
        line.annotation = Some(EnclosingTag::RefIn {
            kind: inner.kind.clone(),
            name: annotation_name(&inner.name),
            start_line: inner.start_line,
            end_line: inner.end_line,
        });
    } else {
        line.annotation = Some(EnclosingTag::TopRef);
    }
    None
}

pub(crate) fn flatten_outline_symbols(
    raw_symbols: &[OutlineSymbol],
    path: &Path,
    source: &str,
) -> Vec<IndexedOutlineSymbol> {
    let script_lines = if matches!(
        detect_file_lang(path),
        Some(FileLang::JavaScript | FileLang::TypeScript | FileLang::Tsx)
    ) && source.contains("exports")
    {
        source.lines().collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let mut flat = Vec::new();
    flatten_symbols(raw_symbols, None, &script_lines, &mut flat);
    flat
}

pub(crate) fn extract_indexed_symbols_from_source(
    abs_path: &Path,
    source: &str,
    analyzer: &dyn AstAnalyzer,
) -> Vec<IndexedOutlineSymbol> {
    let raw_symbols = analyzer.extract_symbols_from_str(abs_path, source);
    flatten_outline_symbols(&raw_symbols, abs_path, source)
}

pub(crate) fn build_query_line_regex(query: &SearchQuery, include_text: bool) -> Option<SpanRegex> {
    if query.multiline || (query.query_type != SearchQueryType::Regex && !include_text) {
        return None;
    }
    SpanRegex::compile(query).ok()
}

pub fn annotate_enclosing_matches(
    query: &SearchQuery,
    res: &mut TextSearchResult,
    analyzer: &dyn AstAnalyzer,
    caches: &AstCaches,
) -> (usize, usize) {
    let line_regex = build_query_line_regex(query, false);
    res.files
        .par_iter_mut()
        .map(|fm| {
            if agyrs_core::lang::missing_grammar(analyzer, &fm.abs_path).is_some() {
                return (0, 0);
            }
            let entry = caches.entry(&fm.abs_path, query.encoding);
            let loaded_symbols = entry.symbols(&fm.abs_path, query.encoding, analyzer);
            if loaded_symbols.is_none() && analyzer.is_supported_path(&fm.abs_path) {
                return (0, 0);
            }
            let symbols = loaded_symbols.as_deref().unwrap_or(&[]);
            let (mut defs, mut refs) = (0usize, 0usize);
            let noise = LineNoise::default();
            for line in &mut fm.lines {
                if !line.is_match {
                    continue;
                }
                if classify_matched_line(line, symbols, query, line_regex.as_ref(), &noise)
                    .is_some()
                {
                    defs += 1;
                } else {
                    refs += 1;
                }
            }
            (defs, refs)
        })
        .reduce(|| (0, 0), |(d1, r1), (d2, r2)| (d1 + d2, r1 + r2))
}

const SHORT_DEFINITION_LINES: usize = 16;
const SHORT_DEFINITION_BYTES: usize = 512;

/// Definition bodies and edit revisions use the exact decoded snapshot seeded by
/// the scan. Collect bodies in one forward pass per file.
pub(crate) fn attach_definition_previews(
    query: &SearchQuery,
    result: &mut TextSearchResult,
    caches: &AstCaches,
    header: &str,
    budget: TextCost,
) {
    let mut used = measure_cost(header);
    for file in &mut result.files {
        used += TextCost::line(&file.file);
        let mut defs: Vec<_> = file
            .lines
            .iter_mut()
            .filter_map(|line| {
                let Some(EnclosingTag::Def {
                    start_line,
                    end_line,
                    ..
                }) = line.annotation.as_ref()
                else {
                    return None;
                };
                // One-line declarations are already visible. Never turn a
                // routine label lookup into a request for a long body.
                if !query.definition_body
                    && (end_line <= start_line || end_line - start_line >= SHORT_DEFINITION_LINES)
                {
                    return None;
                }
                Some((*start_line, *end_line, line))
            })
            .collect();
        if defs.is_empty() {
            continue;
        }
        let entry = caches.entry(&file.abs_path, query.encoding);
        if !query.definition_body {
            entry.mark_forwarders(
                &file.abs_path,
                defs.iter_mut().map(|(_, _, line)| &mut **line),
            );
        }
        defs.sort_by_key(|(start, end, line)| (*start, *end, line.line_number));
        let snapshot = entry.source.get().and_then(Option::as_ref);
        let read_encoding = snapshot
            .and_then(|source| source.version)
            .map_or(query.encoding, |version| {
                version.bom.effective(query.encoding)
            });
        let source = snapshot
            .map(|snapshot| snapshot.text.as_ref())
            .filter(|s| used.fits(budget.chars, budget.bytes) && !s.contains('\u{fffd}'))
            .map(agyrs_core::encoding::normalize_crlf_cow);
        let rev = source.as_deref().map(agyrs_core::rev::content_rev);
        if !query.definition_body && rev.as_ref() != Some(&file.source_rev) {
            continue;
        }
        let mut lines = source.as_deref().unwrap_or_default().split('\n');
        let mut position = 1;
        // External subtrees display their paths relative to [Base: ...].
        let path = if result.external_base.is_some() {
            agyrs_core::paths::to_posix_path(&file.abs_path.to_string_lossy())
        } else {
            file.file.clone()
        };
        let mut prev_def_span: Option<(usize, usize)> = None;
        for (start, end, line) in defs {
            if prev_def_span == Some((start, end)) {
                line.definition = None;
                continue;
            }
            prev_def_span = Some((start, end));
            let mut body = None;
            if let Some(rev) = &rev
                && end >= start
                && end - start < budget.bytes.saturating_sub(used.bytes)
                && end - start < budget.chars.saturating_sub(used.chars)
            {
                if start > position {
                    let _ = lines.nth(start - position - 1);
                    position = start;
                }
                let mut chunk = format!("[rev:{rev}]");
                let mut cost = used + TextCost::line(&line_prefix(line)) + measure_cost(&chunk);
                let byte_limit = if query.definition_body {
                    budget.bytes
                } else {
                    budget.bytes.min(cost.bytes + SHORT_DEFINITION_BYTES + 1)
                };
                let mut rows = lines.clone();
                let mut complete = true;
                for _ in start..=end {
                    let Some(row) = rows.next() else {
                        complete = false;
                        break;
                    };
                    if cost.bytes + row.len() + 1 > byte_limit {
                        complete = false;
                        break;
                    }
                    cost += TextCost::line(row);
                    if cost.chars > budget.chars {
                        complete = false;
                        break;
                    }
                    chunk.push('\n');
                    chunk.push_str(row);
                }
                if complete {
                    used = cost;
                    body = Some(chunk);
                }
            }
            if !query.definition_body {
                line.definition = body.map(|text| Box::new(DefinitionPreview::Short(text)));
                continue;
            }
            let fallback = body.is_none();
            let read = DefinitionRead {
                encoding: read_encoding,
                slices: vec![serde_json::json!({
                    "path":path, "start_line":start, "end_line":end
                })],
            };
            line.definition = Some(Box::new(DefinitionPreview::Requested { body, read }));
            if fallback {
                used += TextCost::line(&format_annotated_line(line, query.max_line_chars));
            }
        }
    }
}
