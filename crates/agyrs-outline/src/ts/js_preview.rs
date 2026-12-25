//! Request-local ESM bindings and edited call spans for joint previews.
use super::extract::{parse_tree_for_lang, strip_quotes};
use super::imports::collect_ts_js_imports;
use super::js::{call_sites, has_direct_anon_token, visit_pattern};
use super::walk::{MAX_AST_ANALYSIS_BYTES, strip_utf8_bom};
use crate::sfc::{SfcScriptBlock, attr_has_word, extract_sfc_script_blocks};
use agyrs_core::lang::{FileLang, detect_file_lang};
use agyrs_core::{JsBinding, JsPreview};
use std::collections::HashMap;
use std::path::Path;
use tree_sitter::Node;

pub(crate) fn extract<'a>(
    path: &Path,
    source: &'a str,
    with_calls: bool,
    call_limit: usize,
    extract_call: impl Fn(Node<'_>, &str) -> Option<agyrs_core::CallSite>,
) -> Option<JsPreview<'a>> {
    let (source, _) = strip_utf8_bom(source);
    if source.len() > MAX_AST_ANALYSIS_BYTES {
        return None;
    }
    let lang = detect_file_lang(path)?;
    let blocks = match lang {
        FileLang::Vue | FileLang::Svelte => extract_sfc_script_blocks(source),
        lang @ (FileLang::TypeScript | FileLang::Tsx | FileLang::JavaScript) => {
            vec![SfcScriptBlock {
                lang,
                raw_attrs: "",
                content: source,
                byte_offset: 0,
                line_offset: 0,
            }]
        }
        _ => return None,
    };
    let mut out = JsPreview {
        calls: with_calls.then(Vec::new),
        ..Default::default()
    };
    for block in blocks {
        let tree = parse_tree_for_lang(block.lang, block.content)?;
        let root = tree.root_node();
        if root.has_error()
            && root.children(&mut root.walk()).any(|stmt| {
                stmt.has_error() && !super::syntax::is_type_star(stmt, block.lang, block.content)
            })
        {
            return None;
        }
        collect_ts_js_imports(
            root,
            block.content.as_bytes(),
            block.lang,
            block.line_offset,
            &mut out.imports,
        );
        // Module bindings are visible inside an instance, never the other way around.
        // The module script can follow the instance script in the source.
        let instance = match lang {
            FileLang::Svelte => !attr_has_word(block.raw_attrs, "module"),
            FileLang::Vue => attr_has_word(block.raw_attrs, "setup"),
            _ => false,
        };
        let mut scope = JsPreview::default();
        let target = if instance { &mut scope } else { &mut out };
        for stmt in root.named_children(&mut root.walk()) {
            collect(stmt, &block, target);
        }
        if instance {
            out.instance_spans.push((
                block.line_offset + 1,
                block.line_offset + root.end_position().row + 1,
            ));
            out.names.imports.append(&mut scope.names.imports);
        }
        if let Some(calls) = &mut out.calls {
            let Some(mut sites) =
                call_sites(root, block.content, call_limit - calls.len(), |node| {
                    extract_call(node, block.content)
                })
            else {
                out.calls = None;
                continue;
            };
            // Inline scripts can start after markup on the same line.
            let prefix = &source[..block.byte_offset];
            let column = prefix.rsplit('\n').next().unwrap_or_default().len();
            for call in &mut sites {
                if instance {
                    let local = call.site.receiver.as_deref().unwrap_or(&call.site.name);
                    call.instance_binding = scope.bindings.get(local).copied();
                }
                if call.site.line == 1 {
                    call.site.byte_column0 += column;
                }
                call.site.line += block.line_offset;
                call.end_line += block.line_offset;
            }
            calls.extend(sites);
        }
    }
    Some(out)
}

fn insert<'a>(map: &mut HashMap<&'a str, JsBinding<'a>>, name: &'a str, binding: JsBinding<'a>) {
    // Overload declarations and their implementation share a single value.
    map.entry(name)
        .and_modify(|e| {
            if *e != binding {
                *e = JsBinding::Unknown;
            }
        })
        .or_insert(binding);
}

