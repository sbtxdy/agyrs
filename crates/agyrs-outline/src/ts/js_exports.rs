//! Deferred ESM export-clause/default scanning and CommonJS export extraction for TS/JS.

use agyrs_core::OutlineSymbol;
use std::collections::{HashMap, HashSet};
use tree_sitter::Node;

use super::extract::{TsCtx, clean_name, leaf_symbol, make_symbol, strip_quotes};
use super::js::{
    build_js_class, collect_js_pattern_idents, collect_ts_default_value, has_direct_anon_token,
    is_js_class_expr, is_js_fn_expr,
};

#[derive(Default)]
pub(super) struct ContainerScope {
    pub(super) declared_kinds: HashMap<String, &'static str>,
    pub(super) deferred_exports: HashSet<String>,
}

enum CjsExportTarget {
    ModuleExports,
    NamedProp(String),
}

pub(crate) fn unwrap_js_parens(mut node: Node<'_>) -> Node<'_> {
    while node.kind() == "parenthesized_expression" {
        let Some(inner) = node.named_child(0) else {
            break;
        };
        node = inner;
    }
    node
}

fn insert_ident(node: Node<'_>, ctx: &TsCtx<'_>, set: &mut HashSet<String>) {
    let inner = unwrap_js_parens(node);
    if inner.kind() == "identifier"
        && let Some(name) = ctx.clean_text(inner)
    {
        set.insert(name);
    }
}

fn cjs_member_access<'tree>(node: Node<'tree>, ctx: &TsCtx<'_>) -> Option<(Node<'tree>, String)> {
    match node.kind() {
        "member_expression" => {
            let obj = node.child_by_field_name("object")?;
            let prop_name = ctx.field_text(node, "property")?;
            Some((obj, prop_name))
        }
        "subscript_expression" => {
            let obj = node.child_by_field_name("object")?;
            let index = node.child_by_field_name("index")?;
            if index.kind() != "string" {
                return None;
            }
            let prop_name = clean_name(strip_quotes(ctx.text(index)), 80);
            (!prop_name.is_empty()).then_some((obj, prop_name))
        }
        _ => None,
    }
}

fn classify_cjs_export_lhs(left: Node<'_>, ctx: &TsCtx<'_>) -> Option<CjsExportTarget> {
    let (obj, prop_name) = cjs_member_access(left, ctx)?;
    if obj.kind() == "identifier" {
        let obj_name = ctx.text(obj).trim();
        if obj_name == "module" && prop_name == "exports" {
            return Some(CjsExportTarget::ModuleExports);
        }
        return (obj_name == "exports").then_some(CjsExportTarget::NamedProp(prop_name));
    }
    if let Some((inner_obj, inner_prop)) = cjs_member_access(obj, ctx)
        && inner_obj.kind() == "identifier"
        && ctx.text(inner_obj).trim() == "module"
        && inner_prop == "exports"
    {
        return Some(CjsExportTarget::NamedProp(prop_name));
    }
    None
}

fn record_declared_symbols(
    node: Node<'_>,
    ctx: &TsCtx<'_>,
    declared: &mut HashMap<String, &'static str>,
) {
    match node.kind() {
        "export_statement" => {
            if let Some(decl) = node.child_by_field_name("declaration") {
                record_declared_symbols(decl, ctx, declared);
            }
        }
        "ambient_declaration" => {
            let mut c = node.walk();
            for ch in node.named_children(&mut c) {
                record_declared_symbols(ch, ctx, declared);
            }
        }
        "lexical_declaration" | "variable_declaration" => {
            let default_kind = if node.kind() == "variable_declaration" {
                "var"
            } else {
                "const"
            };
            let mut c = node.walk();
            for ch in node.named_children(&mut c) {
                if ch.kind() != "variable_declarator" {
                    continue;
                }
                let Some(name_node) = ch.child_by_field_name("name") else {
                    continue;
                };
                if name_node.kind() == "identifier"
                    && let Some(name) = ctx.clean_text(name_node)
                {
                    let val = ch.child_by_field_name("value").map(unwrap_js_parens);
                    let kind = if val.is_some_and(is_js_fn_expr) {
                        "function"
                    } else if val.is_some_and(is_js_class_expr) {
                        "class"
                    } else {
                        default_kind
                    };
                    declared.insert(name, kind);
                } else if matches!(name_node.kind(), "object_pattern" | "array_pattern") {
                    let mut names = Vec::new();
                    collect_js_pattern_idents(name_node, ctx, &mut names);
                    for name in names {
                        declared.insert(name, default_kind);
                    }
                }
            }
        }
        other => {
            let kind = match other {
                "function_declaration"
                | "generator_function_declaration"
                | "function_signature" => "function",
                "class_declaration" | "abstract_class_declaration" => "class",
                "interface_declaration" => "interface",
                "type_alias_declaration" => "type",
                "enum_declaration" => "enum",
                "internal_module" | "module" => "namespace",
                _ => return,
            };
            if let Some(name) = ctx.field_text(node, "name") {
                declared.insert(name, kind);
            }
        }
    }
}

