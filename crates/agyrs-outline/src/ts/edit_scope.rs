//! Prove that the whole-line window used by an edit belongs to one declaration.
use agyrs_core::{
    OutlineSymbol, SymbolRangeKind,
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

fn ts_line_directive(comment: &str) -> bool {
    let marker = if comment.starts_with("//") {
        comment.trim_start_matches('/')
    } else if comment.starts_with("/*") {
        // The final line must start with an unbroken run of comment markers,
        // optional whitespace and the directive. "/* * @ts-ignore */" is prose.
        comment
            .rsplit('\n')
            .next()
            .unwrap_or("")
            .trim_start()
            .trim_start_matches(['/', '*'])
    } else {
        return false;
    };
    let marker = marker.trim_start();
    marker.starts_with("@ts-expect-error") || marker.starts_with("@ts-ignore")
}

// Moving code ahead of a file pragma can disable checking for the whole file.
fn ts_header_directive(line: &str) -> bool {
    let Some(comment) = line.trim_start().strip_prefix("//") else {
        return false;
    };
    let marker = comment.strip_prefix('/').unwrap_or(comment).trim_start();
    if comment.starts_with('/') && marker.starts_with('<') {
        return true;
    }
    let name = marker
        .split(|ch: char| !ch.is_ascii_alphanumeric() && !matches!(ch, '@' | '-'))
        .next()
        .unwrap_or_default();
    name.starts_with("@ts-check") || name.starts_with("@ts-nocheck")
}

// A block directive can suppress the next line even when code or another
// block comment follows it on the same line. Confirm markers against the AST
// so strings and comments mentioning a directive are not treated as active.
fn ts_inline_directive(root: Node<'_>, source: &str, end: usize) -> bool {
    let line = source[..end].rsplit('\n').next().unwrap_or_default();
    line.match_indices("@ts-").any(|(offset, marker)| {
        let pos = end - line.len() + offset;
        root.named_descendant_for_byte_range(pos, pos + marker.len())
            .is_some_and(|node| {
                node.kind() == "comment" && ts_line_directive(&source[node.byte_range()])
            })
    })
}

fn leading_start(
    root: Node<'_>,
    mut node: Node<'_>,
    source: &str,
    range: &Range<usize>,
    lang: FileLang,
    kind: SymbolRangeKind,
) -> Option<usize> {
    // The first attribute or decorator can be a sibling of the declaration.
    while node.start_byte() > range.start {
        node = node.prev_sibling()?;
    }
    let mut start = node.start_byte();
    let mut line = node.start_position().row + 1;
    while let Some(comment) = node.prev_sibling() {
        node = comment;
        let raw = source.get(comment.byte_range())?;
        let attached = match (lang, comment.kind()) {
            (FileLang::Rust, "line_comment" | "block_comment") => {
                comment.child_by_field_name("outer").is_some()
            }
            (FileLang::Rust, _) => break,
            (_, "comment") if ts_line_directive(raw) || raw.starts_with("/**") => true,
            (_, "comment") if raw.starts_with("//") => false,
            _ if ts_inline_directive(root, source, comment.end_byte()) => return None,
            _ => break,
        };
        if attached {
            // All intervening siblings were comments. Insertion preserves them,
            // but deletion would swallow them. Shared lines are unsafe for both.
            let prefix = source[..comment.start_byte()].rsplit('\n').next()?;
            let gap = source.get(comment.end_byte()..start)?;
            if !prefix.trim().is_empty()
                || (kind == SymbolRangeKind::Delete && !gap.trim().is_empty())
                || (lang != FileLang::Rust && gap.lines().any(ts_header_directive))
            {
                return None;
            }
            start = comment.start_byte();
            line = comment.start_position().row + 1;
        }
    }
    Some(line)
}

#[cfg(test)]
pub(crate) fn owns_complete_lines(
    path: &Path,
    source: &str,
    symbols: &[OutlineSymbol],
    start: usize,
    end: usize,
) -> bool {
    owned_start(
        path,
        source,
        symbols,
        start,
        end,
        SymbolRangeKind::Declaration,
    )
    .is_some()
}

pub(crate) fn owned_start(
    path: &Path,
    source: &str,
    symbols: &[OutlineSymbol],
    start: usize,
    end: usize,
    kind: SymbolRangeKind,
) -> Option<usize> {
    let (source, _) = strip_utf8_bom(source);
    let mut owners = Vec::new();
    find_symbols_on_range(symbols, start, end, &mut owners);
    let [symbol] = owners.as_slice() else {
        return None;
    };
    let range = trimmed_line_range(source, start, end)?;
    let lang = detect_file_lang(path)?;
    let tree = parse_tree_for_lang(lang, source)?;
    let node = tree
        .root_node()
        .named_descendant_for_byte_range(range.start, range.end)?;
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
        return None;
    };
    if !declaration_matches_symbol(lang, declaration, source, &symbol.name) {
        return None;
    }
    if kind == SymbolRangeKind::InsertAfter
        && is_ts_js
        && ts_inline_directive(tree.root_node(), source, range.end)
    {
        return None;
    }
    if matches!(
        kind,
        SymbolRangeKind::Delete | SymbolRangeKind::InsertBefore
    ) && (lang == FileLang::Rust || is_ts_js)
    {
        leading_start(tree.root_node(), declaration, source, &range, lang, kind)
    } else {
        Some(start)
    }
}

