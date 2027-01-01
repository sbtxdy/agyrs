//! JS/TS test discovery for scripts in test directories without explicit test names.

use super::extract::strip_quotes;
use super::js::{has_direct_anon_token, is_js_class_expr, is_js_fn_expr, js_tree};
use super::walk::{WalkControl, strip_utf8_bom, unwrap_parens, walk_tree_preorder};
use std::collections::HashSet;
use std::path::Path;
use tree_sitter::Node;

/// Test helpers often contain assertions inside exported functions or classes. Only
/// inspect code executed by loading the module itself, including top-level runners.
pub(crate) fn has_test_entrypoint(path: &Path, source: &str) -> bool {
    let (source, _) = strip_utf8_bom(source);
    let Some(tree) = js_tree(path, source) else {
        return false;
    };
    let root = tree.root_node();
    let bindings = module_bindings(root, source);
    has_checks(root, source, &bindings.runners, bindings.main_body)
}

fn has_checks(
    root: Node<'_>,
    source: &str,
    runners: &HashSet<&str>,
    mut main_body: Option<Node<'_>>,
) -> bool {
    let mut found = false;
    walk_tree_preorder(root, |node| {
        if (is_js_fn_expr(node) && !is_immediately_invoked(node))
            || is_js_class_expr(node)
            || matches!(
                node.kind(),
                "function_declaration" | "generator_function_declaration" | "method_definition"
            )
        {
            return WalkControl::SkipChildren;
        }
        if node.kind() == "call_expression"
            && let Some(callee) = node.child_by_field_name("function").map(unwrap_parens)
        {
            // A CLI guard or main() alone is insufficient. Inspect an invoked
            // local main once, without following arbitrary calls or recursion.
            found = if callee.kind() == "identifier" && &source[callee.byte_range()] == "main" {
                main_body
                    .take()
                    .is_some_and(|body| has_checks(body, source, runners, None))
            } else {
                is_check_call(node, callee, source, runners)
            };
            if found {
                return WalkControl::Stop;
            }
        }
        WalkControl::Continue
    });
    found
}

#[derive(Default)]
struct TestBindings<'tree, 'src> {
    runners: HashSet<&'src str>,
    main_body: Option<Node<'tree>>,
}

fn module_bindings<'tree, 'src>(root: Node<'tree>, source: &'src str) -> TestBindings<'tree, 'src> {
    let text = |n: Node<'_>| &source[n.byte_range()];
    let is_runner = |n: Node<'_>| {
        matches!(
            strip_quotes(text(n)),
            "node:test" | "vitest" | "bun:test" | "@jest/globals"
        )
    };
    let mut bindings = TestBindings::default();
    for stmt in root.named_children(&mut root.walk()) {
        match stmt.kind() {
            "function_declaration"
                if stmt.child_by_field_name("name").map(text) == Some("main") =>
            {
                bindings.main_body = stmt.child_by_field_name("body");
            }
            "import_statement"
                if stmt.child_by_field_name("source").is_some_and(is_runner)
                    && !has_direct_anon_token(stmt, "type") =>
            {
                walk_tree_preorder(stmt, |node| {
                    if node.kind() == "identifier"
                        && node.parent().is_some_and(|parent| {
                            matches!(parent.kind(), "namespace_import" | "import_clause")
                        })
                    {
                        bindings.runners.insert(text(node));
                    }
                    WalkControl::Continue
                });
            }
            "lexical_declaration" | "variable_declaration" => {
                for decl in stmt.named_children(&mut stmt.walk()) {
                    let (Some(name), Some(value)) = (
                        decl.child_by_field_name("name")
                            .filter(|n| n.kind() == "identifier"),
                        decl.child_by_field_name("value").map(unwrap_parens),
                    ) else {
                        continue;
                    };
                    if text(name) == "main" && is_js_fn_expr(value) {
                        bindings.main_body = value.child_by_field_name("body");
                    } else if value.kind() == "call_expression"
                        && value.child_by_field_name("function").map(text) == Some("require")
                        && let Some(args) = value.child_by_field_name("arguments")
                        && args.named_child(0).is_some_and(is_runner)
                    {
                        bindings.runners.insert(text(name));
                    }
                }
            }
            _ => {}
        }
    }
    bindings
}

fn is_immediately_invoked(mut expr: Node<'_>) -> bool {
    while let Some(parent) = expr.parent() {
        if parent.kind() != "parenthesized_expression" {
            return parent.kind() == "call_expression"
                && parent.child_by_field_name("function") == Some(expr);
        }
        expr = parent;
    }
    false
}

/// A method named `test` may just be RegExp.test(input). Look for a test
/// callback, either inline or passed by name after a test title.
fn has_test_callback(call: Node<'_>) -> bool {
    let Some(args) = call.child_by_field_name("arguments") else {
        return false;
    };
    let mut cursor = args.walk();
    let mut args = args
        .named_children(&mut cursor)
        .filter(|arg| arg.kind() != "comment")
        .map(unwrap_parens);
    let Some(first) = args.next() else {
        return false;
    };
    let Some(last) = args.last() else {
        return is_js_fn_expr(first);
    };
    is_js_fn_expr(last) || matches!(last.kind(), "identifier" | "member_expression")
}

fn is_check_call(call: Node<'_>, callee: Node<'_>, source: &str, runners: &HashSet<&str>) -> bool {
    let text = callee.utf8_text(source.as_bytes()).unwrap_or("");
    let is_test_api = |name: &str| {
        matches!(
            name.trim(),
            "test" | "it" | "suite" | "describe" | "assert" | "expect"
        )
    };
    match callee.kind() {
        "identifier" => is_test_api(text) || text == "runTests",
        "member_expression" => {
            let property = callee
                .child_by_field_name("property")
                .and_then(|p| p.utf8_text(source.as_bytes()).ok());
            if property == Some("test") {
                // A test module can also receive a single named callback.
                return callee
                    .child_by_field_name("object")
                    .is_some_and(|obj| runners.contains(&source[obj.byte_range()]))
                    || has_test_callback(call);
            }
            text.split('.').next().is_some_and(is_test_api) || property.is_some_and(is_test_api)
        }
        _ => false,
    }
}