fn record_deferred_exports(
    node: Node<'_>,
    ctx: &TsCtx<'_>,
    depth: usize,
    deferred: &mut HashSet<String>,
) {
    match node.kind() {
        "export_statement" => {
            if node.child_by_field_name("source").is_some()
                || node.child_by_field_name("declaration").is_some()
            {
                return;
            }
            if let Some(val) = node.child_by_field_name("value") {
                insert_ident(val, ctx, deferred);
                return;
            }
            let is_export_eq = has_direct_anon_token(node, "=");
            let mut c = node.walk();
            for ch in node.named_children(&mut c) {
                if ch.kind() == "export_clause" {
                    let mut ec = ch.walk();
                    for spec in ch.named_children(&mut ec) {
                        if spec.kind() == "export_specifier"
                            && let Some(name_node) = spec.child_by_field_name("name")
                        {
                            insert_ident(name_node, ctx, deferred);
                        }
                    }
                } else if is_export_eq {
                    insert_ident(ch, ctx, deferred);
                }
            }
        }
        "expression_statement" if depth == 0 => {
            let Some(expr) = node
                .named_child(0)
                .filter(|n| n.kind() == "assignment_expression")
            else {
                return;
            };
            let (Some(left), Some(right)) = (
                expr.child_by_field_name("left"),
                expr.child_by_field_name("right"),
            ) else {
                return;
            };
            let rhs = unwrap_js_parens(right);
            match classify_cjs_export_lhs(left, ctx) {
                Some(CjsExportTarget::ModuleExports) => match rhs.kind() {
                    "identifier" => insert_ident(rhs, ctx, deferred),
                    "object" => {
                        let mut c = rhs.walk();
                        for ch in rhs.named_children(&mut c) {
                            match ch.kind() {
                                "shorthand_property_identifier" => {
                                    if let Some(name) = ctx.clean_text(ch) {
                                        deferred.insert(name);
                                    }
                                }
                                "pair" => {
                                    if let (Some(key_node), Some(val_node)) = (
                                        ch.child_by_field_name("key"),
                                        ch.child_by_field_name("value"),
                                    ) && let Some(key_name) = js_property_key_name(key_node, ctx)
                                    {
                                        let val = unwrap_js_parens(val_node);
                                        if val.kind() == "identifier" {
                                            let val_name = clean_name(ctx.text(val), 80);
                                            if val_name == key_name && !val_name.is_empty() {
                                                deferred.insert(val_name);
                                            }
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                },
                Some(CjsExportTarget::NamedProp(prop_name)) if rhs.kind() == "identifier" => {
                    let rhs_name = clean_name(ctx.text(rhs), 80);
                    if rhs_name == prop_name && !rhs_name.is_empty() {
                        deferred.insert(rhs_name);
                    }
                }
                _ => {}
            }
        }
        _ => {}
    }
}

pub(super) fn scan_container_scope(
    container: Node<'_>,
    ctx: &TsCtx<'_>,
    depth: usize,
) -> ContainerScope {
    let mut scope = ContainerScope::default();
    let mut cursor = container.walk();
    for node in container.named_children(&mut cursor) {
        record_declared_symbols(node, ctx, &mut scope.declared_kinds);
        record_deferred_exports(node, ctx, depth, &mut scope.deferred_exports);
    }
    scope
}

fn js_property_key_name(key: Node<'_>, ctx: &TsCtx<'_>) -> Option<String> {
    let raw = match key.kind() {
        "property_identifier" | "identifier" | "private_property_identifier" => ctx.text(key),
        "string" => strip_quotes(ctx.text(key)),
        _ => return None,
    };
    let name = clean_name(raw, 80);
    (!name.is_empty()).then_some(name)
}

fn export_spec_ident(node: Node<'_>, ctx: &TsCtx<'_>) -> Option<String> {
    let raw = if node.kind() == "string" {
        strip_quotes(ctx.text(node))
    } else {
        ctx.text(node)
    };
    let name = clean_name(raw, 80);
    (!name.is_empty()).then_some(name)
}

pub(super) fn emit_renamed_export_clause(
    clause: Node<'_>,
    ctx: &TsCtx<'_>,
    scope: &ContainerScope,
    out: &mut Vec<OutlineSymbol>,
) {
    let mut c = clause.walk();
    for spec in clause.named_children(&mut c) {
        if spec.kind() != "export_specifier" {
            continue;
        }
        let (Some(name_node), Some(alias_node)) = (
            spec.child_by_field_name("name"),
            spec.child_by_field_name("alias"),
        ) else {
            continue;
        };
        let (Some(local_name), Some(alias_name)) = (
            export_spec_ident(name_node, ctx),
            export_spec_ident(alias_node, ctx),
        ) else {
            continue;
        };
        if alias_name == local_name || alias_name == "default" {
            continue;
        }
        let kind = scope
            .declared_kinds
            .get(&local_name)
            .copied()
            .unwrap_or("const");
        out.push(make_symbol(
            kind,
            alias_name,
            ctx.span(spec),
            true,
            Some(format!("alias of {local_name}")),
            Vec::new(),
        ));
    }
}

fn emit_cjs_exported_value(
    val: Node<'_>,
    name: String,
    span: (usize, usize),
    depth: usize,
    ctx: &TsCtx<'_>,
    out: &mut Vec<OutlineSymbol>,
) {
    if is_js_fn_expr(val) {
        out.push(leaf_symbol("function", name, span, true));
    } else if is_js_class_expr(val) {
        out.push(build_js_class(val, name, span, true, &[], depth, ctx));
    } else {
        out.push(leaf_symbol("const", name, span, true));
    }
}

pub(super) fn try_extract_cjs_export(
    expr: Node<'_>,
    ctx: &TsCtx<'_>,
    stmt_span: (usize, usize),
    depth: usize,
    scope: &ContainerScope,
    out: &mut Vec<OutlineSymbol>,
) -> bool {
    if expr.kind() != "assignment_expression" {
        return false;
    }
    let (Some(left), Some(right)) = (
        expr.child_by_field_name("left"),
        expr.child_by_field_name("right"),
    ) else {
        return false;
    };
    let Some(target) = classify_cjs_export_lhs(left, ctx) else {
        return false;
    };
    let rhs = unwrap_js_parens(right);

    match target {
        CjsExportTarget::ModuleExports => match rhs.kind() {
            "identifier" => {
                if let Some(name) = ctx.clean_text(rhs)
                    && !scope.declared_kinds.contains_key(&name)
                {
                    out.push(leaf_symbol("default", name, stmt_span, true));
                }
            }
            "object" => {
                let mut c = rhs.walk();
                for ch in rhs.named_children(&mut c) {
                    match ch.kind() {
                        "shorthand_property_identifier" => {
                            if let Some(name) = ctx.clean_text(ch)
                                && !scope.declared_kinds.contains_key(&name)
                            {
                                out.push(leaf_symbol("const", name, ctx.span(ch), true));
                            }
                        }
                        "method_definition" => {
                            if let Some(name) = ctx.field_text(ch, "name") {
                                out.push(leaf_symbol("function", name, ctx.span(ch), true));
                            }
                        }
                        "pair" => {
                            let (Some(key_node), Some(val_node)) = (
                                ch.child_by_field_name("key"),
                                ch.child_by_field_name("value"),
                            ) else {
                                continue;
                            };
                            let Some(key_name) = js_property_key_name(key_node, ctx) else {
                                continue;
                            };
                            let val = unwrap_js_parens(val_node);
                            if val.kind() == "identifier" {
                                let val_name = clean_name(ctx.text(val), 80);
                                if val_name == key_name
                                    && scope.declared_kinds.contains_key(&val_name)
                                {
                                    continue;
                                }
                                let kind = scope
                                    .declared_kinds
                                    .get(&val_name)
                                    .copied()
                                    .unwrap_or("const");
                                out.push(leaf_symbol(kind, key_name, ctx.span(ch), true));
                            } else {
                                emit_cjs_exported_value(
                                    val,
                                    key_name,
                                    ctx.span(ch),
                                    depth,
                                    ctx,
                                    out,
                                );
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => collect_ts_default_value(rhs, ctx, stmt_span, &[], depth, out),
        },
        CjsExportTarget::NamedProp(prop_name) => {
            if rhs.kind() == "identifier" {
                let rhs_name = clean_name(ctx.text(rhs), 80);
                if rhs_name == prop_name && scope.declared_kinds.contains_key(&rhs_name) {
                    return true;
                }
                let kind = scope
                    .declared_kinds
                    .get(&rhs_name)
                    .copied()
                    .unwrap_or("const");
                out.push(leaf_symbol(kind, prop_name, stmt_span, true));
            } else {
                emit_cjs_exported_value(rhs, prop_name, stmt_span, depth, ctx, out);
            }
        }
    }
    true
}
