//! Shared Tree-sitter traversal primitives, grammar dispatch, and byte-line indexing.

use agyrs_core::lang::FileLang;
use tree_sitter::{Language, Node};

pub(crate) const MAX_AST_ANALYSIS_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WalkControl {
    Continue,
    SkipChildren,
    Stop,
}

/// Iterative pre-order AST traversal using `TreeCursor` (zero recursion).
pub(crate) fn walk_tree_preorder<'tree>(
    root: Node<'tree>,
    mut visit: impl FnMut(Node<'tree>) -> WalkControl,
) {
    let mut cursor = root.walk();
    let mut visited_children = false;
    loop {
        if !visited_children {
            match visit(cursor.node()) {
                WalkControl::Stop => break,
                WalkControl::Continue => {
                    if cursor.goto_first_child() {
                        continue;
                    }
                }
                WalkControl::SkipChildren => {}
            }
        }
        if cursor.goto_next_sibling() {
            visited_children = false;
        } else if cursor.goto_parent() {
            visited_children = true;
        } else {
            break;
        }
    }
}

/// Maps all 18 supported Tree-sitter languages to their compiled grammar.
pub(crate) fn tree_sitter_language(lang: FileLang) -> Option<Language> {
    let ts_lang = match lang {
        FileLang::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        FileLang::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
        FileLang::JavaScript => tree_sitter_javascript::LANGUAGE.into(),
        FileLang::Rust => tree_sitter_rust::LANGUAGE.into(),
        FileLang::Python => tree_sitter_python::LANGUAGE.into(),
        FileLang::Go => tree_sitter_go::LANGUAGE.into(),
        FileLang::C => tree_sitter_c::LANGUAGE.into(),
        FileLang::Cpp => tree_sitter_cpp::LANGUAGE.into(),
        FileLang::Java => tree_sitter_java::LANGUAGE.into(),
        FileLang::CSharp => tree_sitter_c_sharp::LANGUAGE.into(),
        FileLang::Html => tree_sitter_html::LANGUAGE.into(),
        FileLang::Css => tree_sitter_css::LANGUAGE.into(),
        FileLang::Json => tree_sitter_json::LANGUAGE.into(),
        FileLang::Toml => tree_sitter_toml_ng::LANGUAGE.into(),
        FileLang::Yaml => tree_sitter_yaml::LANGUAGE.into(),
        FileLang::Bash => tree_sitter_bash::LANGUAGE.into(),
        FileLang::Php => tree_sitter_php::LANGUAGE_PHP.into(),
        FileLang::Ruby => tree_sitter_ruby::LANGUAGE.into(),
        _ => return None,
    };
    Some(ts_lang)
}

#[derive(Clone, Copy)]
pub(crate) struct LineByteSpan {
    pub(crate) start: usize,
    /// Exclusive end byte offset excluding trailing `\r` and `\n`.
    pub(crate) content_end: usize,
}

pub(crate) fn build_line_index(source: &str) -> Vec<LineByteSpan> {
    let bytes = source.as_bytes();
    let mut lines = Vec::new();
    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            let content_end = if i > start && bytes[i - 1] == b'\r' {
                i - 1
            } else {
                i
            };
            lines.push(LineByteSpan { start, content_end });
            start = i + 1;
        }
    }
    let content_end = if bytes.len() > start && bytes[bytes.len() - 1] == b'\r' {
        bytes.len() - 1
    } else {
        bytes.len()
    };
    lines.push(LineByteSpan { start, content_end });
    lines
}

pub(crate) fn strip_utf8_bom(source: &str) -> (&str, usize) {
    match source.strip_prefix('\u{FEFF}') {
        Some(rest) => (rest, '\u{FEFF}'.len_utf8()),
        None => (source, 0),
    }
}

pub(crate) fn unwrap_parens<'tree>(mut node: Node<'tree>) -> Node<'tree> {
    while node.kind() == "parenthesized_expression" {
        let Some(inner) = node.named_child(0) else {
            break;
        };
        node = inner;
    }
    node
}
