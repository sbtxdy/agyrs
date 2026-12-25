//! Deferred ESM export-clause/default scanning and CommonJS export extraction for TS/JS.

use agyrs_core::OutlineSymbol;
use std::collections::{HashMap, HashSet};
use tree_sitter::Node;

use super::extract::{TsCtx, clean_identifier, leaf_symbol, make_symbol, strip_quotes};
use super::js::{
    build_js_class, collect_js_pattern_idents, collect_ts_default_value, has_direct_anon_token,
    is_js_class_expr, is_js_fn_expr,
};
use super::walk::unwrap_parens;

#[derive(Default)]
pub(super) struct ContainerScope {
    pub(super) declared_kinds: HashMap<String, &'static str>,
    pub(super) deferred_exports: HashSet<String>,
}

enum CjsExportTarget {
    ModuleExports,
    NamedProp(String),
}

fn insert_ident(node: Node<'_>, ctx: &TsCtx<'_>, set: &mut HashSet<String>) {
    let inner = unwrap_parens(node);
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
            let prop_name = clean_identifier(strip_quotes(ctx.text(index)));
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

/// Borrow only static CommonJS names, using the same export targets as the outline.
pub(super) fn visit_cjs_bindings<'a>(
    stmt: Node<'_>,
    source: &'a str,
    mut emit: impl FnMut(&'a str, Option<&'a str>),
) {
    let Some(expr) = stmt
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
    let ctx = TsCtx::new(source, stmt.end_position().row + 1);
    let value = unwrap_parens(right);
    let mut bind = |key: Node<'_>, val: Node<'_>| {
        let name = strip_quotes(ctx.text(key));
        let val = unwrap_parens(val);
        // A property name alone cannot identify a local declaration. For instance,
        // exports.greet = obj.other is unrelated to a private function greet().
        let local = matches!(val.kind(), "identifier" | "shorthand_property_identifier")
            .then(|| ctx.text(val));
        emit(name, local);
    };
    match classify_cjs_export_lhs(left, &ctx) {
        Some(CjsExportTarget::NamedProp(_)) => {
            if let Some(key) = left
                .child_by_field_name("property")
                .or_else(|| left.child_by_field_name("index"))
            {
                bind(key, value);
            }
        }
        Some(CjsExportTarget::ModuleExports) if value.kind() == "object" => {
            for item in value.named_children(&mut value.walk()) {
                match item.kind() {
                    "shorthand_property_identifier" => bind(item, item),
                    "method_definition" => {
                        if let Some(name) = item.child_by_field_name("name") {
                            bind(name, item);
                        }
                    }
                    "pair" => {
                        if let (Some(key), Some(val)) = (
                            item.child_by_field_name("key"),
                            item.child_by_field_name("value"),
                        ) && js_property_key_name(key, &ctx).is_some()
                        {
                            bind(key, val);
                        }
                    }
                    _ => {}
                }
            }
        }
        Some(CjsExportTarget::ModuleExports) if value.kind() == "identifier" => {
            emit("default", Some(ctx.text(value)))
        }
        _ => {}
    }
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
                    let val = ch.child_by_field_name("value").map(unwrap_parens);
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
            let rhs = unwrap_parens(right);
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
                                        let val = unwrap_parens(val_node);
                                        if val.kind() == "identifier" {
                                            let val_name = clean_identifier(ctx.text(val));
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
                    let rhs_name = clean_identifier(ctx.text(rhs));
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
    let name = clean_identifier(raw);
    (!name.is_empty()).then_some(name)
}

fn export_spec_ident(node: Node<'_>, ctx: &TsCtx<'_>) -> Option<String> {
    let raw = if node.kind() == "string" {
        strip_quotes(ctx.text(node))
    } else {
        ctx.text(node)
    };
    let name = clean_identifier(raw);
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

fn emit_cjs_named_binding(
    val: Node<'_>,
    export_name: String,
    span: (usize, usize),
    depth: usize,
    scope: &ContainerScope,
    ctx: &TsCtx<'_>,
    out: &mut Vec<OutlineSymbol>,
) {
    if val.kind() == "identifier" {
        let val_name = clean_identifier(ctx.text(val));
        if val_name == export_name && scope.declared_kinds.contains_key(&val_name) {
            return;
        }
        let kind = scope
            .declared_kinds
            .get(&val_name)
            .copied()
            .unwrap_or("const");
        out.push(leaf_symbol(kind, export_name, span, true));
    } else {
        emit_cjs_exported_value(val, export_name, span, depth, ctx, out);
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
    let rhs = unwrap_parens(right);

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
                            let val = unwrap_parens(val_node);
                            emit_cjs_named_binding(
                                val,
                                key_name,
                                ctx.span(ch),
                                depth,
                                scope,
                                ctx,
                                out,
                            );
                        }
                        _ => {}
                    }
                }
            }
            _ => collect_ts_default_value(rhs, ctx, stmt_span, &[], depth, out),
        },
        CjsExportTarget::NamedProp(prop_name) => {
            emit_cjs_named_binding(rhs, prop_name, stmt_span, depth, scope, ctx, out);
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use crate::tests::extract;

    #[test]
    fn long_esm_names_preserve_alias_kind_and_default_binding() {
        let prefix = "名称".repeat(48);
        let local = format!("{prefix}Local");
        let alias = format!("{prefix}Public");
        let source = format!(
            "function {local}() {{}}\nexport {{ {local} as {alias} }};\nexport default {local};\n"
        );
        for path in ["api.ts", "api.js"] {
            let symbols = extract(path, &source);
            assert_eq!(symbols.len(), 2, "{path}: {symbols:?}");
            assert_eq!(symbols[0].name, local);
            assert_eq!(symbols[1].name, alias);
            assert_eq!(symbols[1].detail, Some(format!("alias of {local}")));
            assert!(symbols.iter().all(|s| s.exported && s.kind == "function"));
        }
    }

    #[test]
    fn long_commonjs_keys_resolve_to_the_full_declared_name() {
        let prefix = "worker".repeat(16);
        let local = format!("{prefix}Local");
        let alias = format!("{prefix}Public");
        for assignment in [
            format!("exports.{local} = {local};\nexports['{alias}'] = {local};"),
            format!("module.exports = {{ {local}: {local}, '{alias}': {local} }};"),
        ] {
            let symbols = extract("api.js", &format!("class {local} {{}}\n{assignment}\n"));
            assert_eq!(symbols.len(), 2, "{symbols:?}");
            assert_eq!(symbols[0].name, local);
            assert_eq!(symbols[1].name, alias);
            assert!(symbols.iter().all(|s| s.exported && s.kind == "class"));
        }
    }
}