fn collect<'a>(stmt: Node<'_>, block: &SfcScriptBlock<'a>, out: &mut JsPreview<'a>) {
    let text = |n: Node<'_>| &block.content[n.byte_range()];
    let export = stmt.kind() == "export_statement";
    let import = stmt.kind() == "import_statement";
    if stmt.kind() == "expression_statement" {
        super::js_exports::visit_cjs_bindings(stmt, block.content, |public, local| {
            insert(
                &mut out.exports,
                public,
                local.map_or(JsBinding::Unknown, JsBinding::Local),
            );
        });
        return;
    }
    if !export && !import {
        declaration(stmt, block, false, out);
        return;
    }
    // The only recovered statement allowed by extract() is a type-only star.
    let type_only = stmt.has_error() || has_direct_anon_token(stmt, "type");
    if export && has_direct_anon_token(stmt, "default") {
        let value = stmt
            .child_by_field_name("declaration")
            .or_else(|| stmt.child_by_field_name("value"));
        let local = value.and_then(|n| {
            n.child_by_field_name("name")
                .or_else(|| (n.kind() == "identifier").then_some(n))
        });
        insert(
            &mut out.exports,
            "default",
            local.map_or(JsBinding::Unknown, |n| JsBinding::Local(text(n))),
        );
        if let Some(decl) = value {
            declaration(decl, block, false, out);
        }
        return;
    }
    if let Some(decl) = stmt.child_by_field_name("declaration") {
        declaration(decl, block, export, out);
        return;
    }
    let module = stmt
        .child_by_field_name("source")
        .map(|n| strip_quotes(text(n)));
    let mut clause = None;
    for node in stmt.named_children(&mut stmt.walk()) {
        match node.kind() {
            "export_clause" => clause = Some(node),
            "namespace_export" => {
                if let Some(name) = node
                    .named_children(&mut node.walk())
                    .find(|n| n.kind() == "identifier")
                {
                    if type_only {
                        out.type_exports.insert(text(name));
                    } else {
                        insert(&mut out.exports, text(name), JsBinding::Unknown);
                    }
                }
                return;
            }
            "import_clause" => {
                for child in node.named_children(&mut node.walk()) {
                    match child.kind() {
                        "identifier" => {
                            let binding = module.filter(|_| !type_only).map_or(
                                JsBinding::Unknown,
                                |module| JsBinding::Named {
                                    module,
                                    name: "default",
                                },
                            );
                            insert(&mut out.bindings, text(child), binding);
                        }
                        "namespace_import" => {
                            if let Some(name) = child
                                .named_children(&mut child.walk())
                                .find(|n| n.kind() == "identifier")
                            {
                                let binding = module
                                    .filter(|_| !type_only)
                                    .map_or(JsBinding::Unknown, JsBinding::Namespace);
                                insert(&mut out.bindings, text(name), binding);
                            }
                        }
                        "named_imports" => clause = Some(child),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(clause) = clause {
        let mut requested = Vec::new();
        for item in clause.named_children(&mut clause.walk()) {
            if !matches!(item.kind(), "import_specifier" | "export_specifier") {
                continue;
            }
            let Some(original) = item.child_by_field_name("name") else {
                continue;
            };
            let alias = item.child_by_field_name("alias").unwrap_or(original);
            let name = strip_quotes(text(original));
            let local = strip_quotes(text(alias));
            if type_only || has_direct_anon_token(item, "type") {
                if import {
                    insert(&mut out.bindings, local, JsBinding::Unknown);
                } else {
                    out.type_exports.insert(local);
                }
                continue;
            }
            let binding = if let Some(module) = module {
                requested.push((name, original.start_position().row + block.line_offset + 1));
                if export {
                    out.names
                        .forwarded
                        .push((local, alias.start_position().row + block.line_offset + 1));
                }
                JsBinding::Named { module, name }
            } else {
                JsBinding::Local(name)
            };
            let map = if export {
                &mut out.exports
            } else {
                &mut out.bindings
            };
            insert(map, local, binding);
        }
        if let Some(module) = module
            && !requested.is_empty()
        {
            out.names.imports.push((module, requested));
        }
    } else if export
        && !type_only
        && let Some(module) = module
        && has_direct_anon_token(stmt, "*")
    {
        out.stars.push(module);
        out.names.other_exports = true;
    }
}

fn declaration<'a>(
    node: Node<'_>,
    block: &SfcScriptBlock<'a>,
    export: bool,
    out: &mut JsPreview<'a>,
) {
    let text = |n: Node<'_>| &block.content[n.byte_range()];
    if matches!(
        node.kind(),
        "interface_declaration" | "type_alias_declaration"
    ) {
        if export && let Some(name) = node.child_by_field_name("name") {
            out.type_exports.insert(text(name));
        }
        return;
    }
    if node.kind() == "ambient_declaration" {
        for child in node.named_children(&mut node.walk()) {
            declaration(child, block, export, out);
        }
        return;
    }
    if matches!(node.kind(), "lexical_declaration" | "variable_declaration") {
        for decl in node.named_children(&mut node.walk()) {
            if let Some(pattern) = decl.child_by_field_name("name") {
                visit_pattern(pattern, &mut |n| {
                    let name = text(n);
                    insert(&mut out.bindings, name, JsBinding::Local(name));
                    if export {
                        insert(&mut out.exports, name, JsBinding::Local(name));
                    }
                });
            }
        }
        return;
    }
    let Some(name) = node.child_by_field_name("name").map(text) else {
        return;
    };
    insert(&mut out.bindings, name, JsBinding::Local(name));
    if export {
        insert(&mut out.exports, name, JsBinding::Local(name));
    }
    if matches!(block.lang, FileLang::TypeScript | FileLang::Tsx)
        && matches!(node.kind(), "function_declaration" | "function_signature")
    {
        out.arities
            .entry(name)
            .and_modify(|count| *count = None)
            .or_insert_with(|| fixed_arity(node, block.content));
    }
}

// An implementation signature alone says nothing about the accepted overloads.
fn fixed_arity(node: Node<'_>, source: &str) -> Option<usize> {
    if node.kind() != "function_declaration" {
        return None;
    }
    let params = node.child_by_field_name("parameters")?;
    let mut count = 0;
    for param in params.named_children(&mut params.walk()) {
        if param.kind() == "comment" {
            continue;
        }
        if param.kind() != "required_parameter"
            || param.child_by_field_name("value").is_some()
            || param.child_by_field_name("pattern")?.kind() != "identifier"
        {
            return None;
        }
        let ty = param.child_by_field_name("type")?.named_child(0)?;
        if !matches!(ty.kind(), "predefined_type" | "type_identifier")
            || &source[ty.byte_range()] == "void"
        {
            return None;
        }
        count += 1;
    }
    Some(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TreeSitterAstAnalyzer;
    use agyrs_core::AstAnalyzer;

    #[test]
    fn type_star_recovery_rejects_invalid_statements_and_other_errors() {
        let ts = Path::new("index.ts");
        let valid = "export type /* note */ * as ns from './other';";
        assert!(
            !TreeSitterAstAnalyzer
                .js_preview(ts, valid, false)
                .unwrap()
                .exports
                .contains_key("ns")
        );
        assert!(
            super::super::syntax::check_syntax(ts, valid)
                .issues
                .is_empty()
        );
        for invalid in [
            "export type * from ;",
            "export * type from './api';",
            "export type * from './api'; greet(",
            "export type * from './api'; export foo * from './baz';",
        ] {
            assert!(
                TreeSitterAstAnalyzer
                    .js_preview(ts, invalid, true)
                    .is_none(),
                "{invalid}"
            );
            assert!(
                !super::super::syntax::check_syntax(ts, invalid)
                    .issues
                    .is_empty(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn value_star_is_distinct_from_namespace_and_type_exports() {
        for extra in ["export * as ns", "export type *", "export type {Other}"] {
            let source = format!("export * from './api';\n{extra} from './types';");
            let Some(module) =
                TreeSitterAstAnalyzer.js_preview(Path::new("index.ts"), &source, false)
            else {
                let tree = parse_tree_for_lang(FileLang::TypeScript, &source).unwrap();
                panic!("{extra}: {}", tree.root_node().to_sexp());
            };
            assert_eq!(module.stars, ["./api"], "{extra}");
            assert_eq!(module.exports.contains_key("ns"), extra == "export * as ns");
            assert!(!module.exports.contains_key("Other"));
        }
    }
}
