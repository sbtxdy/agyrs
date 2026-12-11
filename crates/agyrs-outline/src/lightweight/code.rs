//! Lightweight scanners for GDScript, Kotlin, and Swift.

use agyrs_core::OutlineSymbol;
use regex::Regex;
use std::sync::OnceLock;

use crate::ts::extract::{MAX_CONTAINER_DEPTH, leaf_symbol};

// ---------- GDScript ----------

#[derive(Clone, Copy)]
struct GdLineInfo {
    starts_in_triple: bool,
    open_brace: usize,
    close_brace: usize,
    open_paren: usize,
    close_paren: usize,
    has_code: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GdRawKind {
    ClassName,
    Class,
    Func,
    Signal,
    Enum,
    Const,
}

struct GdRawItem {
    indent: usize,
    kind: GdRawKind,
    name: String,
    start_idx: usize,
}

fn indent_width(line: &str) -> usize {
    let mut cols = 0usize;
    for b in line.bytes() {
        match b {
            b' ' => cols += 1,
            b'\t' => cols += 4,
            _ => break,
        }
    }
    cols
}

fn strip_at_annotations(mut text: &str, allow_dotted: bool, require_ws_boundary: bool) -> &str {
    while text.starts_with('@') {
        let bytes = text.as_bytes();
        let mut idx = 1usize;
        while idx < bytes.len()
            && (bytes[idx].is_ascii_alphanumeric()
                || bytes[idx] == b'_'
                || (allow_dotted && matches!(bytes[idx], b'.' | b':')))
        {
            idx += 1;
        }
        if idx == 1 {
            break;
        }
        let after_name = idx;
        let mut ws = idx;
        while ws < bytes.len() && matches!(bytes[ws], b' ' | b'\t') {
            ws += 1;
        }
        if bytes.get(ws) == Some(&b'(') {
            idx = ws;
            let mut depth = 0usize;
            let mut quote: Option<u8> = None;
            while idx < bytes.len() {
                let b = bytes[idx];
                if let Some(q) = quote {
                    if b == b'\\' {
                        idx = (idx + 2).min(bytes.len());
                        continue;
                    }
                    if b == q {
                        quote = None;
                    }
                } else if b == b'"' || b == b'\'' {
                    quote = Some(b);
                } else if b == b'(' {
                    depth += 1;
                } else if b == b')' {
                    depth -= 1;
                    if depth == 0 {
                        idx += 1;
                        break;
                    }
                }
                idx += 1;
            }
        } else {
            idx = after_name;
        }
        if require_ws_boundary && idx < bytes.len() && !matches!(bytes[idx], b' ' | b'\t') {
            break;
        }
        while idx < bytes.len() && matches!(bytes[idx], b' ' | b'\t') {
            idx += 1;
        }
        text = &text[idx.min(text.len())..];
    }
    text
}

pub(super) fn skip_quoted_bytes(bytes: &[u8], start: usize) -> usize {
    let quote = bytes[start];
    let mut idx = start + 1;
    while idx < bytes.len() && bytes[idx] != quote {
        idx += if bytes[idx] == b'\\' { 2 } else { 1 };
    }
    (idx + 1).min(bytes.len())
}

fn scan_gd_lines(lines: &[&str]) -> Vec<GdLineInfo> {
    let mut info = Vec::with_capacity(lines.len());
    let mut active_triple: Option<&'static str> = None;

    for &line in lines {
        let starts_in_triple = active_triple.is_some();
        let mut open_brace = 0usize;
        let mut close_brace = 0usize;
        let mut open_paren = 0usize;
        let mut close_paren = 0usize;
        let mut has_code = starts_in_triple;
        let bytes = line.as_bytes();
        let mut j = 0usize;

        while j < bytes.len() {
            if let Some(triple) = active_triple {
                if bytes[j] == b'\\' {
                    j += 2;
                    continue;
                }
                if bytes[j..].starts_with(triple.as_bytes()) {
                    active_triple = None;
                    j += 3;
                    continue;
                }
                j += 1;
                continue;
            }
            let b = bytes[j];
            if b == b'#' {
                break;
            }
            if bytes[j..].starts_with(b"\"\"\"") {
                active_triple = Some("\"\"\"");
                has_code = true;
                j += 3;
                continue;
            }
            if bytes[j..].starts_with(b"'''") {
                active_triple = Some("'''");
                has_code = true;
                j += 3;
                continue;
            }
            if b == b'"' || b == b'\'' {
                has_code = true;
                j = skip_quoted_bytes(bytes, j);
                continue;
            }
            if !matches!(b, b' ' | b'\t') {
                has_code = true;
                match b {
                    b'{' => open_brace += 1,
                    b'}' => close_brace += 1,
                    b'(' => open_paren += 1,
                    b')' => close_paren += 1,
                    _ => {}
                }
            }
            j += 1;
        }
        info.push(GdLineInfo {
            starts_in_triple,
            open_brace,
            close_brace,
            open_paren,
            close_paren,
            has_code,
        });
    }
    info
}

fn gd_ident_prefix(s: &str) -> Option<&str> {
    let bytes = s.as_bytes();
    let first = *bytes.first()?;
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return None;
    }
    let end = bytes
        .iter()
        .take_while(|&&b| b.is_ascii_alphanumeric() || b == b'_')
        .count();
    Some(&s[..end])
}

