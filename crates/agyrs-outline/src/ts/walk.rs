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
    walk_tree_with_context(root, (), |node, _| visit(node));
}

/// Each visitor can update the context passed to its children without affecting siblings.
pub(super) fn walk_tree_with_context<'tree, T: Copy>(
    root: Node<'tree>,
    mut context: T,
    mut visit: impl FnMut(Node<'tree>, &mut T) -> WalkControl,
) {
    let mut cursor = root.walk();
    let mut ancestors = Vec::new();
    loop {
        let mut child_context = context;
        match visit(cursor.node(), &mut child_context) {
            WalkControl::Stop => return,
            WalkControl::Continue if cursor.goto_first_child() => {
                ancestors.push(context);
                context = child_context;
                continue;
            }
            _ => {}
        }
        while !cursor.goto_next_sibling() {
            let Some(parent) = ancestors.pop() else {
                return;
            };
            cursor.goto_parent();
            context = parent;
        }
    }
}

/// Keep each parser slot paired with its grammar. Resolving a slot on a warm
/// parse only copies the language constructor, without loading the grammar.
pub(super) fn grammar(lang: FileLang) -> Option<(usize, impl Into<Language>)> {
    Some(match lang {
        FileLang::TypeScript => (0, tree_sitter_typescript::LANGUAGE_TYPESCRIPT),
        FileLang::Tsx => (1, tree_sitter_typescript::LANGUAGE_TSX),
        FileLang::JavaScript => (2, tree_sitter_javascript::LANGUAGE),
        FileLang::Rust => (3, tree_sitter_rust::LANGUAGE),
        FileLang::Python => (4, tree_sitter_python::LANGUAGE),
        FileLang::Go => (5, tree_sitter_go::LANGUAGE),
        FileLang::C => (6, tree_sitter_c::LANGUAGE),
        FileLang::Cpp => (7, tree_sitter_cpp::LANGUAGE),
        FileLang::Java => (8, tree_sitter_java::LANGUAGE),
        FileLang::Html => (9, tree_sitter_html::LANGUAGE),
        FileLang::Css => (10, tree_sitter_css::LANGUAGE),
        FileLang::Json => (11, tree_sitter_json::LANGUAGE),
        FileLang::Toml => (12, tree_sitter_toml_ng::LANGUAGE),
        FileLang::Yaml => (13, tree_sitter_yaml::LANGUAGE),
        FileLang::Bash => (14, tree_sitter_bash::LANGUAGE),
        FileLang::PowerShell => (15, tree_sitter_powershell::LANGUAGE),
        #[cfg(feature = "full")]
        FileLang::CSharp => (16, tree_sitter_c_sharp::LANGUAGE),
        #[cfg(feature = "full")]
        FileLang::Php => (17, tree_sitter_php::LANGUAGE_PHP),
        #[cfg(feature = "full")]
        FileLang::Ruby => (18, tree_sitter_ruby::LANGUAGE),
        _ => return None,
    })
}

pub(crate) fn tree_sitter_language(lang: FileLang) -> Option<Language> {
    grammar(lang).map(|(_, language)| language.into())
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
