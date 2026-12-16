//! Prove that the whole-line window used by an edit belongs to one declaration.
use agyrs_core::{
    OutlineSymbol,
    lang::{FileLang, detect_file_lang},
};
use std::ops::Range;
use std::path::Path;
use tree_sitter::Node;

use super::c_oo::c_declarator_name_node;
use super::extract::{
    clean_identifier, for_each_go_value_spec, parse_tree_for_lang, rust_impl_symbol_name,
};
use super::walk::{strip_utf8_bom, unwrap_parens};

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

fn single_go_spec_name<'tree>(spec: Node<'tree>) -> Option<Node<'tree>> {
    let mut nc = spec.walk();
    let mut names = spec
        .children_by_field_name("name", &mut nc)
        .filter(|n| n.kind() == "identifier");
    let name = names.next()?;
    if names.next().is_some() {
        return None;
    }
    Some(name)
}

fn declaration_name<'tree>(node: Node<'tree>) -> Option<Node<'tree>> {
    match node.kind() {
        "export_statement" => {
            let inner = node
                .child_by_field_name("declaration")
                .or_else(|| node.child_by_field_name("value"))?;
            declaration_name(unwrap_parens(inner))
        }
        "ambient_declaration" => {
            let mut c = node.walk();
            let mut inner = node
                .named_children(&mut c)
                .filter(|ch| !matches!(ch.kind(), "comment" | "decorator"));
            let decl = inner.next()?;
            if inner.next().is_some() {
                return None;
            }
            declaration_name(decl)
        }
        "decorated_definition" => declaration_name(node.child_by_field_name("definition")?),
        // In `const a = 1, b = 2` the full line belongs to multiple bindings.
        "lexical_declaration" | "variable_declaration" if node.named_child_count() == 1 => {
            declaration_name(node.named_child(0)?)
        }
        "public_field_definition" | "field_definition" => node
            .child_by_field_name("name")
            .or_else(|| node.child_by_field_name("property")),
        // Go `type Foo struct { ... }` / `type Alias = Bar`: unwrap single-spec `type_declaration`.
        "type_declaration" => {
            let mut c = node.walk();
            let mut specs = node
                .named_children(&mut c)
                .filter(|ch| matches!(ch.kind(), "type_spec" | "type_alias"));
            let spec = specs.next()?;
            if specs.next().is_some() {
                return None;
            }
            declaration_name(spec)
        }
        // Go `const X = 1` / `var Y = 2` / single-spec `const ( X = 1 )`.
        "const_spec" | "var_spec" => single_go_spec_name(node),
        "const_declaration" | "var_declaration" => {
            let mut single_spec: Option<Node<'tree>> = None;
            let mut multiple = false;
            for_each_go_value_spec(node, |spec| {
                if single_spec.is_some() {
                    multiple = true;
                } else {
                    single_spec = Some(spec);
                }
            });
            if multiple {
                return None;
            }
            single_go_spec_name(single_spec?)
        }
        // Python module-level single-identifier assignment `NAME = ...` / `NAME: T = ...`.
        "assignment" => node
            .child_by_field_name("left")
            .filter(|n| n.kind() == "identifier"),
        "expression_statement" if node.named_child_count() == 1 => {
            let inner = node.named_child(0)?;
            (inner.kind() == "assignment")
                .then(|| declaration_name(inner))
                .flatten()
        }
        // C++ `template <...> ...`: unwrap the single templated declaration.
        "template_declaration" => {
            let mut c = node.walk();
            let mut inner = node.named_children(&mut c).filter(|ch| {
                !matches!(
                    ch.kind(),
                    "template_parameter_list" | "requires_clause" | "comment"
                )
            });
            let decl = inner.next()?;
            if inner.next().is_some() {
                return None;
            }
            declaration_name(decl)
        }
        "function_definition" => node
            .child_by_field_name("declarator")
            .and_then(c_declarator_name_node)
            .or_else(|| node.child_by_field_name("name")),
        "type_definition" => c_declarator_name_node(node.child_by_field_name("declarator")?),
        "declaration" | "field_declaration" => {
            if let Some(decl) = node.child_by_field_name("declarator") {
                c_declarator_name_node(decl)
            } else {
                declaration_name(node.child_by_field_name("type")?)
            }
        }
        _ => node.child_by_field_name("name"),
    }
}

fn node_clean_text(node: Node<'_>, source: &str) -> Option<String> {
    let raw = source.get(node.byte_range())?;
    let cleaned = clean_identifier(raw);
    (!cleaned.is_empty()).then_some(cleaned)
}

fn go_method_matches_symbol(node: Node<'_>, source: &str, symbol_name: &str) -> bool {
    let Some(method_node) = node.child_by_field_name("name") else {
        return false;
    };
    let Some(raw_method) = source.get(method_node.byte_range()) else {
        return false;
    };
    let clean_method = clean_identifier(raw_method);
    if raw_method == symbol_name || clean_method == symbol_name {
        return true;
    }
    node.child_by_field_name("receiver")
        .and_then(|r| node_clean_text(r, source))
        .is_some_and(|recv| format!("{recv} {clean_method}") == symbol_name)
}