fn advance_gd_paren_header(info: &[GdLineInfo], start_idx: usize) -> usize {
    let mut end_idx = start_idx;
    let mut paren_depth =
        info[start_idx].open_paren as isize - info[start_idx].close_paren as isize;
    let max_scan = lines_bound(info.len(), start_idx + 40);
    while paren_depth > 0 && end_idx < max_scan {
        end_idx += 1;
        paren_depth += info[end_idx].open_paren as isize - info[end_idx].close_paren as isize;
    }
    if paren_depth > 0 { start_idx } else { end_idx }
}

fn lines_bound(len: usize, cap: usize) -> usize {
    len.saturating_sub(1).min(cap)
}

fn resolve_gd_end_idx(lines: &[&str], info: &[GdLineInfo], item: &GdRawItem) -> usize {
    match item.kind {
        GdRawKind::ClassName | GdRawKind::Const => item.start_idx,
        GdRawKind::Signal => advance_gd_paren_header(info, item.start_idx),
        GdRawKind::Enum => {
            let mut end_idx = item.start_idx;
            let mut depth = 0isize;
            let mut seen_open = false;
            let max_scan = lines_bound(lines.len(), item.start_idx + 500);
            for (k, li) in info
                .iter()
                .enumerate()
                .take(max_scan + 1)
                .skip(item.start_idx)
            {
                if li.open_brace > 0 {
                    seen_open = true;
                }
                depth += li.open_brace as isize - li.close_brace as isize;
                if seen_open && depth <= 0 {
                    end_idx = k;
                    break;
                }
                if !seen_open && k > item.start_idx && li.has_code && li.open_brace == 0 {
                    break;
                }
            }
            if seen_open && depth > 0 {
                max_scan
            } else {
                end_idx
            }
        }
        GdRawKind::Class | GdRawKind::Func => {
            let header_end = advance_gd_paren_header(info, item.start_idx);
            let mut end_idx = lines.len().saturating_sub(1);
            for j in (header_end + 1)..lines.len() {
                if info[j].starts_in_triple {
                    continue;
                }
                let trimmed = lines[j].trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                if indent_width(lines[j]) <= item.indent {
                    end_idx = j - 1;
                    break;
                }
            }
            while end_idx > header_end {
                if info[end_idx].starts_in_triple {
                    break;
                }
                let trimmed = lines[end_idx].trim();
                if trimmed.is_empty()
                    || (trimmed.starts_with('#') && indent_width(lines[end_idx]) <= item.indent)
                {
                    end_idx -= 1;
                    continue;
                }
                break;
            }
            end_idx
        }
    }
}

fn strip_kw<'a>(s: &'a str, kw: &str) -> Option<&'a str> {
    let tail = s.strip_prefix(kw)?;
    if tail.starts_with([' ', '\t']) {
        Some(tail.trim_start_matches([' ', '\t']))
    } else {
        None
    }
}

