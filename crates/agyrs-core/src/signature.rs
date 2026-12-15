//! Exported declaration fingerprints for edit impact and external edit notices.

use crate::OutlineSymbol;
use crate::lang::FileLang;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SignatureSource {
    Edit,
    Hook,
}

/// Walk in outline order, preserving parent names even for unexported containers.
pub fn visit_exported_signatures(
    symbols: &[OutlineSymbol],
    source: &str,
    lang: Option<FileLang>,
    origin: SignatureSource,
    mut visit: impl FnMut(String, &str, String),
) {
    let lines: Vec<_> = source.lines().collect();
    walk(symbols, &lines, lang, origin, None, &mut visit);
}

fn walk(
    symbols: &[OutlineSymbol],
    lines: &[&str],
    lang: Option<FileLang>,
    origin: SignatureSource,
    parent: Option<&str>,
    visit: &mut impl FnMut(String, &str, String),
) {
    for sym in symbols {
        let qualified = match parent {
            Some(name) => format!("{name}::{}", sym.name),
            None => sym.name.clone(),
        };
        if sym.exported
            && !matches!(
                sym.kind.to_ascii_lowercase().as_str(),
                "mod" | "module" | "namespace" | "impl" | "package"
            )
        {
            visit(
                qualified.clone(),
                &sym.kind,
                fingerprint(sym, lines, lang, origin),
            );
        }
        if !sym.children.is_empty() {
            walk(&sym.children, lines, lang, origin, Some(&qualified), visit);
        }
    }
}

fn opens_single_quote(chars: &[char], idx: usize, lang: Option<FileLang>) -> bool {
    match lang {
        Some(FileLang::Rust) => match chars.get(idx + 1) {
            Some('\\') => {
                let mut escaped = true;
                for &ch in &chars[idx + 2..] {
                    if escaped {
                        escaped = false;
                    } else if ch == '\\' {
                        escaped = true;
                    } else if ch == '\'' {
                        return true;
                    }
                }
                false
            }
            Some(&ch) if ch != '\'' => chars.get(idx + 2) == Some(&'\''),
            _ => false,
        },
        Some(FileLang::Cpp) => {
            // An apostrophe between digits or hex letters can separate digit groups.
            !(idx > 0
                && chars[idx - 1].is_ascii_alphanumeric()
                && chars.get(idx + 1).is_some_and(char::is_ascii_alphanumeric))
        }
        _ => true,
    }
}

fn fingerprint(
    sym: &OutlineSymbol,
    lines: &[&str],
    lang: Option<FileLang>,
    origin: SignatureSource,
) -> String {
    let start = sym.decl_line_or_start().saturating_sub(1);
    let end = sym
        .end_line
        .max(sym.decl_line_or_start())
        .min(lines.len())
        .min(start + 8);
    let declaration = lines.get(start..end).unwrap_or_default();
    let first = declaration.first().map_or("", |line| line.trim_start());
    let is_class = first.starts_with("class ");
    let python_decl = is_class || first.starts_with("def ") || first.starts_with("async def ");
    let python = lang == Some(FileLang::Python) || python_decl;
    let binding = matches!(
        sym.kind.to_ascii_lowercase().as_str(),
        "const" | "static" | "var" | "variable"
    );
    let mut header = String::new();
    let (mut parens, mut angles, mut brackets) = (0usize, 0usize, 0usize);
    // Hooks historically stop at the first top-level declaration colon and only
    // quote double-quoted strings and backticks. Edits also recognize single quotes.
    let mut colon_ends_decl = origin == SignatureSource::Hook || is_class;
    'header: for line in declaration {
        let chars: Vec<_> = line.trim().chars().collect();
        if !header.is_empty() && !chars.is_empty() {
            header.push(' ');
        }
        let mut quote = None;
        let mut escaped = false;
        for (idx, &ch) in chars.iter().enumerate() {
            if let Some(delimiter) = quote {
                header.push(ch);
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == delimiter {
                    quote = None;
                }
                continue;
            }
            let next = chars.get(idx + 1).copied();
            let prev = idx.checked_sub(1).map(|i| chars[i]);
            let top_level = parens == 0 && angles == 0 && brackets == 0;
            match ch {
                '#' if python => break,
                '/' if !python && next == Some('/') => break,
                '"' | '`' => quote = Some(ch),
                '\'' if origin == SignatureSource::Edit
                    && opens_single_quote(&chars, idx, lang) =>
                {
                    quote = Some(ch)
                }
                '(' => {
                    parens += 1;
                    colon_ends_decl = true;
                }
                ')' => parens = parens.saturating_sub(1),
                '<' if !matches!(next, Some('<' | '=')) => angles += 1,
                '>' if prev != Some('-') && !matches!(next, Some('>' | '=')) => {
                    angles = angles.saturating_sub(1)
                }
                '[' => brackets += 1,
                ']' => brackets = brackets.saturating_sub(1),
                '=' if top_level && binding && next != Some('=') && prev != Some('!') => {
                    break 'header;
                }
                '{' | ';' if top_level => break 'header,
                ':' if top_level && python_decl && colon_ends_decl => break 'header,
                _ => {}
            }
            header.push(ch);
        }
    }
    let mut result = collapse_ws(&header);
    if !sym.fields.is_empty() {
        let fields: Vec<_> = sym.fields.iter().map(|field| collapse_ws(field)).collect();
        result.push_str(" | ");
        result.push_str(&fields.join("; "));
    }
    result
}

fn collapse_ws(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[test]
fn single_quoted_delimiters_follow_the_callers_existing_rules() {
    let symbol = OutlineSymbol {
        name: "Label".into(),
        kind: "type".into(),
        start_line: 1,
        end_line: 1,
        decl_line: 0,
        exported: true,
        inline_test: false,
        name_position: None,
        detail: None,
        fields: vec![],
        children: vec![],
    };
    let lines = ["export type Label = 'a;b';"];
    let lang = Some(FileLang::TypeScript);
    assert_eq!(
        fingerprint(&symbol, &lines, lang, SignatureSource::Edit),
        "export type Label = 'a;b'"
    );
    assert_eq!(
        fingerprint(&symbol, &lines, lang, SignatureSource::Hook),
        "export type Label = 'a"
    );
}
