//! Constructor and inheritance caller matching (`Type::new`, `Self::new`, `super(...)`).

use super::callers::{
    CallerMatchKind, CallerTarget, has_ident_boundary_before, is_ident_char, is_valid_ident_chars,
    overlaps_noise,
};
use agyrs_core::OutlineSymbol;
use agyrs_core::lang::{DepLangFamily, FileLang};
use regex::Regex;
use std::collections::HashMap;
use std::sync::OnceLock;

struct SecondaryCtorRegexes {
    rust_self_new: Regex,
    js_super: Regex,
    py_super_init: Regex,
}

fn secondary_ctor_regexes() -> &'static SecondaryCtorRegexes {
    static REGEXES: OnceLock<SecondaryCtorRegexes> = OnceLock::new();
    REGEXES.get_or_init(|| SecondaryCtorRegexes {
        rust_self_new: Regex::new(r"\bSelf\s*::\s*new(?:\s*::\s*<[^()\n]*?>)?\s*\(")
            .expect("valid regex"),
        js_super: Regex::new(r"\bsuper\s*\(").expect("valid regex"),
        py_super_init: Regex::new(r"\bsuper\s*\([^)\n]*\)\s*\.\s*__init__\s*\(")
            .expect("valid regex"),
    })
}

pub(super) struct SecondaryScanInput<'a> {
    pub raw_content: &'a str,
    pub lines: &'a [&'a str],
    pub file_lang: Option<FileLang>,
    pub noise_by_line: &'a HashMap<usize, Vec<(usize, usize)>>,
}

pub(super) fn is_js_ts_lang(lang: Option<FileLang>) -> bool {
    lang.and_then(FileLang::dep_family) == Some(DepLangFamily::JsTs)
}

pub(super) fn extract_type_ident(raw: &str) -> Option<String> {
    let target = raw
        .trim()
        .rsplit_once(" for ")
        .map_or(raw.trim(), |(_, ty)| ty.trim());
    let without_generics = target.split('<').next().unwrap_or(target).trim();
    let last_seg = without_generics
        .rsplit("::")
        .next()
        .unwrap_or(without_generics);
    let last_seg = last_seg.rsplit('.').next().unwrap_or(last_seg);
    let last_seg = last_seg.split_whitespace().next_back().unwrap_or(last_seg);
    let cleaned = last_seg.trim_matches(|c: char| !is_ident_char(c));
    if cleaned.chars().count() < 2 || !is_valid_ident_chars(cleaned) {
        return None;
    }
    if matches!(
        cleaned.to_ascii_lowercase().as_str(),
        "default" | "self" | "super" | "crate" | "test" | "tests"
    ) {
        return None;
    }
    Some(cleaned.to_string())
}

fn extract_owner_type_name(qualified_name: &str, bare_name: &str) -> Option<String> {
    let owner_raw = qualified_name
        .trim()
        .strip_suffix(bare_name)
        .and_then(|prefix| {
            prefix
                .strip_suffix("::")
                .or_else(|| prefix.strip_suffix('.'))
        })?
        .trim();
    if owner_raw.is_empty() {
        return None;
    }
    extract_type_ident(owner_raw)
}

pub(crate) fn classify_constructor_target(
    qualified_name: &str,
    bare_name: &str,
    lang: Option<FileLang>,
) -> Option<(String, String, CallerMatchKind)> {
    match bare_name.to_ascii_lowercase().as_str() {
        "new" if matches!(lang, Some(FileLang::Rust)) => {
            let type_name = extract_owner_type_name(qualified_name, bare_name)?;
            Some((
                format!("rust_new::{type_name}"),
                format!("{type_name}::new"),
                CallerMatchKind::RustNew { type_name },
            ))
        }
        "__init__" if matches!(lang, Some(FileLang::Python)) => {
            let class_name = extract_owner_type_name(qualified_name, bare_name)?;
            Some((
                format!("py_init::{class_name}"),
                format!("{class_name}.__init__ (via {class_name}(...))"),
                CallerMatchKind::PythonInit { class_name },
            ))
        }
        "constructor" if is_js_ts_lang(lang) => {
            let class_name = extract_owner_type_name(qualified_name, bare_name)?;
            Some((
                format!("ctor::{class_name}"),
                format!("{class_name}.constructor (via new {class_name}(...))"),
                CallerMatchKind::NewConstructor { class_name },
            ))
        }
        _ => None,
    }
}