fn declaration_matches_symbol(
    lang: FileLang,
    declaration: Node<'_>,
    source: &str,
    symbol_name: &str,
) -> bool {
    if lang == FileLang::Rust && declaration.kind() == "impl_item" {
        return rust_impl_symbol_name(declaration, source.as_bytes())
            .is_some_and(|(name, _)| name == symbol_name);
    }
    if lang == FileLang::Go && declaration.kind() == "method_declaration" {
        return go_method_matches_symbol(declaration, source, symbol_name);
    }
    if matches!(
        lang,
        FileLang::TypeScript | FileLang::Tsx | FileLang::JavaScript
    ) && declaration.kind() == "export_statement"
        && symbol_name == "default"
        && declaration_name(declaration).is_none()
    {
        let mut c = declaration.walk();
        if declaration
            .children(&mut c)
            .any(|ch| ch.kind() == "default")
        {
            return true;
        }
    }
    if lang == FileLang::Ruby {
        if declaration.kind() == "singleton_class" {
            return declaration
                .child_by_field_name("value")
                .and_then(|v| node_clean_text(v, source))
                .is_some_and(|v| format!("<< {v}") == symbol_name);
        }
        if declaration.kind() == "singleton_method" {
            let Some(name_str) = declaration
                .child_by_field_name("name")
                .and_then(|n| source.get(n.byte_range()))
            else {
                return false;
            };
            let clean_m = clean_identifier(name_str);
            if name_str == symbol_name || clean_m == symbol_name {
                return true;
            }
            return declaration
                .child_by_field_name("object")
                .and_then(|o| node_clean_text(o, source))
                .is_some_and(|obj| format!("{obj}.{clean_m}") == symbol_name);
        }
    }
    declaration_name(declaration)
        .and_then(|n| source.get(n.byte_range()))
        .is_some_and(|raw| raw == symbol_name || clean_identifier(raw) == symbol_name)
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

fn ts_node_end_matches_range(node: Node<'_>, source: &str, range: &Range<usize>) -> bool {
    node.end_byte() == range.end
        || (matches!(
            node.kind(),
            "public_field_definition"
                | "field_definition"
                | "method_definition"
                | "method_signature"
                | "abstract_method_signature"
                | "export_statement"
        ) && source.get(node.end_byte()..range.end) == Some(";"))
}

// TS/JS/TSX decorators on class members (or preceding sibling decorators on declarations)
// can appear as preceding siblings or direct child nodes of their target declaration. Verify
// both byte endpoints (including trailing `;` on field/signature declarations) and skip only
// error-free decorators/comments so shared-line code is strictly rejected.
fn ts_decorated_declaration<'tree>(
    root: Node<'tree>,
    source: &str,
    range: &Range<usize>,
) -> Option<Node<'tree>> {
    let mut node = root.named_descendant_for_byte_range(range.start, range.start + 1)?;
    if node.kind() != "decorator" || node.start_byte() != range.start {
        return None;
    }
    if let Some(parent) = node.parent()
        && matches!(
            parent.kind(),
            "public_field_definition"
                | "field_definition"
                | "class_declaration"
                | "abstract_class_declaration"
                | "export_statement"
        )
        && parent.start_byte() == range.start
        && ts_node_end_matches_range(parent, source, range)
        && !parent.has_error()
    {
        return Some(parent);
    }
    while matches!(node.kind(), "decorator" | "comment") {
        if node.has_error() || node.end_byte() >= range.end {
            return None;
        }
        node = node.next_sibling()?;
    }
    if !matches!(
        node.kind(),
        "method_definition"
            | "method_signature"
            | "abstract_method_signature"
            | "public_field_definition"
            | "field_definition"
            | "class_declaration"
            | "abstract_class_declaration"
            | "export_statement"
    ) {
        return None;
    }
    (ts_node_end_matches_range(node, source, range) && !node.has_error()).then_some(node)
}

pub(crate) fn owns_complete_lines(
    path: &Path,
    source: &str,
    symbols: &[OutlineSymbol],
    start: usize,
    end: usize,
) -> bool {
    let (source, _) = strip_utf8_bom(source);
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
    let is_ts_js = matches!(
        lang,
        FileLang::TypeScript | FileLang::Tsx | FileLang::JavaScript
    );
    let declaration = if lang == FileLang::Rust
        && let Some(item) = rust_attributed_declaration(tree.root_node(), &range)
    {
        item
    } else if is_ts_js
        && let Some(item) = ts_decorated_declaration(tree.root_node(), source, &range)
    {
        item
    } else if is_ts_js
        && source
            .get(range.start..range.end)
            .is_some_and(|s| s.ends_with(';'))
        && range.end > range.start + 1
        && let Some(cand) = tree
            .root_node()
            .named_descendant_for_byte_range(range.start, range.end - 1)
        && cand.start_byte() == range.start
        && ts_node_end_matches_range(cand, source, &range)
        && !cand.has_error()
    {
        cand
    } else if node.byte_range() == range && !node.has_error() {
        node
    } else {
        return false;
    };
    declaration_matches_symbol(lang, declaration, source, &symbol.name)
}

#[cfg(test)]
mod tests {
    use crate::TreeSitterAstAnalyzer;
    use agyrs_core::AstAnalyzer;
    use std::path::Path;

    #[test]
    fn edit_range_matches_full_go_and_ruby_method_names_and_receivers() {
        let receiver = "Service".repeat(14);
        let method = "perform".repeat(14);
        fn check(file: &str, source: &str, name: &str, range: (usize, usize)) {
            let path = Path::new(file);
            let symbols = TreeSitterAstAnalyzer.extract_symbols_from_str(path, source);
            assert_eq!(
                TreeSitterAstAnalyzer.resolve_symbol_range(name, &symbols, path, source),
                Ok(range),
                "{file}: {symbols:?}"
            );
        }
        check(
            "api.go",
            &format!("package api\nfunc (s *{receiver}) {method}() {{}}\n"),
            &format!("(s *{receiver}) {method}"),
            (2, 2),
        );
        #[cfg(feature = "full")]
        check(
            "api.rb",
            &format!("class {receiver}\n  def {receiver}.{method}\n  end\nend\n"),
            &format!("{receiver}.{method}"),
            (2, 3),
        );
    }
}