pub(crate) fn extract_gdscript_symbols(lines: &[&str]) -> Vec<OutlineSymbol> {
    let info = scan_gd_lines(lines);
    let mut raw = Vec::new();

    for (i, &line) in lines.iter().enumerate() {
        if info[i].starts_in_triple {
            continue;
        }
        let after_indent = line.trim_start_matches([' ', '\t']);
        if after_indent.is_empty() || after_indent.starts_with('#') {
            continue;
        }
        let rest = strip_at_annotations(after_indent, false, false);
        if rest.is_empty() || rest.starts_with('#') {
            continue;
        }
        let indent = indent_width(line);

        const SIMPLE_KW_KINDS: &[(&str, GdRawKind)] = &[
            ("class_name", GdRawKind::ClassName),
            ("class", GdRawKind::Class),
            ("signal", GdRawKind::Signal),
            ("const", GdRawKind::Const),
        ];
        if let Some((kind, name)) = SIMPLE_KW_KINDS.iter().find_map(|&(kw, kind)| {
            let tail = strip_kw(rest, kw)?;
            Some((kind, gd_ident_prefix(tail)?))
        }) {
            raw.push(GdRawItem {
                indent,
                kind,
                name: name.to_string(),
                start_idx: i,
            });
            continue;
        }
        let fn_rest = strip_kw(rest, "static").unwrap_or(rest);
        if let Some(tail) = strip_kw(fn_rest, "func")
            && let Some(name) = gd_ident_prefix(tail)
            && tail[name.len()..].trim_start().starts_with('(')
        {
            raw.push(GdRawItem {
                indent,
                kind: GdRawKind::Func,
                name: name.to_string(),
                start_idx: i,
            });
            continue;
        }
        if let Some(tail) = rest.strip_prefix("enum")
            && (tail.is_empty() || matches!(tail.as_bytes()[0], b' ' | b'\t' | b'{'))
        {
            let trimmed = tail.trim_start();
            let name = gd_ident_prefix(trimmed).unwrap_or("<anonymous>");
            if name == "<anonymous>" && info[i].open_brace == 0 {
                let next_has_brace = info
                    .iter()
                    .skip(i + 1)
                    .find(|li| li.has_code)
                    .is_some_and(|li| li.open_brace > 0);
                if !next_has_brace {
                    continue;
                }
            }
            raw.push(GdRawItem {
                indent,
                kind: GdRawKind::Enum,
                name: name.to_string(),
                start_idx: i,
            });
        }
    }

    let mut symbols: Vec<OutlineSymbol> = Vec::new();
    let mut class_stack: Vec<(usize, usize, usize)> = Vec::new(); // (indent, end_line, sym_idx)

    for item in &raw {
        let start_line = item.start_idx + 1;
        let end_line = (resolve_gd_end_idx(lines, &info, item) + 1).max(start_line);

        while class_stack
            .last()
            .is_some_and(|&(c_indent, c_end, _)| c_end < start_line || c_indent >= item.indent)
        {
            class_stack.pop();
        }

        let in_class = !class_stack.is_empty();
        let kind = match item.kind {
            GdRawKind::ClassName => "class_name",
            GdRawKind::Class => "class",
            GdRawKind::Func => {
                if in_class || item.indent > 0 {
                    "method"
                } else {
                    "function"
                }
            }
            GdRawKind::Signal => "signal",
            GdRawKind::Enum => "enum",
            GdRawKind::Const => "const",
        };
        let sym = leaf_symbol(kind, item.name.clone(), (start_line, end_line), true);

        if let Some(&(_, _, parent_idx)) = class_stack.last() {
            symbols[parent_idx].children.push(sym);
        } else {
            symbols.push(sym);
            if item.kind == GdRawKind::Class {
                class_stack.push((item.indent, end_line, symbols.len() - 1));
            }
        }
    }

    symbols
}

// ---------- Kotlin / Swift ----------

fn kt_companion_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^(?:(?:public|private|protected|internal)\s+)*companion\s+object(?:\s+([A-Za-z_]\w*))?(?:\s*[:{]|$)",
        )
        .expect("valid kotlin companion regex")
    })
}

fn kt_type_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^(?:(?:public|private|protected|internal|abstract|final|open|sealed|data|value|inner|annotation|enum|expect|actual)\s+)*(class|(?:fun\s+)?interface|object|typealias)\s+([A-Za-z_]\w*)",
        )
        .expect("valid kotlin type regex")
    })
}

fn swift_type_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^(?:(?:public|private|fileprivate|internal|open|final|indirect|nonisolated)\s+)*(class|struct|enum|protocol|actor|extension|typealias)\s+([A-Za-z_]\w*(?:\.[A-Za-z_]\w*)*)",
        )
        .expect("valid swift type regex")
    })
}

