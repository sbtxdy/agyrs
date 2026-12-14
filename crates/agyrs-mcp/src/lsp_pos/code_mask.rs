use agyrs_core::lang::{FileLang, detect_file_lang};
use agyrs_core::lex::{lang_uses_char_single_quote, match_char_literal_byte};
use std::path::Path;

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn is_word_at(bytes: &[u8], start: usize, end: usize) -> bool {
    (start == 0 || !is_ident_byte(bytes[start - 1]))
        && (end == bytes.len() || !is_ident_byte(bytes[end]))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LexState {
    Code,
    BlockComment { depth: usize },
    Quote { delim: u8, multiline: bool },
    TripleQuote { delim: u8 },
    Backtick { is_template: bool },
    RustRawString { hashes: usize },
    JsRegex { in_class: bool },
}

fn is_closing_tag(rest: &[u8]) -> bool {
    let Some(end) = rest.iter().position(|byte| *byte == b'>') else {
        return false;
    };
    rest[1..end].trim_ascii_end().iter().all(|byte| {
        byte.is_ascii_alphanumeric()
            || matches!(byte, b'_' | b'-' | b':' | b'.' | b'$')
            || !byte.is_ascii()
    })
}

fn is_js_regex_prefix_keyword(word: &[u8]) -> bool {
    matches!(
        word,
        b"return"
            | b"case"
            | b"throw"
            | b"in"
            | b"of"
            | b"typeof"
            | b"void"
            | b"delete"
            | b"new"
            | b"await"
            | b"yield"
            | b"else"
            | b"do"
            | b"default"
    )
}

fn match_rust_raw_string_start(bytes: &[u8], i: usize) -> Option<(usize, usize)> {
    if i > 0 && is_ident_byte(bytes[i - 1]) {
        return None;
    }
    let r_pos = match bytes[i] {
        b'r' => i,
        b'b' | b'c' if bytes.get(i + 1) == Some(&b'r') => i + 1,
        _ => return None,
    };
    let mut hashes = 0usize;
    while bytes.get(r_pos + 1 + hashes) == Some(&b'#') {
        hashes += 1;
    }
    (bytes.get(r_pos + 1 + hashes) == Some(&b'"')).then_some((r_pos + 1 + hashes + 1 - i, hashes))
}

fn match_python_string_prefix(bytes: &[u8], i: usize) -> Option<usize> {
    if i > 0 && is_ident_byte(bytes[i - 1]) {
        return None;
    }
    let mut len = 0usize;
    while len < 2
        && bytes
            .get(i + len)
            .is_some_and(|b| matches!(b.to_ascii_lowercase(), b'r' | b'u' | b'b' | b'f'))
    {
        len += 1;
    }
    (len > 0 && matches!(bytes.get(i + len), Some(b'"' | b'\''))).then_some(len)
}

/// Replaces comment and string-literal bytes with ASCII spaces across `lines[..limit]`,
/// preserving exact UTF-8 byte offsets for every code token on every line.
pub(super) fn mask_non_code_lines(file: &Path, lines: &[&str], limit: usize) -> Vec<String> {
    use FileLang as L;
    let lang = detect_file_lang(file);
    if lang == Some(L::PowerShell) {
        use agyrs_core::AstAnalyzer;
        let source = lines.join("\n");
        let mut masked: Vec<_> = lines
            .iter()
            .take(limit)
            .map(|line| line.to_string())
            .collect();
        for span in agyrs_outline::TreeSitterAstAnalyzer.extract_noise_spans(file, &source) {
            if let Some(line) = masked.get_mut(span.line - 1) {
                line.replace_range(
                    span.start_byte..span.end_byte,
                    &" ".repeat(span.end_byte - span.start_byte),
                );
            }
        }
        return masked;
    }
    let hash_only = matches!(
        lang,
        Some(
            L::Python
                | L::Bash
                | L::Ruby
                | L::Yaml
                | L::Toml
                | L::GdScript
                | L::Makefile
                | L::Dockerfile
        )
    );
    let slash_comments = !hash_only && lang != Some(L::Sql);
    let nested_block = matches!(lang, Some(L::Rust | L::Kotlin | L::Swift));
    let hash_comments = hash_only || lang == Some(L::Php);
    let sql_dash = lang == Some(L::Sql);
    let triple_double = matches!(lang, Some(L::Python | L::Java | L::Kotlin | L::Swift));
    let backtick_tpl = matches!(
        lang,
        Some(L::TypeScript | L::Tsx | L::JavaScript | L::Vue | L::Svelte | L::Astro)
    );
    let js_regex = backtick_tpl;
    let backtick_raw = matches!(lang, Some(L::Go | L::Php)) || hash_only;
    let char_single = lang_uses_char_single_quote(lang);

    let count = limit.min(lines.len());
    let mut masked = Vec::with_capacity(count);
    let mut state = LexState::Code;
    let mut tpl_braces: Vec<usize> = Vec::new();
    let mut can_start_regex = true;
    let mut after_dot = false;

    for &line in &lines[..count] {
        if masked.is_empty()
            && let Some(rest) = line.strip_prefix("#!")
            && !(lang == Some(L::Rust) && rest.trim_start().starts_with('['))
        {
            // A shebang must not contribute identifiers or change lexer state.
            masked.push(" ".repeat(line.len()));
            continue;
        }
        let bytes = line.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0usize;
        let mut line_cont = false;

        while i < bytes.len() {
            let rest = &bytes[i..];
            let masked_step = match state {
                LexState::BlockComment { depth } if nested_block && rest.starts_with(b"/*") => {
                    state = LexState::BlockComment { depth: depth + 1 };
                    Some(2)
                }
                LexState::BlockComment { depth } if rest.starts_with(b"*/") => {
                    state = if depth <= 1 {
                        LexState::Code
                    } else {
                        LexState::BlockComment { depth: depth - 1 }
                    };
                    Some(2)
                }
                LexState::RustRawString { hashes }
                    if bytes[i] == b'"'
                        && rest.len() > hashes
                        && rest[1..=hashes].iter().all(|&b| b == b'#') =>
                {
                    state = LexState::Code;
                    Some(1 + hashes)
                }
                LexState::TripleQuote { .. } if bytes[i] == b'\\' && rest.len() > 1 => Some(2),
                LexState::TripleQuote { delim }
                    if rest.len() >= 3 && rest[..3] == [delim, delim, delim] =>
                {
                    state = LexState::Code;
                    Some(3)
                }
                LexState::Quote { .. } if bytes[i] == b'\\' => {
                    if rest.len() > 1 {
                        Some(2)
                    } else {
                        line_cont = true;
                        Some(1)
                    }
                }
                LexState::Quote { delim, .. } if bytes[i] == delim => {
                    state = LexState::Code;
                    can_start_regex = false;
                    after_dot = false;
                    Some(1)
                }
                LexState::Backtick { is_template: true } if bytes[i] == b'\\' && rest.len() > 1 => {
                    Some(2)
                }
                LexState::Backtick { is_template: true } if rest.starts_with(b"${") => {
                    tpl_braces.push(0);
                    state = LexState::Code;
                    can_start_regex = true;
                    after_dot = false;
                    Some(2)
                }
                LexState::Backtick { .. } if bytes[i] == b'`' => {
                    state = LexState::Code;
                    can_start_regex = false;
                    after_dot = false;
                    Some(1)
                }
                LexState::JsRegex { .. } if bytes[i] == b'\\' && rest.len() > 1 => Some(2),
                LexState::JsRegex { in_class: false } if bytes[i] == b'[' => {
                    state = LexState::JsRegex { in_class: true };
                    Some(1)
                }
                LexState::JsRegex { in_class: true } if bytes[i] == b']' => {
                    state = LexState::JsRegex { in_class: false };
                    Some(1)
                }
                LexState::JsRegex { in_class: false } if bytes[i] == b'/' => {
                    let mut step = 1usize;
                    while i + step < bytes.len() && bytes[i + step].is_ascii_alphabetic() {
                        step += 1;
                    }
                    state = LexState::Code;
                    can_start_regex = false;
                    after_dot = false;
                    Some(step)
                }
                LexState::Code => None,
                _ => Some(1),
            };
            if let Some(step) = masked_step {
                out.resize(out.len() + step, b' ');
                i += step;
                continue;
            }

            if (slash_comments && rest.starts_with(b"//"))
                || (hash_comments && bytes[i] == b'#')
                || (sql_dash && rest.starts_with(b"--"))
            {
                out.resize(bytes.len(), b' ');
                break;
            }
            if slash_comments && rest.starts_with(b"/*") {
                out.extend_from_slice(b"  ");
                i += 2;
                state = LexState::BlockComment { depth: 1 };
            } else if bytes[i] == b'{'
                && let Some(top) = tpl_braces.last_mut()
            {
                *top += 1;
                out.push(b'{');
                i += 1;
                can_start_regex = true;
                after_dot = false;
            } else if bytes[i] == b'}'
                && let Some(top) = tpl_braces.last_mut()
            {
                if *top == 0 {
                    tpl_braces.pop();
                    out.push(b' ');
                    state = LexState::Backtick { is_template: true };
                } else {
                    *top -= 1;
                    out.push(b'}');
                    can_start_regex = true;
                }
                after_dot = false;
                i += 1;
            } else if lang == Some(L::Rust)
                && let Some((n, hashes)) = match_rust_raw_string_start(bytes, i)
            {
                out.resize(out.len() + n, b' ');
                i += n;
                state = LexState::RustRawString { hashes };
            } else if lang == Some(L::Python)
                && let Some(n) = match_python_string_prefix(bytes, i)
            {
                out.resize(out.len() + n, b' ');
                i += n;
            } else if (triple_double && rest.starts_with(b"\"\"\""))
                || (lang == Some(L::Python) && rest.starts_with(b"'''"))
            {
                out.extend_from_slice(b"   ");
                state = LexState::TripleQuote { delim: bytes[i] };
                i += 3;
            } else if bytes[i] == b'"' {
                out.push(b' ');
                i += 1;
                after_dot = false;
                state = LexState::Quote {
                    delim: b'"',
                    multiline: lang == Some(L::Rust),
                };
            } else if bytes[i] == b'\'' {
                after_dot = false;
                if char_single {
                    if let Some(end) = match_char_literal_byte(line, i) {
                        out.resize(out.len() + (end - i), b' ');
                        i = end;
                    } else {
                        out.push(b'\'');
                        i += 1;
                    }
                } else {
                    out.push(b' ');
                    i += 1;
                    state = LexState::Quote {
                        delim: b'\'',
                        multiline: false,
                    };
                }
            } else if bytes[i] == b'`' && (backtick_tpl || backtick_raw) {
                out.push(b' ');
                i += 1;
                after_dot = false;
                state = LexState::Backtick {
                    is_template: backtick_tpl,
                };
            } else if js_regex && bytes[i] == b'/' {
                let closing_tag = lang != Some(L::TypeScript)
                    && i > 0
                    && bytes[i - 1] == b'<'
                    && is_closing_tag(rest);
                if can_start_regex && !closing_tag {
                    out.push(b' ');
                    i += 1;
                    state = LexState::JsRegex { in_class: false };
                } else {
                    out.push(b'/');
                    i += 1;
                    can_start_regex = true;
                }
                after_dot = false;
            } else if js_regex && (rest.starts_with(b"++") || rest.starts_with(b"--")) {
                out.extend_from_slice(&bytes[i..i + 2]);
                i += 2;
                can_start_regex = false;
                after_dot = false;
            } else if js_regex && bytes[i].is_ascii_whitespace() {
                out.push(bytes[i]);
                i += 1;
            } else if js_regex
                && (bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' || bytes[i] == b'$')
            {
                let start = i;
                i += 1;
                while i < bytes.len() && is_ident_byte(bytes[i]) {
                    i += 1;
                }
                let word = &bytes[start..i];
                out.extend_from_slice(word);
                can_start_regex = !after_dot && is_js_regex_prefix_keyword(word);
                after_dot = false;
            } else if js_regex && bytes[i].is_ascii_digit() {
                let start = i;
                i += 1;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                out.extend_from_slice(&bytes[start..i]);
                can_start_regex = false;
                after_dot = false;
            } else {
                let b = bytes[i];
                out.push(b);
                i += 1;
                if js_regex {
                    if b == b'.' {
                        can_start_regex = false;
                        after_dot = true;
                    } else if matches!(
                        b,
                        b'=' | b'('
                            | b'['
                            | b'{'
                            | b'}'
                            | b','
                            | b';'
                            | b':'
                            | b'!'
                            | b'?'
                            | b'&'
                            | b'|'
                            | b'+'
                            | b'-'
                            | b'*'
                            | b'~'
                            | b'^'
                            | b'%'
                            | b'<'
                            | b'>'
                    ) {
                        can_start_regex = true;
                        after_dot = false;
                    } else if matches!(b, b')' | b']') || b >= 0x80 {
                        can_start_regex = false;
                        after_dot = false;
                    } else {
                        after_dot = false;
                    }
                }
            }
        }

        if matches!(state, LexState::JsRegex { .. }) {
            state = LexState::Code;
            can_start_regex = true;
            after_dot = false;
        } else if !line_cont
            && matches!(
                state,
                LexState::Quote {
                    multiline: false,
                    ..
                }
            )
        {
            state = LexState::Code;
            can_start_regex = false;
            after_dot = false;
        }
        masked.push(String::from_utf8(out).unwrap_or_else(|_| " ".repeat(line.len())));
    }

    masked
}

pub(super) fn find_symbol_word_in_line(line: &str, sym: &str) -> Option<usize> {
    if sym.is_empty() {
        return None;
    }
    let bytes = line.as_bytes();
    let mut start = 0usize;
    while let Some(rel) = line[start..].find(sym) {
        let idx = start + rel;
        if is_word_at(bytes, idx, idx + sym.len()) {
            return Some(idx);
        }
        start = idx + line[idx..].chars().next().map_or(1, char::len_utf8);
    }
    None
}

const DECL_INTRODUCER_KEYWORDS: &[&str] = &[
    "fn",
    "struct",
    "enum",
    "union",
    "trait",
    "type",
    "const",
    "static",
    "mod",
    "impl",
    "macro_rules",
    "function",
    "class",
    "interface",
    "namespace",
    "let",
    "var",
    "def",
    "func",
    "package",
    "val",
    "fun",
    "object",
];

const EXTRA_LINE_KEYWORDS: &[&str] = &[
    "pub",
    "async",
    "unsafe",
    "extern",
    "use",
    "mut",
    "ref",
    "move",
    "where",
    "dyn",
    "crate",
    "super",
    "self",
    "Self",
    "export",
    "default",
    "declare",
    "abstract",
    "readonly",
    "override",
    "private",
    "protected",
    "public",
    "internal",
    "final",
    "sealed",
    "open",
    "virtual",
    "inline",
    "module",
    "import",
    "from",
    "as",
    "new",
    "await",
    "yield",
    "throw",
    "get",
    "set",
    "void",
    "global",
    "nonlocal",
    "del",
    "pass",
    "raise",
    "with",
    "lambda",
    "go",
    "defer",
    "chan",
    "select",
    "range",
    "return",
    "if",
    "else",
    "for",
    "while",
    "loop",
    "match",
    "switch",
    "case",
    "break",
    "continue",
];

fn prev_code_token(
    masked_lines: &[String],
    span_start_idx: usize,
    line_idx: usize,
    col: usize,
) -> (Option<&str>, bool, bool, bool) {
    let mut cur_line = line_idx;
    let mut prefix = masked_lines[cur_line][..col].trim_end();
    while prefix.is_empty() && cur_line > span_start_idx {
        cur_line -= 1;
        prefix = masked_lines[cur_line].trim_end();
    }
    if prefix.is_empty() {
        return (None, false, false, false);
    }
    let bytes = prefix.as_bytes();
    let last = bytes[bytes.len() - 1];
    let after_colon = last == b':' && (bytes.len() < 2 || bytes[bytes.len() - 2] != b':');
    let after_arrow =
        bytes.len() >= 2 && bytes[bytes.len() - 2] == b'-' && bytes[bytes.len() - 1] == b'>';
    let after_eq = last == b'='
        && (bytes.len() < 2 || !matches!(bytes[bytes.len() - 2], b'=' | b'!' | b'<' | b'>'));

    let mut word_start = bytes.len();
    while word_start > 0 && is_ident_byte(bytes[word_start - 1]) {
        word_start -= 1;
    }
    let prev_word = (word_start < bytes.len()).then_some(&prefix[word_start..]);
    (prev_word, after_colon, after_arrow, after_eq)
}

/// Finds the best declaration-name occurrence of `member` in 1-based inclusive line span
/// `start_line1..=end_line1`, skipping comments/strings and prioritizing declaration sites
/// over attributes, decorators, parameter lists, type annotations, and RHS expressions.
pub(super) fn find_decl_member_in_span(
    masked_lines: &[String],
    start_line1: usize,
    end_line1: usize,
    member: &str,
) -> Option<(usize, usize)> {
    if member.is_empty() || masked_lines.is_empty() {
        return None;
    }
    let start_idx = start_line1.saturating_sub(1).min(masked_lines.len() - 1);
    let end_idx = end_line1.saturating_sub(1).min(masked_lines.len() - 1);
    if start_idx > end_idx {
        return None;
    }

    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut best: Option<(u8, usize, usize)> = None;

    for (line_idx, line) in masked_lines
        .iter()
        .enumerate()
        .take(end_idx + 1)
        .skip(start_idx)
    {
        let is_decorator = line.trim_start().starts_with('@');
        let bytes = line.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            match bytes[i] {
                b'(' => paren_depth += 1,
                b')' => paren_depth = paren_depth.saturating_sub(1),
                b'[' => bracket_depth += 1,
                b']' => bracket_depth = bracket_depth.saturating_sub(1),
                _ => {
                    if line[i..].starts_with(member) && is_word_at(bytes, i, i + member.len()) {
                        let (prev_word, after_colon, after_arrow, after_eq) =
                            prev_code_token(masked_lines, start_idx, line_idx, i);
                        let score = if is_decorator || bracket_depth > 0 {
                            0
                        } else if paren_depth > 0 || after_colon || after_arrow {
                            1
                        } else if after_eq {
                            2
                        } else if prev_word.is_some_and(|w| DECL_INTRODUCER_KEYWORDS.contains(&w)) {
                            4
                        } else {
                            3
                        };
                        if best.is_none_or(|(s, _, _)| score > s) {
                            best = Some((score, line_idx, i));
                        }
                        i += member.len();
                        continue;
                    }
                    i += line[i..].chars().next().map_or(1, char::len_utf8);
                    continue;
                }
            }
            i += 1;
        }
    }

    best.map(|(_, line_idx, col)| (line_idx, col))
}

fn skip_balanced_delim(bytes: &[u8], mut i: usize, open: u8, close: u8) -> usize {
    if bytes.get(i) != Some(&open) {
        return i;
    }
    let mut depth = 1usize;
    i += 1;
    while i < bytes.len() && depth > 0 {
        if bytes[i] == open {
            depth += 1;
        } else if bytes[i] == close {
            depth -= 1;
        }
        i += 1;
    }
    i
}

pub(super) fn find_first_non_keyword_ident(masked_line: &str) -> Option<usize> {
    let bytes = masked_line.as_bytes();
    let mut i = 0usize;
    let mut first_ident: Option<usize> = None;

    while i < bytes.len() {
        let ch = masked_line[i..].chars().next()?;
        if ch.is_whitespace() {
            i += ch.len_utf8();
            continue;
        }
        if bytes[i] == b'#' {
            if bytes.get(i + 1) == Some(&b'[') {
                i = skip_balanced_delim(bytes, i + 1, b'[', b']');
                continue;
            }
            if bytes.get(i + 1) == Some(&b'!') && bytes.get(i + 2) == Some(&b'[') {
                i = skip_balanced_delim(bytes, i + 2, b'[', b']');
                continue;
            }
        }
        if bytes[i] == b'@' {
            i += 1;
            while let Some(next) = masked_line[i..].chars().next()
                && (next.is_alphanumeric() || matches!(next, '_' | '$' | '.'))
            {
                i += next.len_utf8();
            }
            if bytes.get(i) == Some(&b'(') {
                i = skip_balanced_delim(bytes, i, b'(', b')');
            }
            continue;
        }
        if ch.is_alphabetic() || matches!(ch, '_' | '$') {
            let start = i;
            i += ch.len_utf8();
            while let Some(next) = masked_line[i..].chars().next()
                && (next.is_alphanumeric() || matches!(next, '_' | '$'))
            {
                i += next.len_utf8();
            }
            let word = &masked_line[start..i];
            first_ident.get_or_insert(start);
            if DECL_INTRODUCER_KEYWORDS.contains(&word) || EXTRA_LINE_KEYWORDS.contains(&word) {
                if matches!(word, "pub" | "func" | "impl") {
                    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                        i += 1;
                    }
                    let (open, close) = if word == "impl" {
                        (b'<', b'>')
                    } else {
                        (b'(', b')')
                    };
                    if bytes.get(i) == Some(&open) {
                        i = skip_balanced_delim(bytes, i, open, close);
                    }
                }
                continue;
            }
            return Some(start);
        }
        i += ch.len_utf8();
    }

    first_ident
}

