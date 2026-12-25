//! Tree-sitter syntax checking with error-node refinement and SFC script support.

use agyrs_core::budget::slice_safe_chars;
use agyrs_core::lang::{FileLang, detect_file_lang};
use agyrs_core::{SyntaxCheckReport, SyntaxIssue};
use std::path::Path;
use tree_sitter::Node;

use super::extract::parse_tree_for_lang;
use super::walk::{
    LineByteSpan, MAX_AST_ANALYSIS_BYTES, WalkControl, build_line_index, strip_utf8_bom,
    walk_tree_preorder,
};
use crate::sfc::extract_sfc_script_blocks;

const MAX_SYNTAX_ISSUES: usize = 512;
const MAX_SNIPPET_CHARS: usize = 80;

fn line_snippet(source: &str, line_index: &[LineByteSpan], row: usize) -> String {
    let Some(span) = line_index.get(row) else {
        return String::new();
    };
    let trimmed = source[span.start..span.content_end].trim();
    slice_safe_chars(trimmed, MAX_SNIPPET_CHARS).to_string()
}

fn is_jsonc_path(path: &Path) -> bool {
    if path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("jsonc"))
    {
        return true;
    }
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    if lower == "tsconfig.json"
        || lower == "jsconfig.json"
        || lower == "devcontainer.json"
        || ((lower.starts_with("tsconfig.") || lower.starts_with("jsconfig."))
            && lower.ends_with(".json"))
    {
        return true;
    }
    lower.ends_with(".json")
        && path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .is_some_and(|dir| dir.eq_ignore_ascii_case(".vscode"))
}

fn is_approximate_dialect_path(path: &Path) -> bool {
    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        let lower = name.to_ascii_lowercase();
        if matches!(lower.as_str(), ".zshrc" | ".zprofile") {
            return true;
        }
    }
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "scss" | "less" | "pcss" | "h" | "zsh"
            )
        })
}

fn has_descendant_syntax_error(node: Node<'_>) -> bool {
    let mut found = false;
    let root_id = node.id();
    walk_tree_preorder(node, |cur| {
        if cur.id() == root_id {
            return WalkControl::Continue;
        }
        if cur.is_error() || cur.is_missing() {
            found = true;
            return WalkControl::Stop;
        }
        if !cur.has_error() {
            return WalkControl::SkipChildren;
        }
        WalkControl::Continue
    });
    found
}

fn supports_delimiter_refinement(lang: FileLang) -> bool {
    matches!(
        lang,
        FileLang::TypeScript
            | FileLang::Tsx
            | FileLang::JavaScript
            | FileLang::Rust
            | FileLang::Python
            | FileLang::Go
            | FileLang::C
            | FileLang::Cpp
            | FileLang::Java
            | FileLang::CSharp
            | FileLang::Css
            | FileLang::Json
            | FileLang::Toml
            | FileLang::Php
    )
}

fn is_complete_leading_item_kind(kind: &str) -> bool {
    matches!(
        kind,
        "use_declaration"
            | "import_statement"
            | "import_from_statement"
            | "import_declaration"
            | "export_statement"
            | "package_clause"
            | "using_directive"
            | "preproc_include"
            | "function_item"
            | "function_declaration"
            | "function_definition"
            | "struct_item"
            | "enum_item"
            | "impl_item"
            | "trait_item"
            | "mod_item"
            | "const_item"
            | "static_item"
            | "type_item"
            | "class_declaration"
            | "class_definition"
            | "interface_declaration"
            | "type_alias_declaration"
            | "lexical_declaration"
            | "variable_declaration"
            | "let_declaration"
            | "expression_statement"
            | "pair"
            | "line_comment"
            | "block_comment"
            | "comment"
            | "attribute_item"
            | "inner_attribute_item"
    )
}

fn make_issue(
    pos: tree_sitter::Point,
    kind: impl Into<String>,
    source: &str,
    line_index: &[LineByteSpan],
) -> SyntaxIssue {
    SyntaxIssue {
        line: pos.row + 1,
        column: pos.column + 1,
        kind: kind.into(),
        snippet: line_snippet(source, line_index, pos.row),
    }
}

