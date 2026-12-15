//! API signature skeleton rendering (`signatures` mode) for `quick_outline`.

use agyrs_core::lang::FileLang;
use agyrs_core::lex::{
    collapse_compact_ws, lang_has_angle_generics, lang_uses_char_single_quote,
    match_char_literal_byte,
};

use super::budget_pack::format_symbol_line;
use super::docs::{extract_leading_doc_lines, extract_python_docstring};
use super::fields::format_compact_fields_preview;
use super::filter::FlatSymbol;

const MAX_SIGNATURE_LINES: usize = 24;
const MAX_COMPACT_SIG_CHARS: usize = 120;

fn is_single_line_signature(lang: Option<FileLang>, sym_kind: &str) -> bool {
    match lang {
        Some(
            FileLang::Markdown
            | FileLang::Csv
            | FileLang::Tsv
            | FileLang::Diff
            | FileLang::Makefile
            | FileLang::Dockerfile
            | FileLang::Xml
            | FileLang::Batch
            | FileLang::Toml
            | FileLang::Yaml,
        ) => true,
        Some(FileLang::Sql) => sym_kind == "table",
        Some(FileLang::PowerShell) => sym_kind == "key",
        Some(FileLang::Vue | FileLang::Svelte | FileLang::Astro) => matches!(
            sym_kind,
            "frontmatter" | "template" | "script" | "style" | "tag" | "section" | "block"
        ),
        Some(FileLang::Html) => matches!(
            sym_kind,
            "tag" | "template" | "script" | "style" | "section" | "block"
        ),
        _ => false,
    }
}

fn advance_in_quote(bytes: &[u8], i: usize, quote: &mut Option<u8>) -> Option<usize> {
    let q = (*quote)?;
    let b = bytes[i];
    if b == b'\\' {
        return Some(i + 2);
    }
    if b == q {
        *quote = None;
    }
    Some(i + 1)
}

#[derive(Clone, Copy)]
struct BraceScanOpts {
    lang: Option<FileLang>,
    single_quote_is_string: bool,
    angle_generics: bool,
    allow_inline_type_brace: bool,
    is_type_alias: bool,
    rust_use_tree: bool,
}

#[derive(Default)]
struct LineScanState {
    paren_depth: usize,
    bracket_depth: usize,
    brace_depth: usize,
    angle_depth: usize,
    type_brace_depth: usize,
    in_block_comment: bool,
    last_non_ws: Option<u8>,
    last_was_fat_arrow: bool,
    last_word: String,
}

impl LineScanState {
    fn is_top_level(&self) -> bool {
        self.paren_depth == 0
            && self.bracket_depth == 0
            && self.angle_depth == 0
            && self.type_brace_depth == 0
    }

    fn record_punct(&mut self, b: u8, fat_arrow: bool) {
        if self.is_top_level() {
            self.last_non_ws = Some(b);
            self.last_was_fat_arrow = fat_arrow;
            self.last_word.clear();
        }
    }

    fn is_inline_type_brace(&self, opts: BraceScanOpts) -> bool {
        if opts.lang == Some(FileLang::Go) {
            return opts.allow_inline_type_brace
                && (self.last_word == "struct" || self.last_word == "interface");
        }
        if matches!(
            opts.lang,
            Some(
                FileLang::TypeScript
                    | FileLang::Tsx
                    | FileLang::JavaScript
                    | FileLang::Vue
                    | FileLang::Svelte
                    | FileLang::Astro
                    | FileLang::Html
            )
        ) {
            if opts.is_type_alias {
                return self.last_was_fat_arrow || matches!(self.last_non_ws, Some(b'|' | b'&'));
            }
            return opts.allow_inline_type_brace
                && (matches!(self.last_non_ws, Some(b':' | b'|' | b'&'))
                    || self.last_word == "is");
        }
        false
    }