fn kt_swift_fn_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(concat!(
            r"^(?:(?:public|private|protected|internal|fileprivate|open|static|class|final|abstract|override|inline|suspend|mutating|nonmutating|operator|infix|tailrec|external|expect|actual|async|nonisolated)\s+)*",
            r"(?:fun|func)\s+",
            r"(?:<(?:[^<>\n]|<(?:[^<>\n]|<[^<>\n]*>)*>)*>\s+)?",
            r"(?:(?:(?:[A-Za-z_]\w*(?:<(?:[^<>\n]|<(?:[^<>\n]|<[^<>\n]*>)*>)*>)?\??|\((?:[^()\n]|\([^()\n]*\))+\)\??)\s*\.\s*)+)?",
            r"([A-Za-z_]\w*)",
        ))
        .expect("valid kt/swift fn regex")
    })
}

fn swift_init_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^(?:(?:public|private|fileprivate|internal|open|required|convenience|override|nonisolated)\s+)*(init[?!]?)\s*(?:<[^>]*>\s*)?\(",
        )
        .expect("valid swift init regex")
    })
}

fn get_symbol_mut<'a>(
    roots: &'a mut [OutlineSymbol],
    path: &[usize],
) -> Option<&'a mut OutlineSymbol> {
    let (&first, rest) = path.split_first()?;
    let mut cur = roots.get_mut(first)?;
    for &idx in rest {
        cur = cur.children.get_mut(idx)?;
    }
    Some(cur)
}

#[derive(Default)]
pub(super) struct BraceLexState {
    block_comment_depth: usize,
    in_triple_quote: bool,
    triple_quote_delim: u8,
    raw_triple_quote: bool,
}

fn is_raw_quote_prefix(bytes: &[u8], quote_idx: usize) -> bool {
    quote_idx > 0
        && bytes[quote_idx - 1] == b'r'
        && (quote_idx == 1
            || !(bytes[quote_idx - 2].is_ascii_alphanumeric()
                || matches!(bytes[quote_idx - 2], b'_' | b'$')))
}

fn skip_raw_quoted_bytes(bytes: &[u8], start: usize) -> usize {
    let quote = bytes[start];
    let mut idx = start + 1;
    while idx < bytes.len() && bytes[idx] != quote {
        idx += 1;
    }
    (idx + 1).min(bytes.len())
}

fn scan_brace_line_ex(
    line: &str,
    state: &mut BraceLexState,
    allow_triple_single: bool,
) -> (usize, usize) {
    let mode = if allow_triple_single {
        QuoteMode::Dart
    } else {
        QuoteMode::KotlinSwift
    };
    let mut open = 0;
    let mut close = 0;
    for (_, byte) in state.code_bytes(line.as_bytes(), 0, mode) {
        match byte {
            b'{' => open += 1,
            b'}' => close += 1,
            _ => {}
        }
    }
    (open, close)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum QuoteMode {
    KotlinSwift,
    Dart,
    /// Getter and post-parameter lookahead use single-line Dart string rules.
    DartHeader,
}

impl BraceLexState {
    pub(super) fn code_bytes<'a>(
        &'a mut self,
        bytes: &'a [u8],
        mut i: usize,
        mode: QuoteMode,
    ) -> impl Iterator<Item = (usize, u8)> + 'a {
        std::iter::from_fn(move || {
            while i < bytes.len() {
                let b = bytes[i];
                let next = bytes.get(i + 1).copied();
                if self.block_comment_depth > 0 {
                    if b == b'/' && next == Some(b'*') {
                        self.block_comment_depth += 1;
                        i += 2;
                    } else if b == b'*' && next == Some(b'/') {
                        self.block_comment_depth -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                    continue;
                }
                if self.in_triple_quote {
                    let delim = if self.triple_quote_delim == b'\'' {
                        b"'''"
                    } else {
                        b"\"\"\""
                    };
                    if !self.raw_triple_quote && b == b'\\' {
                        i = (i + 2).min(bytes.len());
                    } else if bytes[i..].starts_with(delim) {
                        self.in_triple_quote = false;
                        self.triple_quote_delim = 0;
                        self.raw_triple_quote = false;
                        i += 3;
                    } else {
                        i += 1;
                    }
                    continue;
                }
                if b == b'/' && next == Some(b'/') {
                    i = bytes.len();
                    break;
                }
                if b == b'/' && next == Some(b'*') {
                    self.block_comment_depth += 1;
                    i += 2;
                    continue;
                }
                if mode != QuoteMode::DartHeader && bytes[i..].starts_with(b"\"\"\"") {
                    self.in_triple_quote = true;
                    self.triple_quote_delim = b'"';
                    self.raw_triple_quote =
                        mode == QuoteMode::Dart && is_raw_quote_prefix(bytes, i);
                    i += 3;
                    continue;
                }
                if mode == QuoteMode::Dart && bytes[i..].starts_with(b"'''") {
                    self.in_triple_quote = true;
                    self.triple_quote_delim = b'\'';
                    self.raw_triple_quote = is_raw_quote_prefix(bytes, i);
                    i += 3;
                    continue;
                }
                if b == b'"' || b == b'\'' {
                    i = if mode != QuoteMode::KotlinSwift && is_raw_quote_prefix(bytes, i) {
                        skip_raw_quoted_bytes(bytes, i)
                    } else {
                        skip_quoted_bytes(bytes, i)
                    };
                    continue;
                }
                i += 1;
                return Some((i - 1, b));
            }
            None
        })
    }
}