fn find_unclosed_direct_delimiter(
    children: &[Node<'_>],
    lang: FileLang,
    source: &str,
) -> Option<(char, tree_sitter::Point)> {
    if !supports_delimiter_refinement(lang) {
        return None;
    }
    let mut delim_stack: Vec<(char, tree_sitter::Point)> = Vec::new();
    for &ch in children {
        if ch.is_named() || ch.child_count() > 0 {
            continue;
        }
        let Some(tok) = source.get(ch.start_byte()..ch.end_byte()) else {
            continue;
        };
        match tok {
            "{" | "(" | "[" => {
                if let Some(open) = tok.chars().next() {
                    delim_stack.push((open, ch.start_position()));
                }
            }
            "}" | ")" | "]" => {
                let expected = match tok {
                    "}" => '{',
                    ")" => '(',
                    "]" => '[',
                    _ => unreachable!(),
                };
                if delim_stack.last().is_some_and(|&(o, _)| o == expected) {
                    delim_stack.pop();
                } else if delim_stack.iter().any(|&(o, _)| o == expected)
                    && let Some(&top) = delim_stack.last()
                {
                    return Some(top);
                }
            }
            _ => {}
        }
    }
    delim_stack.last().copied()
}

/// Refines a leaf-most `ERROR` node when Tree-sitter recovery wraps leading valid items or
/// unclosed delimiters (e.g., an unclosed `{` causing a file-wide `ERROR` anchored at `1:1`).
fn refine_error_node(
    error_node: Node<'_>,
    lang: FileLang,
    source: &str,
    line_index: &[LineByteSpan],
) -> SyntaxIssue {
    let default_pos = error_node.start_position();
    let issue = |pos, kind: &str| make_issue(pos, kind, source, line_index);
    if default_pos.row < error_node.end_position().row && error_node.child_count() > 0 {
        let mut cursor = error_node.walk();
        let children: Vec<Node<'_>> = error_node.children(&mut cursor).collect();

        // 1. Check unreduced delimiter tokens directly under `ERROR` (valid named subtrees are
        //    already balanced by the grammar, so unmatched `{`/`(`/`[` stay as direct leaf tokens).
        if let Some((unclosed_ch, pos)) = find_unclosed_direct_delimiter(&children, lang, source) {
            return issue(pos, &format!("unclosed {unclosed_ch}"));
        }

        // 2. Skip leading complete, valid declarations/statements on earlier lines swallowed into
        //    an outer fallback `ERROR` span.
        let mut idx = 0usize;
        while idx + 1 < children.len() {
            let ch = children[idx];
            let next = children[idx + 1];
            if ch.is_named()
                && !ch.has_error()
                && is_complete_leading_item_kind(ch.kind())
                && ch.end_position().row < next.start_position().row
            {
                idx += 1;
            } else {
                break;
            }
        }
        if idx > 0 {
            return issue(children[idx].start_position(), "syntax_error");
        }
    }

    issue(default_pos, "syntax_error")
}

// The bundled TypeScript grammar parses TS 5 type-only star exports with a
// single ERROR on the 'type' modifier. Require the entire surrounding production.
pub(super) fn is_type_star(stmt: Node<'_>, lang: FileLang, source: &str) -> bool {
    if !matches!(lang, FileLang::TypeScript | FileLang::Tsx) || stmt.kind() != "export_statement" {
        return false;
    }
    let mut cursor = stmt.walk();
    let mut tokens = stmt.children(&mut cursor).filter(|n| n.kind() != "comment");
    let valid = |node: Node<'_>| (!node.has_error()).then_some(node.kind());
    tokens.next().and_then(valid) == Some("export")
        && tokens
            .next()
            .is_some_and(|n| n.is_error() && &source[n.byte_range()] == "type")
        && matches!(
            tokens.next().and_then(valid),
            Some("*" | "namespace_export")
        )
        && tokens.next().and_then(valid) == Some("from")
        && tokens.next().and_then(valid) == Some("string")
        && tokens.next().is_none_or(|n| valid(n) == Some(";"))
        && tokens.next().is_none()
}

fn collect_syntax_issues(
    root: Node<'_>,
    lang: FileLang,
    source: &str,
    line_index: &[LineByteSpan],
    max_issues: usize,
    issues: &mut Vec<SyntaxIssue>,
) {
    walk_tree_preorder(root, |node| {
        if issues.len() >= max_issues {
            return WalkControl::Stop;
        }
        if node.is_error() {
            if node
                .parent()
                .is_some_and(|stmt| is_type_star(stmt, lang, source))
            {
                return WalkControl::SkipChildren;
            }
            if has_descendant_syntax_error(node) {
                if node.child_count() > 0 {
                    let mut cursor = node.walk();
                    let children: Vec<Node<'_>> = node.children(&mut cursor).collect();
                    if let Some((unclosed_ch, pos)) =
                        find_unclosed_direct_delimiter(&children, lang, source)
                    {
                        issues.push(make_issue(
                            pos,
                            format!("unclosed {unclosed_ch}"),
                            source,
                            line_index,
                        ));
                        if issues.len() >= max_issues {
                            return WalkControl::Stop;
                        }
                    }
                }
                return WalkControl::Continue;
            }
            issues.push(refine_error_node(node, lang, source, line_index));
            return if issues.len() >= max_issues {
                WalkControl::Stop
            } else {
                WalkControl::SkipChildren
            };
        }
        if node.is_missing() {
            let display_kind = match node.kind() {
                "\n" | "\r\n" => "newline",
                "" => "token",
                other => other,
            };
            issues.push(make_issue(
                node.start_position(),
                format!("missing {display_kind}"),
                source,
                line_index,
            ));
            return if issues.len() >= max_issues {
                WalkControl::Stop
            } else {
                WalkControl::SkipChildren
            };
        }
        if !node.has_error() {
            return WalkControl::SkipChildren;
        }
        WalkControl::Continue
    });
}

/// Work around `tree-sitter-powershell` 0.26.6 omitting `-cin`, `-iin`, `-cnotin`, and `-inotin`
/// from its `comparison_operator` grammar rule. Each replacement is an ASCII same-length
/// comparison operator so every byte offset, line, and column in the retry tree maps 1:1 to
/// `source`.
pub(super) fn normalize_powershell_missing_comparison_ops(source: &str) -> Option<String> {
    const REPLACEMENTS: [(&[u8], &[u8]); 4] = [
        (b"-cnotin", b"-cmatch"),
        (b"-inotin", b"-imatch"),
        (b"-cin", b"-ceq"),
        (b"-iin", b"-ieq"),
    ];
    let bytes = source.as_bytes();
    let mut out: Option<Vec<u8>> = None;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'-' {
            let prev = i.checked_sub(1).map(|p| bytes[p]);
            if !matches!(prev, Some(b'-' | b'`')) {
                let rest = &bytes[i..];
                if let Some((_, to)) = REPLACEMENTS.iter().find(|(from, _)| {
                    rest.len() >= from.len()
                        && rest[..from.len()].eq_ignore_ascii_case(from)
                        && match &rest[from.len()..] {
                            // A number may touch the operator. Keep `--1` out of the retry.
                            [b'-', b'0'..=b'9', ..] | [b'-', b'.', b'0'..=b'9', ..] => true,
                            [b'-' | b'_' | b':', ..] => false,
                            [b, ..] => b.is_ascii() && !b.is_ascii_alphabetic(),
                            [] => true,
                        }
                }) {
                    let buf = out.get_or_insert_with(|| bytes.to_vec());
                    buf[i..i + to.len()].copy_from_slice(to);
                    i += to.len();
                    continue;
                }
            }
        }
        i += 1;
    }
    out.and_then(|buf| String::from_utf8(buf).ok())
}