    fn scan_for_brace_or_semi(&mut self, line: &str, opts: BraceScanOpts) -> Option<(u8, usize)> {
        let bytes = line.as_bytes();
        let mut i = 0usize;
        let mut quote: Option<u8> = None;

        while i < bytes.len() {
            if self.in_block_comment {
                if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    self.in_block_comment = false;
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
            if let Some(next_i) = advance_in_quote(bytes, i, &mut quote) {
                i = next_i;
                continue;
            }
            let b = bytes[i];
            if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
                break;
            }
            if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                self.in_block_comment = true;
                i += 2;
                continue;
            }
            if b == b'"' || b == b'`' || (opts.single_quote_is_string && b == b'\'') {
                quote = Some(b);
                self.record_punct(b, false);
                i += 1;
                continue;
            }
            if !opts.single_quote_is_string && b == b'\'' {
                i = match_char_literal_byte(line, i).unwrap_or(i + 1);
                continue;
            }
            if self.type_brace_depth > 0 {
                if b == b'{' {
                    self.type_brace_depth += 1;
                } else if b == b'}' {
                    self.type_brace_depth -= 1;
                    if self.type_brace_depth == 0 {
                        self.record_punct(b'}', false);
                    }
                }
                i += 1;
                continue;
            }

            match b {
                b'(' => {
                    self.paren_depth += 1;
                    self.last_non_ws = Some(b);
                    self.last_was_fat_arrow = false;
                    self.last_word.clear();
                }
                b')' => {
                    self.paren_depth = self.paren_depth.saturating_sub(1);
                    self.record_punct(b, false);
                }
                b'[' => {
                    self.bracket_depth += 1;
                    self.last_non_ws = Some(b);
                    self.last_was_fat_arrow = false;
                    self.last_word.clear();
                }
                b']' => {
                    self.bracket_depth = self.bracket_depth.saturating_sub(1);
                    self.record_punct(b, false);
                }
                b'<' if opts.angle_generics => {
                    let next = bytes.get(i + 1).copied();
                    let prev = i.checked_sub(1).and_then(|p| bytes.get(p).copied());
                    let is_op = matches!(next, Some(b'=' | b'-' | b'<'))
                        || (prev.is_some_and(|p| p.is_ascii_whitespace())
                            && next.is_some_and(|n| n.is_ascii_whitespace()));
                    if !is_op {
                        self.angle_depth += 1;
                    }
                    self.last_non_ws = Some(b);
                    self.last_was_fat_arrow = false;
                    self.last_word.clear();
                }
                b'>' => {
                    let prev = i.checked_sub(1).and_then(|p| bytes.get(p).copied());
                    let is_fat_arrow = prev == Some(b'=');
                    if opts.angle_generics
                        && self.angle_depth > 0
                        && !matches!(prev, Some(b'-' | b'='))
                    {
                        self.angle_depth -= 1;
                    }
                    self.record_punct(b, is_fat_arrow);
                }
                b'{' if self.is_top_level() => {
                    if opts.rust_use_tree || self.is_inline_type_brace(opts) {
                        self.type_brace_depth = 1;
                        self.last_non_ws = Some(b);
                        self.last_was_fat_arrow = false;
                        self.last_word.clear();
                    } else {
                        return Some((b'{', i));
                    }
                }
                b';' if self.is_top_level() => return Some((b';', i)),
                _ if b.is_ascii_alphanumeric() || b == b'_' => {
                    let start = i;
                    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_')
                    {
                        i += 1;
                    }
                    if self.is_top_level() {
                        self.last_word.clear();
                        self.last_word.push_str(&line[start..i]);
                        self.last_non_ws = Some(bytes[i - 1]);
                        self.last_was_fat_arrow = false;
                    }
                    continue;
                }
                _ if !b.is_ascii_whitespace() => self.record_punct(b, false),
                _ => {}
            }
            i += 1;
        }
        None
    }

    fn scan_hash_line(&mut self, line: &str, stop_at_colon: bool) -> Option<usize> {
        let bytes = line.as_bytes();
        let mut i = 0usize;
        let mut quote: Option<u8> = None;

        while i < bytes.len() {
            if let Some(next_i) = advance_in_quote(bytes, i, &mut quote) {
                i = next_i;
                continue;
            }
            let b = bytes[i];
            if b == b'#' {
                break;
            }
            if b == b'"' || b == b'\'' {
                quote = Some(b);
                i += 1;
                continue;
            }
            match b {
                b'(' => self.paren_depth += 1,
                b')' => self.paren_depth = self.paren_depth.saturating_sub(1),
                b'[' => self.bracket_depth += 1,
                b']' => self.bracket_depth = self.bracket_depth.saturating_sub(1),
                b'{' => self.brace_depth += 1,
                b'}' => self.brace_depth = self.brace_depth.saturating_sub(1),
                b':' if stop_at_colon
                    && self.paren_depth == 0
                    && self.bracket_depth == 0
                    && self.brace_depth == 0 =>
                {
                    return Some(i);
                }
                _ => {}
            }
            i += 1;
        }
        None
    }
}

fn mark_sig_truncated(sig_lines: &mut [String]) {
    if let Some(last) = sig_lines.last_mut()
        && !last.trim_end().ends_with("...")
    {
        last.push_str(" ...");
    }
}