pub(super) fn target_regex_pattern(target: &CallerTarget) -> String {
    match &target.match_kind {
        CallerMatchKind::BareIdent | CallerMatchKind::Call { .. } => {
            format!(r"\b{}\b", regex::escape(&target.bare_name))
        }
        CallerMatchKind::RustNew { type_name } => format!(
            r"\b{}(?:\s*::\s*<[^()\n]*?>)?\s*::\s*new(?:\s*::\s*<[^()\n]*?>)?\s*\(",
            regex::escape(type_name)
        ),
        CallerMatchKind::PythonInit { class_name } => {
            format!(
                r"\b{}(?:\s*\(|\s*\.\s*__init__\s*\()",
                regex::escape(class_name)
            )
        }
        CallerMatchKind::NewConstructor { class_name } => format!(
            r"\bnew\s+(?:[A-Za-z_][A-Za-z0-9_]*\s*\.\s*)*{}(?:\s*<[^()\n]*?>)?\s*\(",
            regex::escape(class_name)
        ),
    }
}

pub(super) fn is_target_lang_compatible(
    match_kind: &CallerMatchKind,
    file_lang: Option<FileLang>,
) -> bool {
    match match_kind {
        CallerMatchKind::BareIdent | CallerMatchKind::Call { .. } => true,
        CallerMatchKind::RustNew { .. } => matches!(file_lang, Some(FileLang::Rust)),
        CallerMatchKind::PythonInit { .. } => matches!(file_lang, Some(FileLang::Python)),
        CallerMatchKind::NewConstructor { .. } => is_js_ts_lang(file_lang),
    }
}

fn secondary_ctor_eligible(
    kind: &CallerMatchKind,
    raw_content: &str,
    file_lang: Option<FileLang>,
) -> bool {
    let (owner, kw) = match kind {
        CallerMatchKind::RustNew { type_name } => (type_name.as_str(), "Self"),
        CallerMatchKind::NewConstructor { class_name }
        | CallerMatchKind::PythonInit { class_name } => (class_name.as_str(), "super"),
        CallerMatchKind::BareIdent | CallerMatchKind::Call { .. } => return false,
    };
    is_target_lang_compatible(kind, file_lang)
        && raw_content.contains(owner)
        && raw_content.contains(kw)
}

pub(super) fn file_may_have_secondary_ctor_caller(
    raw_content: &str,
    file_lang: Option<FileLang>,
    targets: &[CallerTarget],
    special_targets: &[(usize, Regex)],
) -> bool {
    special_targets
        .iter()
        .any(|&(idx, _)| secondary_ctor_eligible(&targets[idx].match_kind, raw_content, file_lang))
}

pub(super) fn scan_secondary_ctor_callers(
    input: &SecondaryScanInput<'_>,
    targets: &[CallerTarget],
    special_targets: &[(usize, Regex)],
    file_symbols: &[OutlineSymbol],
    mut on_hit: impl FnMut(usize, usize, &str),
) {
    let regexes = secondary_ctor_regexes();
    let mut impl_syms = Vec::new();
    let mut class_syms = Vec::new();
    if input.file_lang == Some(FileLang::Rust) {
        collect_symbols_by_kind(file_symbols, "impl", &mut impl_syms);
    } else {
        collect_symbols_by_kind(file_symbols, "class", &mut class_syms);
    }

    for &(target_idx, _) in special_targets {
        let target = &targets[target_idx];
        if !secondary_ctor_eligible(&target.match_kind, input.raw_content, input.file_lang) {
            continue;
        }
        match &target.match_kind {
            CallerMatchKind::RustNew { type_name } => {
                for sym in &impl_syms {
                    if extract_type_ident(&sym.name).as_deref() != Some(type_name.as_str()) {
                        continue;
                    }
                    scan_span_for_regex(
                        input,
                        sym,
                        &regexes.rust_self_new,
                        target_idx,
                        &mut on_hit,
                    );
                }
            }
            CallerMatchKind::NewConstructor { class_name } => {
                for sym in &class_syms {
                    let header =
                        join_header_until(input.lines, sym.start_line.max(1), sym.end_line, '{');
                    if js_header_extends_class(&header, class_name) {
                        scan_span_for_regex(input, sym, &regexes.js_super, target_idx, &mut on_hit);
                    }
                }
            }
            CallerMatchKind::PythonInit { class_name } => {
                for sym in &class_syms {
                    let header =
                        join_header_until(input.lines, sym.start_line.max(1), sym.end_line, ':');
                    if python_header_inherits_class(&header, class_name) {
                        scan_span_for_regex(
                            input,
                            sym,
                            &regexes.py_super_init,
                            target_idx,
                            &mut on_hit,
                        );
                    }
                }
            }
            CallerMatchKind::BareIdent | CallerMatchKind::Call { .. } => {}
        }
    }
}

