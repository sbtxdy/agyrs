//! Prove that the whole-line window used by an edit belongs to one declaration.
use agyrs_core::{
    OutlineSymbol,
    lang::{FileLang, detect_file_lang},
};
use std::ops::Range;
use std::path::Path;
use tree_sitter::Node;

use super::extract::parse_tree_for_lang;

fn trimmed_line_range(source: &str, start: usize, end: usize) -> Option<Range<usize>> {
    let mut offset = 0;
    let mut lines = source.split_inclusive('\n');
    for line in lines.by_ref().take(start.checked_sub(1)?) {
        offset += line.len();
    }
    let len: usize = lines
        .take(end.checked_sub(start)?.checked_add(1)?)
        .map(str::len)
        .sum();
    let body = source.get(offset..offset + len)?;
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lo = offset + body.len() - body.trim_start().len();
    Some(lo..lo + trimmed.len())
}

fn find_symbols_on_range<'a>(
    symbols: &'a [OutlineSymbol],
    start: usize,
    end: usize,
    found: &mut Vec<&'a OutlineSymbol>,
) {
    for symbol in symbols {
        if found.len() > 1 {
            return;
        }
        if symbol.start_line == start && symbol.end_line == end {
            found.push(symbol);
        }
        find_symbols_on_range(&symbol.children, start, end, found);
    }
}

fn declaration_name<'tree>(node: Node<'tree>) -> Option<Node<'tree>> {
    if let Some(name) = node.child_by_field_name("name") {
        return Some(name);
    }
    match node.kind() {
        "export_statement" => declaration_name(node.child_by_field_name("declaration")?),
        "decorated_definition" => declaration_name(node.child_by_field_name("definition")?),
        // In `const a = 1, b = 2` the full line belongs to multiple bindings.
        "lexical_declaration" | "variable_declaration" if node.named_child_count() == 1 => {
            declaration_name(node.named_child(0)?)
        }
        "function_definition" => node
            .child_by_field_name("declarator")?
            .child_by_field_name("declarator"),
        _ => None,
    }
}

// Rust outer attributes are siblings of their declaration. Check both byte
// endpoints so code sharing either boundary line cannot enter the edit scope.
fn rust_attributed_declaration<'tree>(
    root: Node<'tree>,
    range: &Range<usize>,
) -> Option<Node<'tree>> {
    let mut node = root.named_descendant_for_byte_range(range.start, range.start + 1)?;
    if node.kind() != "attribute_item" || node.start_byte() != range.start {
        return None;
    }
    while matches!(
        node.kind(),
        "attribute_item" | "line_comment" | "block_comment"
    ) {
        if node.has_error() || node.end_byte() >= range.end {
            return None;
        }
        node = node.next_sibling()?;
    }
    (node.end_byte() == range.end && !node.has_error()).then_some(node)
}

pub(crate) fn owns_complete_lines(
    path: &Path,
    source: &str,
    symbols: &[OutlineSymbol],
    start: usize,
    end: usize,
) -> bool {
    let mut owners = Vec::new();
    find_symbols_on_range(symbols, start, end, &mut owners);
    let [symbol] = owners.as_slice() else {
        return false;
    };
    let Some(range) = trimmed_line_range(source, start, end) else {
        return false;
    };
    let Some(lang) = detect_file_lang(path) else {
        return false;
    };
    let Some(tree) = parse_tree_for_lang(lang, source) else {
        return false;
    };
    let Some(node) = tree
        .root_node()
        .named_descendant_for_byte_range(range.start, range.end)
    else {
        return false;
    };
    let declaration = if lang == FileLang::Rust
        && let Some(item) = rust_attributed_declaration(tree.root_node(), &range)
    {
        item
    } else if node.byte_range() == range && !node.has_error() {
        node
    } else {
        return false;
    };
    declaration_name(declaration)
        .and_then(|n| source.get(n.byte_range()))
        .is_some_and(|name| name == symbol.name)
}