pub(super) struct BraceOutlineBuilder {
    symbols: Vec<OutlineSymbol>,
    state: BraceLexState,
    type_stack: Vec<(usize, Vec<usize>)>,
    current_fn_end: usize,
    allow_triple_single: bool,
}

impl BraceOutlineBuilder {
    pub(super) fn new(allow_triple_single: bool) -> Self {
        Self {
            symbols: Vec::new(),
            state: BraceLexState::default(),
            type_stack: Vec::new(),
            current_fn_end: 0,
            allow_triple_single,
        }
    }

    pub(super) fn next_decl_line<'a>(&mut self, line_no: usize, line: &'a str) -> Option<&'a str> {
        while self
            .type_stack
            .last()
            .is_some_and(|(end_line, _)| *end_line < line_no)
        {
            self.type_stack.pop();
        }
        let was_in_multiline = self.state.block_comment_depth > 0 || self.state.in_triple_quote;
        scan_brace_line_ex(line, &mut self.state, self.allow_triple_single);
        if was_in_multiline || line_no <= self.current_fn_end {
            return None;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with('*') {
            return None;
        }
        if indent_width(line) > 64 {
            return None;
        }
        let decl_text = strip_at_annotations(trimmed, true, true);
        if decl_text.is_empty() || decl_text.starts_with("//") || decl_text.starts_with('*') {
            return None;
        }
        Some(decl_text)
    }

    pub(super) fn in_type(&self) -> bool {
        !self.type_stack.is_empty()
    }

    pub(super) fn push_type(&mut self, sym: OutlineSymbol, open_scope: bool) {
        let start_line = sym.start_line;
        let end_line = sym.end_line;
        let new_path = if let Some((_, parent_path)) = self.type_stack.last()
            && let Some(parent) = get_symbol_mut(&mut self.symbols, parent_path)
        {
            parent.children.push(sym);
            let mut child_path = parent_path.clone();
            child_path.push(parent.children.len() - 1);
            child_path
        } else {
            self.symbols.push(sym);
            vec![self.symbols.len() - 1]
        };
        if open_scope && end_line > start_line && self.type_stack.len() < MAX_CONTAINER_DEPTH {
            self.type_stack.push((end_line, new_path));
        }
    }

    pub(super) fn push_callable(&mut self, sym: OutlineSymbol) {
        let start_line = sym.start_line;
        let end_line = sym.end_line;
        if let Some((_, parent_path)) = self.type_stack.last()
            && let Some(parent) = get_symbol_mut(&mut self.symbols, parent_path)
        {
            parent.children.push(sym);
        } else {
            self.symbols.push(sym);
        }
        if end_line > start_line {
            self.current_fn_end = self.current_fn_end.max(end_line);
        }
    }

    pub(super) fn finish(self) -> Vec<OutlineSymbol> {
        self.symbols
    }
}

fn find_brace_end(lines: &[&str], start_idx: usize) -> usize {
    find_brace_end_ex(lines, start_idx, false)
}

