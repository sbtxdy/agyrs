//! Lightweight outline scanner for Dart source files (`.dart`).

use agyrs_core::OutlineSymbol;
use regex::Regex;
use std::sync::OnceLock;

use super::code::{
    BraceLexState, QuoteMode, find_brace_end_ex, get_symbol_mut, indent_width, scan_brace_line_ex,
    strip_at_annotations,
};
use crate::ts::extract::{MAX_CONTAINER_DEPTH, leaf_symbol};

const DART_GENERIC: &str = r"<(?:[^<>\n]|<(?:[^<>\n]|<[^<>\n]*>)*>)*>";

fn dart_type_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^(?:(?:abstract|base|interface|final|sealed|mixin)\s+)*(class|mixin|enum|extension\s+type|extension)\s+([A-Za-z_$][A-Za-z0-9_$]*)",
        )
        .expect("valid dart type regex")
    })
}

fn dart_anon_ext_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(&format!(
            r"^extension(?:\s*{DART_GENERIC})?\s+on\s+([A-Za-z_$][A-Za-z0-9_$.<>?,\s]*?)\s*\{{"
        ))
        .expect("valid dart anon extension regex")
    })
}

fn dart_typedef_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^typedef\s+([A-Za-z_$][A-Za-z0-9_$]*)").expect("valid dart typedef regex")
    })
}

fn dart_getter_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(&format!(
            r"^(?:(?:external|static)\s+)*(?:(?:[A-Za-z_$][A-Za-z0-9_$.]*(?:{DART_GENERIC})?\??|\([^()\n]+\)\??)\s+)?get\s+([A-Za-z_$][A-Za-z0-9_$]*)\s*(?:(?:async|sync)\*?\s*)?(?:\{{|=>|;|$)"
        ))
        .expect("valid dart getter regex")
    })
}

fn dart_setter_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?:(?:external|static)\s+)*(?:void\s+)?set\s+([A-Za-z_$][A-Za-z0-9_$]*)\s*\(")
            .expect("valid dart setter regex")
    })
}

fn dart_fn_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(&format!(
            r"^(?:(?:external|static|factory|const|covariant)\s+)*(?:(?:[A-Za-z_$][A-Za-z0-9_$.]*(?:{DART_GENERIC})?\??|\([^()\n]+\)\??)\s+)?([A-Za-z_$][A-Za-z0-9_$]*(?:\.[A-Za-z_$][A-Za-z0-9_$]*)?)\s*(?:{DART_GENERIC})?\s*\("
        ))
        .expect("valid dart fn regex")
    })
}

fn is_dart_public(name: &str) -> bool {
    let leaf = name.rsplit('.').next().unwrap_or(name);
    !leaf.starts_with('_')
}

fn is_dart_non_fn_keyword(name: &str) -> bool {
    let head = name.split('.').next().unwrap_or(name);
    matches!(
        head,
        "if" | "for"
            | "while"
            | "switch"
            | "catch"
            | "else"
            | "do"
            | "try"
            | "throw"
            | "return"
            | "await"
            | "yield"
            | "assert"
            | "super"
            | "this"
            | "new"
            | "case"
            | "default"
            | "import"
            | "export"
            | "part"
            | "library"
            | "class"
            | "mixin"
            | "enum"
            | "extension"
            | "typedef"
            | "Function"
            | "var"
            | "final"
            | "late"
    )
}

fn find_semicolon_end(lines: &[&str], start_idx: usize) -> usize {
    let limit = (start_idx + 12).min(lines.len());
    let mut state = BraceLexState::default();
    for (idx, line) in lines.iter().enumerate().take(limit).skip(start_idx) {
        let bytes = line.as_bytes();
        for (_, b) in state.code_bytes(bytes, 0, QuoteMode::Dart) {
            if b == b';' {
                return idx + 1;
            }
        }
    }
    start_idx + 1
}