#[cfg(test)]
mod tests {
    use crate::TreeSitterAstAnalyzer;
    use agyrs_core::{AstAnalyzer, SymbolRangeKind};
    use std::path::Path;

    #[test]
    fn ts_directive_recognition_matches_the_compiler_comment_prefix() {
        for active in [
            "//// @ts-ignore",
            "/* @ts-ignore */",
            "/* note\n // @ts-expect-error */",
        ] {
            assert!(super::ts_line_directive(active), "{active}");
        }
        for ordinary in [
            "// note @ts-ignore",
            "/* * @ts-ignore */",
            "/* @ts-ignore\n */",
        ] {
            assert!(!super::ts_line_directive(ordinary), "{ordinary}");
        }
        assert!(super::ts_header_directive("// @ts-check1"));
        assert!(super::ts_header_directive("// @ts-nocheck1"));
        assert!(!super::ts_header_directive("// mentions @ts-check1"));
    }

    #[test]
    fn insertion_before_does_not_take_jsdoc_from_the_original_declaration() {
        let path = Path::new("api.ts");
        let source = "/** @internal */\nexport class Existing {}";
        let symbols = TreeSitterAstAnalyzer.extract_symbols_from_str(path, source);
        assert_eq!(
            TreeSitterAstAnalyzer.resolve_symbol_edit_range(
                "Existing",
                &symbols,
                path,
                source,
                SymbolRangeKind::InsertBefore,
            ),
            Ok((1, 2))
        );
    }

    #[test]
    fn insertion_preserves_comments_that_deletion_cannot_safely_remove() {
        for (file, source) in [
            (
                "api.tsx",
                "const kept = '/* @ts-ignore */';\n// @ts-ignore\n// why\nexport const item = 1;",
            ),
            (
                "api.js",
                "// @ts-check\n/* @ts-expect-error */\n// why\nexport const item = 1;",
            ),
            (
                "lib.rs",
                "//! module\n/// outer docs\n// why\npub fn item() {}",
            ),
        ] {
            let path = Path::new(file);
            let symbols = TreeSitterAstAnalyzer.extract_symbols_from_str(path, source);
            let range = |kind| {
                TreeSitterAstAnalyzer
                    .resolve_symbol_edit_range("item", &symbols, path, source, kind)
            };
            assert_eq!(range(SymbolRangeKind::InsertBefore), Ok((2, 4)), "{file}");
            assert_eq!(range(SymbolRangeKind::Declaration), Ok((4, 4)), "{file}");
            assert!(range(SymbolRangeKind::Delete).is_err(), "{file}");
        }
    }

    #[test]
    fn insertion_rejects_a_shared_directive_or_an_intervening_file_pragma() {
        let path = Path::new("api.js");
        for prefix in [
            "const kept = 1; // @ts-ignore",
            "/* @ts-ignore */ const kept = 1;",
            "/* @ts-ignore */ /* trailing comment */",
            "// @ts-ignore\n// @ts-check",
            "// @ts-ignore\n/// <reference path=\"dep.d.ts\" />",
        ] {
            let source = format!("{prefix}\nexport const item = 1;");
            let symbols = TreeSitterAstAnalyzer.extract_symbols_from_str(path, &source);
            let result = TreeSitterAstAnalyzer.resolve_symbol_edit_range(
                "item",
                &symbols,
                path,
                &source,
                SymbolRangeKind::InsertBefore,
            );
            assert!(result.unwrap_err().contains("boundary"), "{prefix}");
        }
    }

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
        check(
            "api.rb",
            &format!("class {receiver}\n  def {receiver}.{method}\n  end\nend\n"),
            &format!("{receiver}.{method}"),
            (2, 3),
        );
    }
}