pub(crate) fn check_syntax(path: &Path, source: &str) -> SyntaxCheckReport {
    let (clean, _) = strip_utf8_bom(source);
    if clean.len() > MAX_AST_ANALYSIS_BYTES
        || is_jsonc_path(path)
        || is_approximate_dialect_path(path)
    {
        return SyntaxCheckReport::unsupported();
    }
    let Some(lang) = detect_file_lang(path) else {
        return SyntaxCheckReport::unsupported();
    };
    if matches!(lang, FileLang::Vue | FileLang::Svelte) {
        let full_line_index = build_line_index(clean);
        let mut issues = Vec::new();
        for block in extract_sfc_script_blocks(clean) {
            if issues.len() >= MAX_SYNTAX_ISSUES {
                break;
            }
            let Some(tree) = parse_tree_for_lang(block.lang, block.content) else {
                continue;
            };
            let root = tree.root_node();
            if !root.has_error() {
                continue;
            }
            let block_line_index = build_line_index(block.content);
            let before = issues.len();
            collect_syntax_issues(
                root,
                block.lang,
                block.content,
                &block_line_index,
                MAX_SYNTAX_ISSUES,
                &mut issues,
            );
            let first_line_col_shift = full_line_index
                .get(block.line_offset)
                .map_or(0, |l| block.byte_offset.saturating_sub(l.start));
            for issue in &mut issues[before..] {
                if issue.line == 1 {
                    issue.column += first_line_col_shift;
                }
                issue.line += block.line_offset;
                if let Some(orig_row) = issue.line.checked_sub(1) {
                    let full_snip = line_snippet(clean, &full_line_index, orig_row);
                    if !full_snip.is_empty() {
                        issue.snippet = full_snip;
                    }
                }
            }
        }
        return SyntaxCheckReport {
            supported: true,
            issues,
        };
    }

    let Some(tree) = parse_tree_for_lang(lang, clean) else {
        return SyntaxCheckReport::unsupported();
    };
    if !tree.root_node().has_error() {
        return SyntaxCheckReport::clean();
    }

    let root = tree.root_node();
    let line_index = build_line_index(clean);
    let mut issues = Vec::new();
    collect_syntax_issues(
        root,
        lang,
        clean,
        &line_index,
        MAX_SYNTAX_ISSUES,
        &mut issues,
    );

    SyntaxCheckReport {
        supported: true,
        issues,
    }
}