fn extract_signature_lines(
    lines: &[&str],
    sym: &FlatSymbol,
    lang: Option<FileLang>,
) -> (Vec<String>, usize) {
    if lines.is_empty() || sym.start_line == 0 {
        return (Vec::new(), 0);
    }
    let start_line = sym
        .decl_line
        .max(sym.start_line)
        .min(sym.end_line.max(sym.start_line))
        .min(lines.len());
    let s_idx = start_line - 1;
    let e_idx = sym.end_line.clamp(start_line, lines.len()) - 1;
    let limit_idx = e_idx.min(s_idx + MAX_SIGNATURE_LINES - 1);

    if is_single_line_signature(lang, sym.kind.as_str()) {
        return (vec![lines[s_idx].trim_end().to_string()], s_idx);
    }

    if lang == Some(FileLang::Json) {
        let head = lines[s_idx].trim_end();
        if e_idx > s_idx {
            let summary = if head.ends_with('{') {
                format!("{head} ... }}")
            } else if head.ends_with('[') {
                format!("{head} ... ]")
            } else if !head.ends_with("...") {
                format!("{head} ...")
            } else {
                head.to_string()
            };
            return (vec![summary], s_idx);
        }
        return (vec![head.to_string()], s_idx);
    }

    let mut sig_lines = Vec::new();
    let mut state = LineScanState::default();

    if matches!(lang, Some(FileLang::Python | FileLang::GdScript)) {
        if matches!(sym.kind.as_str(), "const" | "var") {
            let mut out_lines = vec![lines[s_idx].trim_end().to_string()];
            if e_idx > s_idx {
                mark_sig_truncated(&mut out_lines);
            }
            return (out_lines, s_idx);
        }
        let mut seen_non_decorator = false;
        let mut in_decorator = false;
        for (i, &line) in lines.iter().enumerate().take(limit_idx + 1).skip(s_idx) {
            if !seen_non_decorator {
                let trimmed = line.trim_start();
                if in_decorator {
                    state.scan_hash_line(line, false);
                    sig_lines.push(line.trim_end().to_string());
                    if state.paren_depth == 0 && state.bracket_depth == 0 && state.brace_depth == 0
                    {
                        in_decorator = false;
                    }
                    continue;
                }
                if trimmed.starts_with('@') {
                    state.scan_hash_line(line, false);
                    sig_lines.push(line.trim_end().to_string());
                    if state.paren_depth > 0 || state.bracket_depth > 0 || state.brace_depth > 0 {
                        in_decorator = true;
                    }
                    continue;
                }
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
            }
            seen_non_decorator = true;
            if let Some(colon_pos) = state.scan_hash_line(line, true) {
                sig_lines.push(line[..=colon_pos].trim_end().to_string());
                return (sig_lines, i);
            }
            sig_lines.push(line.trim_end().to_string());
        }
        if limit_idx < e_idx {
            mark_sig_truncated(&mut sig_lines);
        }
        return (sig_lines, limit_idx);
    }

    if lang == Some(FileLang::Ruby) {
        for (i, &line) in lines.iter().enumerate().take(limit_idx + 1).skip(s_idx) {
            state.scan_hash_line(line, false);
            sig_lines.push(line.trim_end().to_string());
            if state.paren_depth == 0 && state.bracket_depth == 0 {
                return (sig_lines, i);
            }
        }
        if limit_idx < e_idx {
            mark_sig_truncated(&mut sig_lines);
        }
        return (sig_lines, limit_idx);
    }

    let scan_opts = BraceScanOpts {
        lang,
        single_quote_is_string: !lang_uses_char_single_quote(lang),
        angle_generics: lang_has_angle_generics(lang)
            || (lang == Some(FileLang::Html)
                && matches!(
                    sym.kind.as_str(),
                    "function" | "method" | "class" | "interface" | "type" | "const" | "var"
                )),
        allow_inline_type_brace: matches!(
            sym.kind.as_str(),
            "function" | "method" | "fn" | "const" | "var"
        ),
        is_type_alias: sym.kind == "type",
        rust_use_tree: lang == Some(FileLang::Rust) && sym.kind == "reexport",
    };

    for (i, &line) in lines.iter().enumerate().take(limit_idx + 1).skip(s_idx) {
        if let Some((delim, pos)) = state.scan_for_brace_or_semi(line, scan_opts) {
            let cut = if delim == b'{' {
                line[..pos].trim_end()
            } else {
                line[..=pos].trim_end()
            };
            if !cut.is_empty() {
                sig_lines.push(cut.to_string());
            } else if sig_lines.is_empty() {
                sig_lines.push(line.trim_end().to_string());
            }
            return (sig_lines, i);
        }
        sig_lines.push(line.trim_end().to_string());
    }

    if limit_idx < e_idx {
        mark_sig_truncated(&mut sig_lines);
    }
    (sig_lines, limit_idx)
}

