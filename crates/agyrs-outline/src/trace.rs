use crate::ts::extract::{parse_tree_for_lang, rust_is_test_item};
use crate::ts::walk::{MAX_AST_ANALYSIS_BYTES, WalkControl, walk_tree_preorder};
use agyrs_core::lang::{FileLang, detect_file_lang};
use agyrs_core::{CallDispatch, CallFunction, CallGraphFile, CallSite};
use std::path::Path;
use tree_sitter::Node;

const MAX_ENTRIES: usize = 16_384;

fn identifier(mut node: Node<'_>) -> Option<Node<'_>> {
    for _ in 0..16 {
        node = match node.kind() {
            "identifier"
            | "field_identifier"
            | "property_identifier"
            | "type_identifier"
            | "private_property_identifier"
            | "function_name"
            | "command_name"
            | "name"
            | "constant" => return Some(node),
            "field_expression" | "selector_expression" | "field_access" => {
                node.child_by_field_name("field")?
            }
            "member_expression" => node.child_by_field_name("property")?,
            "attribute" => node.child_by_field_name("attribute")?,
            "generic_function" => node.child_by_field_name("function")?,
            "generic_type" => node.child_by_field_name("type")?,
            "generic_name" => node.named_child(0)?,
            "scoped_identifier"
            | "qualified_identifier"
            | "member_access_expression"
            | "template_function" => node.child_by_field_name("name")?,
            "parenthesized_expression" => node.named_child(0)?,
            _ => node.child_by_field_name("declarator")?,
        };
    }
    None
}

fn name(node: Node<'_>, source: &str) -> Option<String> {
    let token = identifier(node)?;
    let text = source.get(token.byte_range())?;
    (!text.is_empty() && text.len() <= 256).then(|| text.to_owned())
}

fn owner(mut node: Node<'_>) -> Option<Node<'_>> {
    for _ in 0..16 {
        node = node.parent()?;
        match node.kind() {
            _ if crate::ts::js::is_js_class_expr(node) => return Some(node),
            "impl_item" | "class_definition" | "struct_declaration" | "trait_item" | "mod_item"
            | "class_specifier" | "struct_specifier" => return Some(node),
            _ => continue,
        }
    }
    None
}

fn is_function(kind: &str) -> bool {
    matches!(
        kind,
        "arrow_function"
            | "function_expression"
            | "closure_expression"
            | "generator_function"
            | "lambda"
            | "lambda_expression"
            | "anonymous_function"
            | "anonymous_method_expression"
            | "func_literal"
            | "function_item"
            | "function_definition"
            | "function_statement"
            | "function_declaration"
            | "method_definition"
            | "method_declaration"
            | "constructor_declaration"
            | "generator_function_declaration"
            | "method"
            | "singleton_method"
            | "local_function_statement"
    )
}

fn function_name(node: Node<'_>) -> Option<Node<'_>> {
    if node.kind() == "function_statement" {
        return node
            .named_children(&mut node.walk())
            .find(|child| child.kind() == "function_name");
    }
    let parent = node.parent()?;
    let target = match parent.kind() {
        "variable_declarator" => parent.child_by_field_name("name"),
        "let_declaration" => parent.child_by_field_name("pattern"),
        "pair" => parent.child_by_field_name("key"),
        "assignment" if node.kind() == "lambda" => parent.child_by_field_name("left"),
        _ => node
            .child_by_field_name("name")
            .or_else(|| node.child_by_field_name("declarator")),
    }?;
    identifier(target)
}

fn simple_receiver(node: Node<'_>, source: &str) -> Option<String> {
    let receiver = node
        .child_by_field_name("object")
        .or_else(|| node.child_by_field_name("value"))
        .or_else(|| node.child_by_field_name("operand"))
        .or_else(|| node.child_by_field_name("expression"))
        .or_else(|| node.child_by_field_name("receiver"))
        .or_else(|| node.child_by_field_name("scope"))?;
    let text = source.get(receiver.byte_range())?;
    // Do not turn a.b.method(), foo().method() or subscripts into static names.
    (!text.is_empty()
        && text.len() <= 256
        && text
            .chars()
            .all(|c| c == '_' || c == '$' || c.is_alphanumeric()))
    .then(|| text.to_owned())
}

fn call_site(node: Node<'_>, source: &str) -> Option<CallSite> {
    call_site_with_target(node, source, std::convert::identity)
}

pub(crate) fn js_call_sites(path: &Path, source: &str) -> Option<Vec<agyrs_core::JsCallSite>> {
    let (source, _) = crate::ts::walk::strip_utf8_bom(source);
    crate::ts::js::call_sites(path, source, MAX_ENTRIES, |node| {
        call_site_with_target(node, source, crate::ts::walk::unwrap_parens)
    })
}

fn call_site_with_target<'tree>(
    node: Node<'tree>,
    source: &str,
    normalize: impl FnOnce(Node<'tree>) -> Node<'tree>,
) -> Option<CallSite> {
    let line = node.start_position().row + 1;
    let mut dispatch = CallDispatch::Direct;
    let mut receiver = None;
    let mut target = match node.kind() {
        "command" => {
            if let Some((byte_column0, name)) =
                crate::ts::powershell::command_site(node, source.as_bytes())
                && name.len() <= 256
            {
                return Some(CallSite {
                    name: name.to_owned(),
                    qualifier: None,
                    receiver: None,
                    via_closure: false,
                    line,
                    byte_column0,
                    dispatch,
                });
            }
            None
        }
        "macro_invocation" => {
            dispatch = CallDispatch::Macro;
            node.child_by_field_name("macro")
        }
        "method_invocation" if node.child_by_field_name("object").is_none() => {
            node.child_by_field_name("name")
        }
        "method_invocation" | "member_call_expression" | "scoped_call_expression" => {
            dispatch = CallDispatch::Dynamic;
            receiver = simple_receiver(node, source);
            node.child_by_field_name("name")
        }
        "call" if node.child_by_field_name("method").is_some() => {
            if node.child_by_field_name("receiver").is_some() {
                dispatch = CallDispatch::Dynamic;
                receiver = simple_receiver(node, source);
            }
            node.child_by_field_name("method")
        }
        "new_expression" | "object_creation_expression" => {
            dispatch = CallDispatch::Constructor;
            node.child_by_field_name("constructor")
                .or_else(|| node.child_by_field_name("type"))
        }
        "call_expression" | "call" | "invocation_expression" | "function_call_expression" => {
            node.child_by_field_name("function")
        }
        _ => return None,
    };
    if let Some(generic) = target.filter(|target| target.kind() == "generic_function") {
        target = generic.child_by_field_name("function");
    }
    let target = target.map(normalize);
    let mut qualifier = None;
    if let Some(target) = target {
        match target.kind() {
            "member_expression"
            | "field_expression"
            | "attribute"
            | "selector_expression"
            | "member_access_expression" => {
                if dispatch != CallDispatch::Constructor {
                    dispatch = CallDispatch::Dynamic;
                }
                receiver = simple_receiver(target, source);
                if dispatch == CallDispatch::Constructor && receiver.is_none() {
                    // A computed chain such as new registry.group.Type() is not a bare Type().
                    dispatch = CallDispatch::Dynamic;
                }
            }
            "scoped_identifier" | "qualified_identifier" => {
                qualifier = target
                    .child_by_field_name("path")
                    .or_else(|| target.child_by_field_name("scope"))
                    .and_then(|path| {
                        if target.kind() == "scoped_identifier"
                            && path.byte_range().len() <= 256
                            && crate::ts::imports::is_pure_rust_scoped_path(path)
                        {
                            Some(source.get(path.byte_range())?.split_whitespace().collect())
                        } else {
                            name(path, source)
                        }
                    });
            }
            _ => {}
        }
    }
    let name = target
        .and_then(|target| name(target, source))
        .unwrap_or_else(|| {
            dispatch = CallDispatch::Dynamic;
            String::new()
        });
    Some(CallSite {
        name,
        qualifier,
        receiver,
        via_closure: false,
        line,
        byte_column0: node.start_position().column,
        dispatch,
    })
}

fn local_scope(node: Node<'_>) -> Option<std::ops::Range<(usize, usize)>> {
    let declaration = node.parent()?;
    let block = match declaration.kind() {
        "let_declaration" => declaration.parent()?,
        "variable_declarator" => declaration.parent()?.parent()?,
        _ => return None,
    };
    if !matches!(block.kind(), "block" | "statement_block") {
        return None;
    }
    let start = declaration.end_position();
    let end = block.end_position();
    Some((start.row + 1, start.column)..(end.row + 1, end.column))
}

pub(crate) fn extract(path: &Path, source: &str) -> Option<CallGraphFile> {
    extract_with_imports(path, source, None)
}

pub(crate) fn extract_with_imports(
    path: &Path,
    source: &str,
    imports: Option<&mut Vec<agyrs_core::ImportedModule>>,
) -> Option<CallGraphFile> {
    let language = detect_file_lang(path)?;
    if !language.is_executable_code() || source.len() > MAX_AST_ANALYSIS_BYTES {
        return None;
    }
    let tree = parse_tree_for_lang(language, source)?;
    if let Some(imports) = imports
        && crate::ts::imports::source_may_have_imports(language, source)
    {
        *imports = crate::ts::imports::collect_imports_from_root(
            language,
            tree.root_node(),
            source.as_bytes(),
        );
    }
    let mut file = CallGraphFile {
        partial: tree.root_node().has_error(),
        ..Default::default()
    };
    let mut enclosing: Vec<(usize, Option<usize>, bool)> = Vec::new();
    let mut test_until = 0;
    let mut entries = 0;
    walk_tree_preorder(tree.root_node(), |node| {
        if entries >= MAX_ENTRIES {
            file.partial = true;
            return WalkControl::Stop;
        }
        if !node.is_named() {
            return WalkControl::SkipChildren;
        }
        while enclosing
            .last()
            .is_some_and(|(end, _, _)| *end <= node.start_byte())
        {
            enclosing.pop();
        }
        if language == FileLang::Rust
            && node.start_byte() >= test_until
            && matches!(
                node.kind(),
                "mod_item" | "impl_item" | "function_item" | "trait_item"
            )
            && rust_is_test_item(node, source.as_bytes())
        {
            test_until = node.end_byte();
        }
        if is_function(node.kind()) {
            let Some((token, function_label)) =
                function_name(node).and_then(|token| Some((token, name(token, source)?)))
            else {
                let caller = enclosing.last().and_then(|&(_, index, _)| index);
                // An anonymous top-level callback has no named caller. Nested ones
                // belong to the nearest named function, with deferred execution.
                file.partial |= caller.is_none();
                enclosing.push((node.end_byte(), caller, true));
                return WalkControl::Continue;
            };
            let pos = token.start_position();
            enclosing.push((node.end_byte(), Some(file.functions.len()), false));
            let container = owner(node);
            let module_scope =
                container
                    .filter(|parent| parent.kind() == "mod_item")
                    .map(|parent| {
                        let start = parent.start_position();
                        let end = parent.end_position();
                        (start.row + 1, start.column)..(end.row + 1, end.column)
                    });
            let owner = container.and_then(|parent| {
                let field = if parent.kind() == "impl_item" {
                    "type"
                } else {
                    "name"
                };
                name(parent.child_by_field_name(field)?, source)
            });
            file.functions.push(CallFunction {
                name: function_label,
                owner,
                in_test: node.start_byte() < test_until,
                module_scope,
                line: pos.row + 1,
                byte_column0: pos.column,
                local_scope: local_scope(node),
                calls: Vec::new(),
            });
            entries += 1;
        } else if let Some(&(_, Some(index), via_closure)) = enclosing.last()
            && let Some(mut site) = call_site(node, source)
        {
            site.via_closure = via_closure;
            file.functions[index].calls.push(site);
            entries += 1;
        } else if language == FileLang::PowerShell
            && enclosing.is_empty()
            && let Some(site) = call_site(node, source)
        {
            file.module_calls.push(site);
            entries += 1;
        }
        WalkControl::Continue
    });
    Some(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TreeSitterAstAnalyzer;
    use agyrs_core::AstAnalyzer;

    #[test]
    fn js_call_sites_keep_each_call_and_count_only_simple_arguments() {
        let source = r#"function greet(name) { return "ignored()" } // greet()
"中"; greet(); api.greet(name, /* comma */ "x,y", 1, true, null,);
run(() => greet(other()));
function nested() { greet(...xs); greet({ x }); greet(/* nothing */); }"#;
        for path in ["a.js", "a.ts", "a.tsx"] {
            let calls = TreeSitterAstAnalyzer
                .js_call_sites(Path::new(path), source)
                .unwrap();
            let actual = calls
                .iter()
                .map(|(site, count)| {
                    (
                        site.name.as_str(),
                        site.receiver.as_deref(),
                        site.line,
                        site.byte_column0,
                        *count,
                    )
                })
                .collect::<Vec<_>>();
            assert_eq!(
                actual,
                [
                    ("greet", None, 2, 7, Some(0)),
                    ("greet", Some("api"), 2, 16, Some(5)),
                    ("run", None, 3, 0, None),
                    ("greet", None, 3, 10, None),
                    ("other", None, 3, 16, Some(0)),
                    ("greet", None, 4, 20, None),
                    ("greet", None, 4, 34, None),
                    ("greet", None, 4, 48, Some(0)),
                ],
                "{path}"
            );
        }
    }

    #[test]
    fn js_call_columns_ignore_bom_and_count_utf8_bytes() {
        let calls = TreeSitterAstAnalyzer
            .js_call_sites(Path::new("a.ts"), "\u{feff}'中'; greet();")
            .unwrap();
        assert_eq!(calls[0].0.byte_column0, "'中'; ".len());
    }

    #[test]
    fn js_call_sites_filter_shadowed_aliases_and_receivers_by_scope() {
        let source = r#"import { greet as hi } from './api';
import * as api from './api';
function run(hi) { hi(); api.greet(); }
{ api.greet(); let api; } hi();
const wrap = api => api.greet();
api.greet();"#;
        for path in ["a.js", "a.ts", "a.tsx"] {
            let calls = TreeSitterAstAnalyzer
                .js_call_sites(Path::new(path), source)
                .unwrap();
            assert_eq!(
                calls
                    .iter()
                    .map(|(site, _)| (site.line, site.name.as_str()))
                    .collect::<Vec<_>>(),
                [(3, "greet"), (4, "hi"), (6, "greet")],
                "{path}"
            );
        }
    }

    #[test]
    fn js_call_sites_separate_shadowed_bindings_from_member_names() {
        let source = r#"function run(greet, api) {
            (api.greet)(); (greet)(); other.group.greet(); new other.Greet();
        }"#;
        let calls = TreeSitterAstAnalyzer
            .js_call_sites(Path::new("a.ts"), source)
            .unwrap();
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert_eq!(calls[0].0.dispatch, CallDispatch::Dynamic);
        assert_eq!(calls[0].0.name, "greet");
        assert_eq!(calls[1].0.dispatch, CallDispatch::Constructor);
        assert_eq!(calls[1].0.receiver.as_deref(), Some("other"));
    }

    #[test]
    fn js_call_sites_distinguish_no_calls_from_unavailable_or_over_budget() {
        let calls =
            |path: &str, source: &str| TreeSitterAstAnalyzer.js_call_sites(Path::new(path), source);
        assert_eq!(calls("a.ts", "declare function f(): void;"), Some(vec![]));
        assert!(calls("a.rs", "f();").is_none());
        assert!(calls("a.js", "f(").is_none());
        assert_eq!(
            calls("a.js", &"f();".repeat(MAX_ENTRIES)).unwrap().len(),
            MAX_ENTRIES
        );
        assert!(calls("a.js", &"f();".repeat(MAX_ENTRIES + 1)).is_none());
    }

    #[test]
    fn trace_excludes_strings_refs_comments_and_nested_bodies() {
        let src = r#"fn outer() { fn inner() { call(); } let f = unused; let s="ignored()"; outer(); /* comment() */ println!("x"); x.run(); Foo::make(); }"#;
        let file = extract(Path::new("lib.rs"), src).unwrap();
        assert!(!file.partial);
        let calls = &file.functions[0].calls;
        assert_eq!(calls.len(), 4, "{file:?}");
        assert_eq!(calls[0].name, "outer");
        assert_eq!(calls[1].dispatch, CallDispatch::Macro);
        assert_eq!(calls[2].dispatch, CallDispatch::Dynamic);
        assert_eq!(calls[3].qualifier.as_deref(), Some("Foo"));
        assert_eq!(file.functions[1].calls[0].name, "call");
    }

    #[test]
    fn trace_marks_anonymous_closures_and_separates_named_functions() {
        for (path, source) in [
            (
                "demo.js",
                "function outer(){ const named = () => local(); return () => leaf() }",
            ),
            (
                "demo.js",
                "function outer(){ const named = function(){ local() }; return function(){ leaf() } }",
            ),
            (
                "demo.py",
                "def outer():\n    named = lambda: local()\n    return lambda: leaf()",
            ),
            (
                "demo.rs",
                "fn outer() { let named = || local(); || leaf() }",
            ),
        ] {
            let file = extract(Path::new(path), source).unwrap();
            assert!(!file.partial, "{path}: {file:?}");
            assert_eq!(file.functions.len(), 2, "{path}: {file:?}");
            let deferred = &file.functions[0].calls;
            assert_eq!(deferred.len(), 1, "{path}: {file:?}");
            assert_eq!(deferred[0].name, "leaf");
            assert!(deferred[0].via_closure);
            assert_eq!(file.functions[1].name, "named");
            assert_eq!(file.functions[1].calls[0].name, "local");
            assert!(!file.functions[1].calls[0].via_closure);
        }
        let unowned = extract(Path::new("app.js"), "setTimeout(() => work(), 5)").unwrap();
        assert!(unowned.partial && unowned.functions.is_empty());
    }

    #[test]
    fn receiver_and_deferred_scope_do_not_leak_to_neighbors() {
        let src = "class A { run() { this.a(); wrap(() => () => this.b()); new B(); x.y.c(); } }";
        let file = extract(Path::new("demo.ts"), src).unwrap();
        let abstract_src = format!("abstract {src}");
        let abstract_file = extract(Path::new("demo.ts"), &abstract_src).unwrap();
        assert_eq!(abstract_file.functions[0].owner.as_deref(), Some("A"));
        assert_eq!(
            abstract_file.functions[0].calls[0].receiver.as_deref(),
            Some("this")
        );
        let calls = &file.functions[0].calls;
        assert_eq!(calls.len(), 5);
        assert_eq!(calls[0].receiver.as_deref(), Some("this"));
        assert_eq!(calls[2].receiver.as_deref(), Some("this"));
        assert!(calls[2].via_closure);
        assert_eq!(calls[3].name, "B");
        assert!(!calls[3].via_closure);
        assert_eq!(calls[4].dispatch, CallDispatch::Dynamic);
        assert!(calls[4].receiver.is_none());
    }

    #[test]
    fn trace_distinguishes_implicit_and_explicit_receivers() {
        fn check(path: &str, source: &str) {
            let file = extract(Path::new(path), source).unwrap();
            let calls = &file.functions[0].calls;
            assert_eq!(calls[0].dispatch, CallDispatch::Direct, "{path}: {file:?}");
            assert_eq!(calls[1].dispatch, CallDispatch::Dynamic, "{path}: {file:?}");
        }
        check(
            "demo.java",
            "class Main { void root() { next(); obj.next(); } }",
        );
        check("demo.rb", "def root\n  next_fn()\n  obj.next_fn()\nend");
    }

    #[test]
    fn trace_extracts_calls_across_grammars() {
        for (path, source) in [
            ("demo.ts", "const root = () => next();"),
            ("demo.py", "def root():\n    next()"),
            ("demo.c", "void root() { next(); }"),
            ("demo.go", "package demo\nfunc root() { next() }\n"),
            ("demo.java", "class Main { void root() { next(); } }"),
            ("demo.cs", "class Main { void root() { next(); } }"),
            ("demo.php", "<?php function root() { next(); }"),
            ("demo.rb", "def root\n  next_fn()\nend"),
            ("demo.ps1", "function root { next-function }"),
        ] {
            let file = extract(Path::new(path), source).unwrap();
            assert_eq!(file.functions.len(), 1, "{path}: {file:?}");
            let function = &file.functions[0];
            assert_eq!(function.name, "root", "{path}: {file:?}");
            assert_eq!(function.calls.len(), 1, "{path}: {file:?}");
            assert!(
                function.calls[0].name.starts_with("next"),
                "{path}: {file:?}"
            );
        }
    }
}