pub(super) fn find_qualified_member_in_line(
    line: &str,
    parent: &str,
    member: &str,
    prefer_colon: bool,
) -> Option<usize> {
    let seps = if prefer_colon {
        ["::", "."]
    } else {
        [".", "::"]
    };
    for sep in seps {
        let pattern = format!("{parent}{sep}{member}");
        if let Some(start) = find_symbol_word_in_line(line, &pattern) {
            return Some(start + parent.len() + sep.len());
        }
    }
    None
}

pub(super) fn identifier_at(line: &str, byte_col: usize) -> Option<String> {
    let bytes = line.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let mut idx = byte_col.min(bytes.len().saturating_sub(1));
    if !is_ident_byte(bytes[idx]) && idx > 0 && is_ident_byte(bytes[idx - 1]) {
        idx -= 1;
    }
    if !is_ident_byte(bytes[idx]) {
        return None;
    }
    let mut start = idx;
    while start > 0 && is_ident_byte(bytes[start - 1]) {
        start -= 1;
    }
    let mut end = idx + 1;
    while end < bytes.len() && is_ident_byte(bytes[end]) {
        end += 1;
    }
    Some(line[start..end].to_string())
}

#[cfg(test)]
mod tests {
    use super::super::resolve_pos0;
    use super::*;
    use agyrs_outline::TreeSitterAstAnalyzer;