pub(super) fn find_brace_end_ex(
    lines: &[&str],
    start_idx: usize,
    allow_triple_single: bool,
) -> usize {
    let mut state = BraceLexState::default();
    let mut depth = 0isize;
    let mut seen_open = false;
    let mut last_code_line = start_idx + 1;
    let header_limit = (start_idx + 12).min(lines.len());

    for (idx, &line) in lines.iter().enumerate().skip(start_idx) {
        if !seen_open && idx > start_idx {
            let trimmed = strip_at_annotations(line.trim(), true, true);
            if kt_companion_re().is_match(trimmed)
                || kt_type_re().is_match(trimmed)
                || swift_type_re().is_match(trimmed)
                || kt_swift_fn_re().is_match(trimmed)
                || swift_init_re().is_match(trimmed)
            {
                return last_code_line;
            }
        }
        let (open, close) = scan_brace_line_ex(line, &mut state, allow_triple_single);
        if open > 0 {
            seen_open = true;
        }
        depth += open as isize - close as isize;
        if seen_open && depth <= 0 {
            return idx + 1;
        }
        if !seen_open && depth < 0 {
            return last_code_line;
        }
        if !seen_open && idx >= header_limit {
            return start_idx + 1;
        }
        let trimmed_line = line.trim();
        if !seen_open && idx > start_idx && trimmed_line.ends_with(';') {
            return idx + 1;
        }
        if !trimmed_line.is_empty() && !trimmed_line.starts_with("//") {
            last_code_line = idx + 1;
        }
    }
    if seen_open {
        lines.len()
    } else {
        start_idx + 1
    }
}

fn is_kt_swift_public(trimmed: &str) -> bool {
    !trimmed
        .split_whitespace()
        .take(5)
        .any(|w| matches!(w, "private" | "protected" | "internal" | "fileprivate"))
}

pub(crate) fn extract_kotlin_swift_symbols(lines: &[&str], is_kotlin: bool) -> Vec<OutlineSymbol> {
    let mut builder = BraceOutlineBuilder::new(false);

    for (i, &line) in lines.iter().enumerate() {
        let line_no = i + 1;
        let Some(decl_text) = builder.next_decl_line(line_no, line) else {
            continue;
        };

        let type_match = if is_kotlin {
            kt_companion_re()
                .captures(decl_text)
                .map(|c| {
                    let name = c
                        .get(1)
                        .map(|m| m.as_str().to_string())
                        .unwrap_or_else(|| "companion".to_string());
                    ("object", name)
                })
                .or_else(|| {
                    kt_type_re().captures(decl_text).map(|c| {
                        let raw_k = c.get(1).map(|m| m.as_str().trim()).unwrap_or("");
                        let is_enum = raw_k == "class"
                            && decl_text
                                .split_whitespace()
                                .take_while(|&w| w != "class")
                                .any(|w| w == "enum");
                        let kind = if is_enum {
                            "enum"
                        } else if raw_k.ends_with("interface") {
                            "interface"
                        } else if raw_k == "typealias" {
                            "type"
                        } else {
                            raw_k
                        };
                        (kind, c[2].to_string())
                    })
                })
        } else {
            swift_type_re().captures(decl_text).and_then(|c| {
                let raw_k = c.get(1).map(|m| m.as_str().trim()).unwrap_or("");
                let name = &c[2];
                if raw_k == "class" && matches!(name, "func" | "var" | "let") {
                    return None;
                }
                let kind = if raw_k == "typealias" { "type" } else { raw_k };
                Some((kind, name.to_string()))
            })
        };

        if let Some((kind, name)) = type_match {
            let end_line = if kind == "type" {
                line_no
            } else {
                find_brace_end(lines, i)
            };
            let exported = is_kt_swift_public(decl_text);
            builder.push_type(leaf_symbol(kind, name, (line_no, end_line), exported), true);
            continue;
        }

        let fn_name = kt_swift_fn_re()
            .captures(decl_text)
            .map(|c| c[1].to_string())
            .or_else(|| {
                (!is_kotlin)
                    .then(|| {
                        swift_init_re()
                            .captures(decl_text)
                            .map(|c| c[1].to_string())
                    })
                    .flatten()
            });

        if let Some(name) = fn_name {
            let end_line = find_brace_end(lines, i);
            let kind = if builder.in_type() {
                "method"
            } else {
                "function"
            };
            let exported = is_kt_swift_public(decl_text);
            builder.push_callable(leaf_symbol(kind, name, (line_no, end_line), exported));
        }
    }

    builder.finish()
}