fn scan_span_for_regex(
    input: &SecondaryScanInput<'_>,
    sym: &OutlineSymbol,
    re: &Regex,
    target_idx: usize,
    on_hit: &mut impl FnMut(usize, usize, &str),
) {
    let start_ln = sym.start_line.max(1);
    let end_ln = sym.end_line.min(input.lines.len());
    for line_num in start_ln..=end_ln {
        let line = input.lines[line_num - 1];
        let line_noise = input.noise_by_line.get(&line_num);
        if re
            .find_iter(line)
            .any(|m| !overlaps_noise(line_noise, m.start(), m.end()))
        {
            on_hit(target_idx, line_num, line);
        }
    }
}

fn collect_symbols_by_kind<'a>(
    syms: &'a [OutlineSymbol],
    kind: &str,
    out: &mut Vec<&'a OutlineSymbol>,
) {
    for sym in syms {
        if sym.kind == kind {
            out.push(sym);
        }
        if !sym.children.is_empty() {
            collect_symbols_by_kind(&sym.children, kind, out);
        }
    }
}

fn join_header_until(lines: &[&str], start_line: usize, end_line: usize, stop_ch: char) -> String {
    let start_idx = start_line.saturating_sub(1);
    let max_idx = end_line.min(lines.len()).min(start_line.saturating_add(5));
    let mut header = String::new();
    let mut paren_depth = 0usize;
    for &line in lines.get(start_idx..max_idx).unwrap_or(&[]) {
        if !header.is_empty() {
            header.push(' ');
        }
        for ch in line.chars() {
            match ch {
                '(' => paren_depth += 1,
                ')' => paren_depth = paren_depth.saturating_sub(1),
                c if c == stop_ch && paren_depth == 0 => return header,
                _ => {}
            }
            header.push(ch);
        }
    }
    header
}

fn js_header_extends_class(header: &str, class_name: &str) -> bool {
    let mut search = header;
    while let Some(pos) = search.find("extends") {
        let before_ok = has_ident_boundary_before(&search[..pos]);
        let rest = &search[pos + "extends".len()..];
        let after_ok = rest.chars().next().is_some_and(char::is_whitespace);
        if before_ok && after_ok {
            let trimmed = rest.trim_start();
            let ident_end = trimmed
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'$'))
                .count();
            let base = &trimmed[..ident_end];
            if base.rsplit('.').next() == Some(class_name) {
                return true;
            }
        }
        search = rest;
    }
    false
}

fn python_header_inherits_class(header: &str, class_name: &str) -> bool {
    let Some(open) = header.find('(') else {
        return false;
    };
    let Some(close) = header[open + 1..].rfind(')') else {
        return false;
    };
    let bases = &header[open + 1..open + 1 + close];
    let mut depth = 0usize;
    let mut seg_start = 0usize;
    for (idx, ch) in bases.char_indices() {
        match ch {
            '[' | '(' => depth += 1,
            ']' | ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                if python_base_matches(&bases[seg_start..idx], class_name) {
                    return true;
                }
                seg_start = idx + 1;
            }
            _ => {}
        }
    }
    python_base_matches(&bases[seg_start..], class_name)
}

fn python_base_matches(raw_base: &str, class_name: &str) -> bool {
    let trimmed = raw_base.trim();
    if trimmed.contains('=') {
        return false;
    }
    let without_generic = trimmed.split('[').next().unwrap_or(trimmed).trim();
    without_generic.rsplit('.').next().map(str::trim) == Some(class_name)
}