    #[test]
    fn closing_tags_do_not_mask_sibling_expressions_or_declarations() {
        for file in [
            "view.tsx",
            "view.jsx",
            "view.vue",
            "view.svelte",
            "view.astro",
        ] {
            let line = "const view = <><span>ok</span><b>{targetFunc()}</b></>; export function targetFunc() {}";
            let comparison = "const cmp = x</hidden/.test(y); targetFunc()";
            let masked = mask_non_code_lines(Path::new(file), &[line, comparison], 2);
            assert_eq!(
                masked[0].matches("targetFunc").count(),
                2,
                "{file}: {masked:?}"
            );
            assert!(
                !masked[1].contains("hidden") && masked[1].contains("targetFunc"),
                "{file}: {masked:?}"
            );
        }
    }

    #[test]
    fn js_ts_regex_literals_mask_quotes_backticks_and_comment_tokens_without_breaking_division() {
        let analyzer = TreeSitterAstAnalyzer;
        let cases = [
            (
                "quotes and backtick in char class",
                "const re = /[`'\"]/g; export function targetFunc() {}",
            ),
            (
                "slash and star in char class",
                "const re = /[/*]/g; export function targetFunc() {}",
            ),
            (
                "chained division before block comment",
                "const x = a / b / c; /* comment */ export function targetFunc() {}",
            ),
            (
                "keyword-prefixed regex with escapes and char class",
                "return /foo\\/bar[/*`]/gi; export function targetFunc() {}",
            ),
            (
                "escaped backslash before closing slash",
                "const re = /foo\\\\/; export function targetFunc() {}",
            ),
            (
                "escaped bracket inside char class",
                "const re = /[\\]/*`]/g; export function targetFunc() {}",
            ),
            (
                "postfix increment and decrement followed by division",
                "const x = a++ / b-- / c; /* comment */ export function targetFunc() {}",
            ),
            (
                "keyword property access followed by division",
                "const x = obj.return / b; /* comment */ export function targetFunc() {}",
            ),
            (
                "regex inside template interpolation",
                "const s = `pre ${/[/*`]/g} post`; export function targetFunc() {}",
            ),
        ];

        for ext in ["js", "jsx", "ts", "tsx", "mjs", "cjs"] {
            let file_name = format!("sample.{ext}");
            let file = Path::new(&file_name);
            for (label, line) in cases {
                let masked = mask_non_code_lines(file, &[line], 1);
                assert_eq!(
                    masked[0].len(),
                    line.len(),
                    "ext={ext}, case={label}: byte length drifted"
                );
                let expected_col = line.find("targetFunc").expect("targetFunc present");
                assert_eq!(
                    find_symbol_word_in_line(&masked[0], "targetFunc"),
                    Some(expected_col),
                    "ext={ext}, case={label}, masked={:?}",
                    masked[0]
                );
                let (pos, _) = resolve_pos0(file, line, None, None, Some("targetFunc"), &analyzer)
                    .unwrap_or_else(|e| panic!("ext={ext}, case={label}: {e}"));
                assert_eq!(
                    pos,
                    (0, expected_col as u32),
                    "ext={ext}, case={label}, masked={:?}",
                    masked[0]
                );
            }
        }
    }