/// Finds the end of a Dart getter body while skipping strings and comments.
fn find_dart_getter_end(lines: &[&str], start_idx: usize) -> Option<usize> {
    let limit = (start_idx + 6).min(lines.len());
    let mut state = BraceLexState::default();
    for (idx, line) in lines.iter().enumerate().take(limit).skip(start_idx) {
        let bytes = line.as_bytes();
        for (i, b) in state.code_bytes(bytes, 0, QuoteMode::DartHeader) {
            let next = bytes.get(i + 1).copied();
            if b == b'{' {
                return Some(find_brace_end_ex(lines, start_idx, true));
            }
            if b == b'=' && next == Some(b'>') {
                return Some(find_semicolon_end(lines, idx));
            }
            if b == b';' {
                return Some(idx + 1);
            }
        }
    }
    None
}

/// Resolves the ending line of a Dart callable declaration starting at `start_idx`,
/// returning `None` if the line is merely a call statement or field initializer.
fn find_dart_callable_end(
    lines: &[&str],
    start_idx: usize,
    in_type: bool,
    allow_abstract_semi: bool,
) -> Option<usize> {
    let mut paren_depth = 0usize;
    let mut seen_open = false;
    let mut after_close_pos: Option<(usize, usize)> = None;
    let mut state = BraceLexState::default();
    let limit = (start_idx + 12).min(lines.len());

    // Find the parameter list `(` after the callable name (skipping leading record return types
    // like `(int, int) pos(...)`).
    let first_line_skip_col = if lines[start_idx].trim_start().starts_with('(') {
        let trimmed_off = lines[start_idx].len() - lines[start_idx].trim_start().len();
        lines[start_idx][trimmed_off..]
            .find(')')
            .map(|p| trimmed_off + p + 1)
            .unwrap_or(0)
    } else {
        0
    };

    'outer: for (idx, line) in lines.iter().enumerate().take(limit).skip(start_idx) {
        let bytes = line.as_bytes();
        let start_col = if idx == start_idx {
            first_line_skip_col
        } else {
            0
        };
        for (i, b) in state.code_bytes(bytes, start_col, QuoteMode::Dart) {
            if !seen_open && b == b'=' {
                return None;
            }
            if b == b'(' {
                seen_open = true;
                paren_depth += 1;
            } else if b == b')' && seen_open {
                paren_depth = paren_depth.saturating_sub(1);
                if paren_depth == 0 {
                    after_close_pos = Some((idx, i + 1));
                    break 'outer;
                }
            }
        }
    }

    let (close_idx, close_col) = after_close_pos?;
    for (idx, line) in lines.iter().enumerate().take(limit).skip(close_idx) {
        let slice = if idx == close_idx {
            &line[close_col..]
        } else {
            line
        };
        let bytes = slice.as_bytes();
        for (i, b) in state.code_bytes(bytes, 0, QuoteMode::DartHeader) {
            let next = bytes.get(i + 1).copied();
            if b == b'{' {
                return Some(find_brace_end_ex(lines, start_idx, true));
            }
            if b == b'=' && next == Some(b'>') {
                return Some(find_semicolon_end(lines, idx));
            }
            if b == b';' {
                return (in_type || allow_abstract_semi).then_some(idx + 1);
            }
        }
    }
    None
}