fn dedent_and_prefix(raw_lines: &[String], indent: &str) -> Vec<String> {
    let min_ws = raw_lines
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.bytes().take_while(|&b| b == b' ' || b == b'\t').count())
        .min()
        .unwrap_or(0);

    raw_lines
        .iter()
        .filter_map(|l| {
            let trimmed_end = l.trim_end();
            if trimmed_end.is_empty() {
                return None;
            }
            let ws = trimmed_end
                .bytes()
                .take_while(|&b| b == b' ' || b == b'\t')
                .count();
            Some(format!("{indent}{}", &trimmed_end[min_ws.min(ws)..]))
        })
        .collect()
}

fn is_redundant_container_sig(sym: &FlatSymbol, sig_lines: &[String]) -> bool {
    if !matches!(
        sym.kind.as_str(),
        "impl"
            | "struct"
            | "class"
            | "interface"
            | "trait"
            | "enum"
            | "union"
            | "mod"
            | "namespace"
            | "module"
            | "record"
    ) {
        return false;
    }
    let collapsed = collapse_compact_ws(&sig_lines.join(" "));
    collapsed.trim().trim_end_matches(':').trim() == format!("{} {}", sym.kind, sym.name)
}

pub(crate) fn format_signature_item(
    lines: &[&str],
    sym: &FlatSymbol,
    lang: Option<FileLang>,
    include_fields: bool,
) -> String {
    let header = format_symbol_line(sym);
    let doc_anchor = sym
        .decl_line
        .max(sym.start_line)
        .min(sym.end_line.max(sym.start_line));
    let mut doc_above = extract_leading_doc_lines(lines, doc_anchor, lang);
    if doc_above.is_empty() && doc_anchor != sym.start_line {
        doc_above = extract_leading_doc_lines(lines, sym.start_line, lang);
    }
    let (mut sig_lines, last_sig_idx) = extract_signature_lines(lines, sym, lang);
    let fields_preview = format_compact_fields_preview(&sym.fields);

    if include_fields && let Some(ref preview) = fields_preview {
        if let Some(last) = sig_lines.last_mut() {
            last.push(' ');
            last.push_str(preview);
        } else {
            sig_lines.push(preview.clone());
        }
    } else if !include_fields
        && fields_preview.is_some()
        && sym.kind == "type"
        && let Some(last) = sig_lines.last_mut()
        && last.trim_end().ends_with('=')
    {
        last.push_str(" { ... }");
    }

    let has_preview = include_fields && fields_preview.is_some();
    let skip_sig = !has_preview && is_redundant_container_sig(sym, &sig_lines);

    let mut detail_lines: Vec<String> = Vec::with_capacity(doc_above.len() + sig_lines.len() + 2);
    detail_lines.extend(doc_above);
    if !skip_sig {
        detail_lines.extend(sig_lines);
    }

    if lang == Some(FileLang::Python)
        && matches!(sym.kind.as_str(), "function" | "method" | "class")
        && !lines.is_empty()
    {
        let end_idx = sym.end_line.clamp(sym.start_line, lines.len()) - 1;
        for py_doc in extract_python_docstring(lines, last_sig_idx, end_idx) {
            detail_lines.push(py_doc.trim_end().to_string());
        }
    }

    let detail_indent = "  ".repeat(sym.depth + 1);
    let formatted_details = dedent_and_prefix(&detail_lines, &detail_indent);
    if formatted_details.is_empty() {
        header
    } else {
        format!("{header}\n{}", formatted_details.join("\n"))
    }
}

pub(crate) fn format_compact_signature_item(
    lines: &[&str],
    sym: &FlatSymbol,
    lang: Option<FileLang>,
) -> String {
    let header = format_symbol_line(sym);
    let (sig_lines, _) = extract_signature_lines(lines, sym, lang);
    let mut collapsed = collapse_compact_ws(&sig_lines.join(" "));
    if collapsed.is_empty() {
        return header;
    }
    if sym.kind == "type" && collapsed.ends_with('=') {
        collapsed.push_str(" { ... }");
    }
    let sig_display = if collapsed.chars().count() > MAX_COMPACT_SIG_CHARS {
        let cut = agyrs_core::budget::slice_safe_chars(&collapsed, MAX_COMPACT_SIG_CHARS - 3)
            .trim_end_matches('.');
        format!("{cut}...")
    } else {
        collapsed
    };
    if sig_display.trim().trim_end_matches(':').trim() == format!("{} {}", sym.kind, sym.name) {
        return header;
    }
    let detail_indent = "  ".repeat(sym.depth + 1);
    format!("{header}\n{detail_indent}{sig_display}")
}