    #[test]
    fn js_ts_regex_masks_inner_symbol_and_recovers_on_newline_when_unclosed() {
        let analyzer = TreeSitterAstAnalyzer;
        let file = Path::new("regex.ts");

        // Symbol name inside regex literal must be masked out so real declaration wins.
        let src = "const re = /targetFunc[/*`]/g;\nexport function targetFunc() {}\n";
        let lines: Vec<&str> = src.lines().collect();
        let masked = mask_non_code_lines(file, &lines, lines.len());
        assert_eq!(find_symbol_word_in_line(&masked[0], "targetFunc"), None);
        let expected_col = lines[1].find("targetFunc").expect("targetFunc on line 2");
        let (pos, _) = resolve_pos0(file, src, None, None, Some("targetFunc"), &analyzer)
            .expect("resolve targetFunc on line 2");
        assert_eq!(pos, (1, expected_col as u32));

        // Unclosed regex exits safely at newline instead of masking the rest of the file.
        let unclosed = "const broken = /unclosed[`/*\nexport function targetFunc() {}\n";
        let unclosed_lines: Vec<&str> = unclosed.lines().collect();
        let masked_unclosed = mask_non_code_lines(file, &unclosed_lines, unclosed_lines.len());
        assert_eq!(
            find_symbol_word_in_line(&masked_unclosed[1], "targetFunc"),
            Some(expected_col)
        );
        let (pos_unclosed, _) =
            resolve_pos0(file, unclosed, None, None, Some("targetFunc"), &analyzer)
                .expect("unclosed regex must recover on newline");
        assert_eq!(pos_unclosed, (1, expected_col as u32));

        // `export default /.../` starts a regex after `default`.
        let default_re = "export default /[`/*]/g;\nexport function targetFunc() {}\n";
        let (pos_default, _) =
            resolve_pos0(file, default_re, None, None, Some("targetFunc"), &analyzer)
                .expect("export default regex must not break targetFunc");
        assert_eq!(pos_default, (1, expected_col as u32));

        // Division keeps `/` tokens intact rather than masking `b / c` as a regex.
        let div_line = "const x = a / b / c; /* targetFunc */ export function targetFunc() {}";
        let masked_div = mask_non_code_lines(file, &[div_line], 1);
        assert!(
            masked_div[0].contains("a / b / c;"),
            "division operators should remain unmasked: {:?}",
            masked_div[0]
        );
    }
}