pub(crate) fn extract_dart_symbols(lines: &[&str]) -> Vec<OutlineSymbol> {
    let mut symbols: Vec<OutlineSymbol> = Vec::new();
    let mut state = BraceLexState::default();
    let mut type_stack: Vec<(usize, Vec<usize>)> = Vec::new();
    let mut current_fn_end = 0usize;

    for (i, &line) in lines.iter().enumerate() {
        let line_no = i + 1;
        while type_stack
            .last()
            .is_some_and(|(end_line, _)| *end_line < line_no)
        {
            type_stack.pop();
        }
        let was_in_multiline = state.block_comment_depth > 0 || state.in_triple_quote;
        scan_brace_line_ex(line, &mut state, true);
        if was_in_multiline || line_no <= current_fn_end {
            continue;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with('*') {
            continue;
        }
        if indent_width(line) > 64 {
            continue;
        }
        let decl_text = strip_at_annotations(trimmed, true, true);
        if decl_text.is_empty() || decl_text.starts_with("//") || decl_text.starts_with('*') {
            continue;
        }

        let type_match = dart_typedef_re()
            .captures(decl_text)
            .map(|c| ("type", c[1].to_string(), false))
            .or_else(|| {
                dart_anon_ext_re()
                    .captures(decl_text)
                    .map(|c| ("extension", format!("on {}", c[1].trim()), true))
            })
            .or_else(|| {
                dart_type_re().captures(decl_text).map(|c| {
                    let kind = match c[1].trim() {
                        "class" => "class",
                        "mixin" => "mixin",
                        "enum" => "enum",
                        _ => "extension",
                    };
                    (kind, c[2].to_string(), true)
                })
            });

        if let Some((kind, name, has_body)) = type_match {
            let end_line = if has_body {
                find_brace_end_ex(lines, i, true)
            } else {
                find_semicolon_end(lines, i)
            };
            let exported = is_dart_public(&name);
            let sym = leaf_symbol(kind, name, (line_no, end_line), exported);
            let new_path = if let Some((_, parent_path)) = type_stack.last()
                && let Some(parent) = get_symbol_mut(&mut symbols, parent_path)
            {
                parent.children.push(sym);
                let mut child_path = parent_path.clone();
                child_path.push(parent.children.len() - 1);
                child_path
            } else {
                symbols.push(sym);
                vec![symbols.len() - 1]
            };
            if has_body && end_line > line_no && type_stack.len() < MAX_CONTAINER_DEPTH {
                type_stack.push((end_line, new_path));
            }
            continue;
        }

        let in_type = !type_stack.is_empty();
        if let Some(c) = dart_getter_re().captures(decl_text)
            && let Some(end_line) = find_dart_getter_end(lines, i)
        {
            let name = c[1].to_string();
            let kind = if in_type { "method" } else { "function" };
            let sym = leaf_symbol(
                kind,
                name.clone(),
                (line_no, end_line),
                is_dart_public(&name),
            );
            if let Some((_, parent_path)) = type_stack.last()
                && let Some(parent) = get_symbol_mut(&mut symbols, parent_path)
            {
                parent.children.push(sym);
            } else {
                symbols.push(sym);
            }
            if end_line > line_no {
                current_fn_end = current_fn_end.max(end_line);
            }
            continue;
        }

        let fn_candidate = dart_setter_re()
            .captures(decl_text)
            .map(|c| (c[1].to_string(), true))
            .or_else(|| {
                dart_fn_re().captures(decl_text).and_then(|c| {
                    let name = c[1].to_string();
                    if is_dart_non_fn_keyword(&name) {
                        return None;
                    }
                    let allow_semi = decl_text.starts_with("external ")
                        || decl_text.starts_with("factory ")
                        || decl_text.starts_with("const ");
                    Some((name, allow_semi))
                })
            });

        if let Some((name, allow_semi)) = fn_candidate
            && let Some(end_line) = find_dart_callable_end(lines, i, in_type, allow_semi)
        {
            let kind = if in_type { "method" } else { "function" };
            let sym = leaf_symbol(
                kind,
                name.clone(),
                (line_no, end_line),
                is_dart_public(&name),
            );
            if let Some((_, parent_path)) = type_stack.last()
                && let Some(parent) = get_symbol_mut(&mut symbols, parent_path)
            {
                parent.children.push(sym);
            } else {
                symbols.push(sym);
            }
            if end_line > line_no {
                current_fn_end = current_fn_end.max(end_line);
            }
        }
    }

    symbols
}
