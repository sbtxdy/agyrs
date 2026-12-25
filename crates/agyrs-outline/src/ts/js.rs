//! Tree-sitter AST extractor for TypeScript, TSX, and JavaScript.

use agyrs_core::OutlineSymbol;
use agyrs_core::budget::slice_safe_chars;
use agyrs_core::lang::{FileLang, detect_file_lang};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use tree_sitter::{Node, Point};

use super::extract::{
    MAX_CONTAINER_DEPTH, TsCtx, clean_name, format_compact_tag, leaf_symbol, make_symbol,
    strip_quotes, summarize_tag_list,
};
use super::fields::{extract_ts_enum_variants, extract_ts_object_fields};
use super::js_exports::{
    ContainerScope, emit_renamed_export_clause, scan_container_scope, try_extract_cjs_export,
};
use super::walk::{WalkControl, unwrap_parens, walk_tree_with_context};

#[derive(Clone, Copy)]
struct JsStmtCtx<'a, 'tree> {
    exported: bool,
    outer_span: Option<(usize, usize)>,
    outer_decorators: &'a [Node<'tree>],
    depth: usize,
    scope: &'a ContainerScope,
}

pub(crate) fn extract_ts_js_from_root(root: Node<'_>, ctx: &TsCtx<'_>) -> Vec<OutlineSymbol> {
    let mut out = Vec::new();
    collect_ts_js_container(root, ctx, 0, &mut out);
    out
}

fn collect_child_decorators<'tree>(node: Node<'tree>) -> Vec<Node<'tree>> {
    let mut c = node.walk();
    node.named_children(&mut c)
        .filter(|ch| ch.kind() == "decorator")
        .collect()
}

fn collect_preceding_sibling_decorators<'tree>(node: Node<'tree>) -> Vec<Node<'tree>> {
    let mut out = Vec::new();
    let mut prev = node.prev_named_sibling();
    while let Some(sib) = prev {
        match sib.kind() {
            "decorator" => out.push(sib),
            "comment" => {}
            _ => break,
        }
        prev = sib.prev_named_sibling();
    }
    out.reverse();
    out
}

fn summarize_ts_decorators(decorators: &[Node<'_>], ctx: &TsCtx<'_>) -> Option<String> {
    let tags: Vec<String> = decorators
        .iter()
        .map(|&d| format_compact_tag(ctx.text(d), 36))
        .filter(|t| !t.is_empty())
        .collect();
    summarize_tag_list(&tags)
}

fn first_decl_line_skipping_decorators(node: Node<'_>) -> usize {
    let mut c = node.walk();
    for ch in node.children(&mut c) {
        let k = ch.kind();
        if k != "decorator" && !k.contains("comment") {
            return ch.start_position().row + 1;
        }
    }
    node.start_position().row + 1
}

pub(super) fn build_js_class<'tree>(
    node: Node<'tree>,
    name: String,
    span: (usize, usize),
    exported: bool,
    outer_decorators: &[Node<'tree>],
    depth: usize,
    ctx: &TsCtx<'_>,
) -> OutlineSymbol {
    let mut decorators = outer_decorators.to_vec();
    decorators.extend(collect_child_decorators(node));
    let mut class_span = span;
    if let Some(first) = decorators.first() {
        class_span.0 = class_span.0.min(first.start_position().row + 1);
    }
    let detail = summarize_ts_decorators(&decorators, ctx);
    let children = if depth < MAX_CONTAINER_DEPTH {
        node.child_by_field_name("body")
            .map(|body| collect_ts_class_members(body, ctx, exported))
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let mut sym = make_symbol("class", name, class_span, exported, detail, children);
    sym.decl_line = first_decl_line_skipping_decorators(node);
    sym
}

fn collect_ts_js_container(
    container: Node<'_>,
    ctx: &TsCtx<'_>,
    depth: usize,
    out: &mut Vec<OutlineSymbol>,
) {
    let scope = scan_container_scope(container, ctx, depth);
    let base_ctx = JsStmtCtx {
        exported: false,
        outer_span: None,
        outer_decorators: &[],
        depth,
        scope: &scope,
    };
    let mut cursor = container.walk();
    for node in container.named_children(&mut cursor) {
        collect_ts_js_statement(node, ctx, base_ctx, out);
    }
}

fn collect_ts_js_statement<'tree>(
    node: Node<'tree>,
    ctx: &TsCtx<'_>,
    stmt_ctx: JsStmtCtx<'_, 'tree>,
    out: &mut Vec<OutlineSymbol>,
) {
    let span = stmt_ctx.outer_span.unwrap_or_else(|| ctx.span(node));
    match node.kind() {
        "export_statement" => {
            let export_span = ctx.span(node);
            let outer_decorators = collect_child_decorators(node);
            if let Some(decl) = node.child_by_field_name("declaration") {
                let nested_ctx = JsStmtCtx {
                    exported: true,
                    outer_span: Some(export_span),
                    outer_decorators: &outer_decorators,
                    depth: stmt_ctx.depth,
                    scope: stmt_ctx.scope,
                };
                collect_ts_js_statement(decl, ctx, nested_ctx, out);
            } else if let Some(val) = node.child_by_field_name("value") {
                let inner = unwrap_parens(val);
                if inner.kind() == "identifier"
                    && let Some(name) = ctx.clean_text(inner)
                    && stmt_ctx.scope.declared_kinds.contains_key(&name)
                {
                    return;
                }
                collect_ts_default_value(
                    inner,
                    ctx,
                    export_span,
                    &outer_decorators,
                    stmt_ctx.depth,
                    out,
                );
            } else if let Some(source_node) = node.child_by_field_name("source") {
                emit_ts_js_reexport(node, source_node, ctx, export_span, out);
            } else {
                let mut c = node.walk();
                let mut emitted_clause = false;
                for ch in node.named_children(&mut c) {
                    if ch.kind() == "export_clause" {
                        emit_renamed_export_clause(ch, ctx, stmt_ctx.scope, out);
                        emitted_clause = true;
                    } else if !emitted_clause {
                        let inner = unwrap_parens(ch);
                        if matches!(
                            inner.kind(),
                            "class"
                                | "class_declaration"
                                | "abstract_class_declaration"
                                | "function_declaration"
                                | "generator_function_declaration"
                                | "function_expression"
                                | "generator_function"
                                | "function"
                                | "arrow_function"
                        ) {
                            collect_ts_default_value(
                                inner,
                                ctx,
                                export_span,
                                &outer_decorators,
                                stmt_ctx.depth,
                                out,
                            );
                            break;
                        }
                    }
                }
            }
        }
        "ambient_declaration" => {
            let nested_ctx = JsStmtCtx {
                outer_span: Some(span),
                ..stmt_ctx
            };
            let mut c = node.walk();
            for ch in node.named_children(&mut c) {
                collect_ts_js_statement(ch, ctx, nested_ctx, out);
            }
        }
        "class_declaration" | "abstract_class_declaration" | "class" => {
            let raw_name = ctx.field_text(node, "name");
            let is_exported = stmt_ctx.exported
                || raw_name
                    .as_deref()
                    .is_some_and(|n| stmt_ctx.scope.deferred_exports.contains(n));
            let name = raw_name.unwrap_or_else(|| "default".to_string());
            out.push(build_js_class(
                node,
                name,
                span,
                is_exported,
                stmt_ctx.outer_decorators,
                stmt_ctx.depth,
                ctx,
            ));
        }
        "function_declaration"
        | "generator_function_declaration"
        | "function_signature"
        | "interface_declaration"
        | "type_alias_declaration"
        | "enum_declaration"
        | "internal_module"
        | "module" => {
            let Some(name) = ctx.field_text(node, "name") else {
                return;
            };
            let is_exported = stmt_ctx.exported || stmt_ctx.scope.deferred_exports.contains(&name);
            let kind = match node.kind() {
                "function_declaration"
                | "generator_function_declaration"
                | "function_signature" => "function",
                "interface_declaration" => "interface",
                "type_alias_declaration" => "type",
                "enum_declaration" => "enum",
                _ => "namespace",
            };
            let mut children = Vec::new();
            if kind == "namespace"
                && stmt_ctx.depth < MAX_CONTAINER_DEPTH
                && let Some(body) = node.child_by_field_name("body")
            {
                collect_ts_js_container(body, ctx, stmt_ctx.depth + 1, &mut children);
            }
            let mut sym = make_symbol(kind, name, span, is_exported, None, children);
            match node.kind() {
                "interface_declaration" => {
                    if let Some(body) = node.child_by_field_name("body") {
                        sym.fields = extract_ts_object_fields(body, ctx);
                    }
                }
                "type_alias_declaration" => {
                    if let Some(val) = node.child_by_field_name("value")
                        && val.kind() == "object_type"
                    {
                        sym.fields = extract_ts_object_fields(val, ctx);
                    }
                }
                "enum_declaration" => {
                    sym.fields = extract_ts_enum_variants(node, ctx);
                }
                _ => {}
            }
            out.push(sym);
        }
        "lexical_declaration" | "variable_declaration" => {
            let mut c = node.walk();
            let declarators: Vec<Node<'_>> = node
                .named_children(&mut c)
                .filter(|ch| ch.kind() == "variable_declarator")
                .collect();
            let single = declarators.len() == 1;
            let default_kind = if node.kind() == "variable_declaration" {
                "var"
            } else {
                "const"
            };
            for decl in declarators {
                let Some(name_node) = decl.child_by_field_name("name") else {
                    continue;
                };
                let item_span = if single { span } else { ctx.span(decl) };
                if name_node.kind() == "identifier" {
                    let Some(name) = ctx.clean_text(name_node) else {
                        continue;
                    };
                    let is_exported =
                        stmt_ctx.exported || stmt_ctx.scope.deferred_exports.contains(&name);
                    let val = decl.child_by_field_name("value").map(unwrap_parens);
                    if val.is_some_and(is_js_fn_expr) {
                        out.push(leaf_symbol("function", name, item_span, is_exported));
                    } else if let Some(cls) = val
                        && is_js_class_expr(cls)
                    {
                        out.push(build_js_class(
                            cls,
                            name,
                            item_span,
                            is_exported,
                            &[],
                            stmt_ctx.depth,
                            ctx,
                        ));
                    } else if is_exported {
                        out.push(leaf_symbol(default_kind, name, item_span, true));
                    }
                } else if matches!(name_node.kind(), "object_pattern" | "array_pattern") {
                    let mut names = Vec::new();
                    collect_js_pattern_idents(name_node, ctx, &mut names);
                    for name in names {
                        let is_exported =
                            stmt_ctx.exported || stmt_ctx.scope.deferred_exports.contains(&name);
                        if is_exported {
                            out.push(leaf_symbol(default_kind, name, item_span, true));
                        }
                    }
                }
            }
        }
        "expression_statement" => {
            if stmt_ctx.depth == 0
                && let Some(expr) = node.named_child(0)
                && !try_extract_cjs_export(expr, ctx, span, stmt_ctx.depth, stmt_ctx.scope, out)
            {
                try_extract_js_test_call(expr, ctx, 0, out);
            }
        }
        _ => {}
    }
}

const MAX_REEXPORT_NAME_CHARS: usize = 80;

pub(super) fn has_direct_anon_token(node: Node<'_>, token: &str) -> bool {
    let mut c = node.walk();
    node.children(&mut c)
        .any(|ch| !ch.is_named() && ch.kind() == token)
}

fn format_reexport_clause(is_type_only: bool, items: &[String], src_display: &str) -> String {
    let type_prefix = if is_type_only { "type " } else { "" };
    if items.is_empty() {
        let empty = format!("{type_prefix}{{}} from {src_display}");
        return clean_name(&empty, MAX_REEXPORT_NAME_CHARS);
    }
    let full = format!("{type_prefix}{{ {} }} from {src_display}", items.join(", "));
    if full.chars().count() <= MAX_REEXPORT_NAME_CHARS {
        return full;
    }

    let suffix_base = format!(" }} from {src_display}");
    let head_prefix = format!("{type_prefix}{{ ");
    for count in (1..items.len()).rev() {
        let omitted = items.len() - count;
        let cand = format!(
            "{head_prefix}{}, ... +{omitted}{suffix_base}",
            items[..count].join(", ")
        );
        if cand.chars().count() <= MAX_REEXPORT_NAME_CHARS {
            return cand;
        }
    }

    let omitted = items.len().saturating_sub(1);
    let tail = if omitted > 0 {
        format!(", ... +{omitted}{suffix_base}")
    } else {
        format!("...{suffix_base}")
    };
    let avail =
        MAX_REEXPORT_NAME_CHARS.saturating_sub(head_prefix.chars().count() + tail.chars().count());
    if avail >= 3 {
        let first_cut = slice_safe_chars(&items[0], avail).trim_end_matches([' ', ',']);
        return format!("{head_prefix}{first_cut}{tail}");
    }
    let cut = slice_safe_chars(&full, MAX_REEXPORT_NAME_CHARS.saturating_sub(3))
        .trim_end_matches([' ', ',', '.']);
    format!("{cut}...")
}

fn emit_ts_js_reexport(
    node: Node<'_>,
    source_node: Node<'_>,
    ctx: &TsCtx<'_>,
    span: (usize, usize),
    out: &mut Vec<OutlineSymbol>,
) {
    let src_display = clean_name(ctx.text(source_node), 48);
    if src_display.is_empty() {
        return;
    }
    let is_type_only = has_direct_anon_token(node, "type");
    let type_prefix = if is_type_only { "type " } else { "" };

    let mut clause_node = None;
    let mut namespace_node = None;
    let mut direct_alias_ident = None;
    let mut c = node.walk();
    for ch in node.named_children(&mut c) {
        if ch.id() == source_node.id() {
            continue;
        }
        match ch.kind() {
            "export_clause" => clause_node = Some(ch),
            "namespace_export" => namespace_node = Some(ch),
            "identifier" => direct_alias_ident = Some(ch),
            _ => {}
        }
    }

    let name = if let Some(clause) = clause_node {
        let mut items = Vec::new();
        let mut ec = clause.walk();
        for spec in clause.named_children(&mut ec) {
            if spec.kind() == "export_specifier" {
                let text = clean_name(ctx.text(spec), 48);
                if !text.is_empty() {
                    items.push(text);
                }
            }
        }
        format_reexport_clause(is_type_only, &items, &src_display)
    } else if namespace_node.is_some() || has_direct_anon_token(node, "*") {
        let head = if let Some(ns_node) = namespace_node {
            let raw_ns = clean_name(ctx.text(ns_node), 48);
            if raw_ns.starts_with('*') {
                raw_ns
            } else if raw_ns.starts_with("as ") {
                format!("* {raw_ns}")
            } else if raw_ns.is_empty() {
                "*".to_string()
            } else {
                format!("* as {raw_ns}")
            }
        } else {
            direct_alias_ident
                .map(|id| clean_name(ctx.text(id), 40))
                .filter(|alias| !alias.is_empty())
                .map_or_else(|| "*".to_string(), |alias| format!("* as {alias}"))
        };
        clean_name(
            &format!("{type_prefix}{head} from {src_display}"),
            MAX_REEXPORT_NAME_CHARS,
        )
    } else {
        let raw = ctx.text(node).trim();
        let stripped = raw
            .strip_prefix("export")
            .unwrap_or(raw)
            .trim()
            .trim_end_matches(';')
            .trim();
        clean_name(stripped, MAX_REEXPORT_NAME_CHARS)
    };

    if !name.is_empty() {
        out.push(leaf_symbol("reexport", name, span, true));
    }
}

pub(super) fn collect_ts_default_value<'tree>(
    val: Node<'tree>,
    ctx: &TsCtx<'_>,
    span: (usize, usize),
    outer_decorators: &[Node<'tree>],
    depth: usize,
    out: &mut Vec<OutlineSymbol>,
) {
    let val = unwrap_parens(val);
    match val.kind() {
        "function_declaration"
        | "generator_function_declaration"
        | "function_expression"
        | "generator_function"
        | "function"
        | "arrow_function" => {
            let name = ctx
                .field_text(val, "name")
                .unwrap_or_else(|| "default".to_string());
            out.push(leaf_symbol("function", name, span, true));
        }
        "class" | "class_declaration" | "abstract_class_declaration" => {
            let name = ctx
                .field_text(val, "name")
                .unwrap_or_else(|| "default".to_string());
            out.push(build_js_class(
                val,
                name,
                span,
                true,
                outer_decorators,
                depth,
                ctx,
            ));
        }
        _ => out.push(leaf_symbol("default", "default", span, true)),
    }
}

pub(super) fn is_js_fn_expr(node: Node<'_>) -> bool {
    matches!(
        node.kind(),
        "arrow_function" | "function_expression" | "generator_function" | "function"
    )
}

pub(crate) fn is_js_class_expr(node: Node<'_>) -> bool {
    matches!(
        node.kind(),
        "class" | "class_declaration" | "abstract_class_declaration"
    )
}

pub(super) fn collect_js_pattern_idents(node: Node<'_>, ctx: &TsCtx<'_>, out: &mut Vec<String>) {
    visit_pattern(node, &mut |n| out.extend(ctx.clean_text(n)));
}

pub(super) fn visit_pattern(node: Node<'_>, visit: &mut impl FnMut(Node<'_>)) {
    match node.kind() {
        "identifier" | "shorthand_property_identifier_pattern" => visit(node),
        "pair_pattern" => {
            if let Some(val) = node.child_by_field_name("value") {
                visit_pattern(val, visit);
            }
        }
        "assignment_pattern" | "object_assignment_pattern" => {
            if let Some(left) = node.child_by_field_name("left") {
                visit_pattern(left, visit);
            }
        }
        "object_pattern" | "array_pattern" | "rest_pattern" => {
            let mut c = node.walk();
            for ch in node.named_children(&mut c) {
                visit_pattern(ch, visit);
            }
        }
        _ => {}
    }
}

struct ModuleBindings<'a> {
    module_functions: HashSet<&'a str>,
    module_json: bool,
    shadows: Vec<(Point, Point, String)>,
}

fn module_bindings<'a>(
    root: Node<'_>,
    ctx: &TsCtx<'a>,
    mut visit: impl FnMut(Node<'_>) -> WalkControl,
) -> ModuleBindings<'a> {
    let mut module_functions = HashSet::new();
    let mut module_json = false;
    let mut shadows = Vec::new();
    let mut names = Vec::new();
    walk_tree_with_context(root, (root, root), |node, (block, function)| {
        if visit(node) == WalkControl::Stop {
            return WalkControl::Stop;
        }
        let mut scope = *block;
        let binding = match node.kind() {
            "function_declaration"
            | "generator_function_declaration"
            | "method_definition"
            | "function_expression"
            | "generator_function"
            | "arrow_function" => {
                *block = node;
                // Hoisted var bindings cover the body, excluding parameter
                // initializers and computed method names.
                *function = node.child_by_field_name("body").unwrap_or(node);
                match node.kind() {
                    "method_definition" => None,
                    "arrow_function" => {
                        scope = node;
                        node.child_by_field_name("parameter")
                    }
                    "function_expression" | "generator_function" => {
                        scope = node;
                        node.child_by_field_name("name")
                    }
                    _ => {
                        let name = node.child_by_field_name("name");
                        if scope == root
                            && let Some(name) = name
                        {
                            module_functions.insert(ctx.text(name));
                        }
                        name
                    }
                }
            }
            "statement_block" | "switch_body" | "for_statement" | "catch_clause" => {
                *block = node;
                scope = node;
                node.child_by_field_name("parameter")
            }
            "for_in_statement" => {
                *block = node;
                node.child_by_field_name("kind").and_then(|kind| {
                    scope = if kind.kind() == "var" {
                        *function
                    } else {
                        node
                    };
                    node.child_by_field_name("left")
                })
            }
            "variable_declarator" => {
                if node
                    .parent()
                    .is_some_and(|p| p.kind() == "variable_declaration")
                {
                    scope = *function; // var, unlike let and const
                }
                node.child_by_field_name("name")
            }
            "formal_parameters" => {
                let mut cursor = node.walk();
                for param in node.named_children(&mut cursor) {
                    let pattern = param.child_by_field_name("pattern").unwrap_or(param);
                    collect_js_pattern_idents(pattern, ctx, &mut names);
                }
                None
            }
            "class_declaration" => node.child_by_field_name("name"),
            "import_clause" | "namespace_import" => node.named_child(0),
            "import_specifier" => node
                .child_by_field_name("alias")
                .or_else(|| node.child_by_field_name("name")),
            _ => return WalkControl::Continue,
        };
        if let Some(pattern) = binding {
            collect_js_pattern_idents(pattern, ctx, &mut names);
        }
        for name in names.drain(..) {
            if scope == root {
                module_json |= name == "JSON";
            } else {
                // A method's computed key is evaluated outside its parameters.
                let start = if node.kind() == "formal_parameters" {
                    node.start_position()
                } else {
                    scope.start_position()
                };
                shadows.push((start, scope.end_position(), name));
            }
        }
        WalkControl::Continue
    });
    ModuleBindings {
        module_functions,
        module_json,
        shadows,
    }
}

fn shadow_lookup(mut shadows: Vec<(Point, Point, String)>) -> impl FnMut(Point, &str) -> bool {
    shadows.sort_unstable();
    let mut shadows = shadows.into_iter().peekable();
    let mut shadow_end = HashMap::new();
    // Direct callees and bare receivers occur in source order. After entering a
    // scope the furthest end for each name covers all nested shadowing scopes.
    move |point, name| {
        while let Some((_, limit, binding)) = shadows.next_if(|(start, _, _)| *start <= point) {
            let end = shadow_end.entry(binding).or_insert(limit);
            *end = (*end).max(limit);
        }
        shadow_end.get(name).is_some_and(|end| point < *end)
    }
}

pub(super) fn js_tree(path: &Path, source: &str) -> Option<tree_sitter::Tree> {
    let lang = detect_file_lang(path)?;
    if !matches!(
        lang,
        FileLang::JavaScript | FileLang::TypeScript | FileLang::Tsx
    ) || source.len() > super::walk::MAX_AST_ANALYSIS_BYTES
    {
        return None;
    }
    super::extract::parse_tree_for_lang(lang, source)
}

/// Resolve JSON members and shadowed calls using lexical scopes. Declarations
/// after a use also shadow the global, and siblings on one line stay distinct.
pub(crate) fn module_call_exclusions(path: &Path, source: &str) -> Vec<(usize, usize)> {
    let (source, _) = super::walk::strip_utf8_bom(source);
    let Some(tree) = js_tree(path, source) else {
        return Vec::new();
    };
    let root = tree.root_node();
    let ctx = TsCtx::new(source, root.end_position().row + 1);
    let mut sites = Vec::new();
    let ModuleBindings {
        module_functions,
        module_json,
        shadows,
    } = module_bindings(root, &ctx, |node| {
        match node.kind() {
            "member_expression" => {
                if let Some(object) = node.child_by_field_name("object")
                    && object.kind() == "identifier"
                    && ctx.text(object) == "JSON"
                    && let Some(property) = node.child_by_field_name("property")
                    && matches!(ctx.text(property), "parse" | "stringify")
                {
                    sites.push((property.start_position(), "JSON", true));
                }
            }
            "call_expression" => {
                if let Some(callee) = node.child_by_field_name("function")
                    && callee.kind() == "identifier"
                {
                    sites.push((callee.start_position(), ctx.text(callee), false));
                }
            }
            _ => {}
        }
        WalkControl::Continue
    });
    let mut is_local = shadow_lookup(shadows);
    sites
        .into_iter()
        .filter_map(|(point, name, json_member)| {
            let local = is_local(point, name);
            let exclude = if json_member {
                !module_json && !local
            } else {
                local && module_functions.contains(name)
            };
            exclude.then_some((point.row + 1, point.column))
        })
        .collect()
}

fn simple_argument_count(node: Node<'_>) -> Option<usize> {
    let args = node.child_by_field_name("arguments")?;
    if args.kind() != "arguments" {
        return None;
    }
    let mut count = 0;
    for arg in args.named_children(&mut args.walk()) {
        match arg.kind() {
            "comment" => continue,
            "identifier" | "number" | "string" | "true" | "false" | "null" | "undefined"
            | "this" => count += 1,
            _ => return None,
        }
    }
    Some(count)
}

pub(super) fn call_sites<'a>(
    root: Node<'_>,
    source: &'a str,
    limit: usize,
    extract: impl Fn(Node<'_>) -> Option<agyrs_core::CallSite>,
) -> Option<Vec<agyrs_core::JsCallSpan<'a>>> {
    let ctx = TsCtx::new(source, root.end_position().row + 1);
    let mut sites = Vec::new();
    let bindings = module_bindings(root, &ctx, |node| {
        if matches!(node.kind(), "call_expression" | "new_expression")
            && let Some(site) = extract(node)
        {
            sites.push(agyrs_core::JsCallSpan {
                site,
                end_line: super::extract::node_line_span(node, usize::MAX).1,
                arguments: simple_argument_count(node),
                instance_binding: None,
            });
            if sites.len() > limit {
                return WalkControl::Stop;
            }
        }
        WalkControl::Continue
    });
    if sites.len() > limit {
        return None;
    }
    let mut is_local = shadow_lookup(bindings.shadows);
    sites.retain(|call| {
        let site = &call.site;
        // In a chained call such as other.group.greet(), greet isn't a binding.
        if site.dispatch == agyrs_core::CallDispatch::Dynamic && site.receiver.is_none() {
            return true;
        }
        let name = site.receiver.as_deref().unwrap_or(&site.name);
        !is_local(Point::new(site.line - 1, site.byte_column0), name)
    });
    Some(sites)
}

fn ts_member_is_private(node: Node<'_>, name: &str, ctx: &TsCtx<'_>) -> bool {
    if name.starts_with('#') {
        return true;
    }
    let mut c = node.walk();
    node.children(&mut c).any(|ch| {
        ch.kind() == "accessibility_modifier"
            && matches!(ctx.text(ch).trim(), "private" | "protected")
    })
}

fn ts_member_span_and_detail(
    node: Node<'_>,
    ctx: &TsCtx<'_>,
) -> ((usize, usize), usize, Option<String>) {
    let (mut start_line, end_line) = ctx.span(node);
    let decl_line = first_decl_line_skipping_decorators(node);
    let mut decorators = collect_preceding_sibling_decorators(node);
    decorators.extend(collect_child_decorators(node));
    if let Some(first) = decorators.first() {
        start_line = start_line.min(first.start_position().row + 1);
    }
    (
        (start_line, end_line),
        decl_line,
        summarize_ts_decorators(&decorators, ctx),
    )
}

pub(super) fn collect_ts_class_members(
    body: Node<'_>,
    ctx: &TsCtx<'_>,
    parent_exported: bool,
) -> Vec<OutlineSymbol> {
    let mut members = Vec::new();
    let mut cursor = body.walk();
    for node in body.named_children(&mut cursor) {
        let token = match node.kind() {
            "method_definition" | "method_signature" | "abstract_method_signature" => {
                node.child_by_field_name("name")
            }
            "public_field_definition" | "field_definition"
                if node
                    .child_by_field_name("value")
                    .map(unwrap_parens)
                    .is_some_and(is_js_fn_expr) =>
            {
                node.child_by_field_name("name")
                    .or_else(|| node.child_by_field_name("property"))
            }
            _ => None,
        };
        if let Some(token) = token
            && let Some(name) = ctx.clean_text(token)
        {
            let exported = parent_exported && !ts_member_is_private(node, &name, ctx);
            let (span, decl_line, detail) = ts_member_span_and_detail(node, ctx);
            let mut sym = make_symbol("method", name, span, exported, detail, Vec::new());
            sym.decl_line = decl_line;
            let pos = token.start_position();
            sym.name_position = Some((pos.row as u32 + 1, pos.column as u32));
            members.push(sym);
        }
    }
    members
}

/// Test helpers often contain assertions inside exported functions or classes. Only
/// inspect code executed by loading the module itself, including top-level runners.
pub(crate) fn has_test_entrypoint(path: &Path, source: &str) -> bool {
    use super::walk::{MAX_AST_ANALYSIS_BYTES, WalkControl, strip_utf8_bom, walk_tree_preorder};

    let Some(lang @ (FileLang::JavaScript | FileLang::TypeScript | FileLang::Tsx)) =
        detect_file_lang(path)
    else {
        return false;
    };
    let (source, _) = strip_utf8_bom(source);
    if source.len() > MAX_AST_ANALYSIS_BYTES {
        return false;
    }
    let Some(tree) = super::extract::parse_tree_for_lang(lang, source) else {
        return false;
    };
    let mut found = false;
    walk_tree_preorder(tree.root_node(), |node| {
        if (is_js_fn_expr(node) && !is_immediately_invoked(node))
            || is_js_class_expr(node)
            || matches!(
                node.kind(),
                "function_declaration" | "generator_function_declaration" | "method_definition"
            )
        {
            return WalkControl::SkipChildren;
        }
        if node.kind() == "throw_statement"
            || (node.kind() == "call_expression" && is_module_check_call(node, source))
        {
            found = true;
            return WalkControl::Stop;
        }
        WalkControl::Continue
    });
    found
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
fn is_module_check_call(call: Node<'_>, source: &str) -> bool {
    let Some(callee) = call.child_by_field_name("function").map(unwrap_parens) else {
        return false;
    };
    let text = callee.utf8_text(source.as_bytes()).unwrap_or("");
    let is_test_api = |name: &str| {
        matches!(
            name.trim(),
            "test" | "it" | "suite" | "describe" | "assert" | "expect"
        )
    };
    match callee.kind() {
        "identifier" => is_test_api(text) || matches!(text, "main" | "runTests"),
        "member_expression" => {
            text.split('.').next().is_some_and(is_test_api)
                || callee
                    .child_by_field_name("property")
                    .and_then(|p| p.utf8_text(source.as_bytes()).ok())
                    .is_some_and(is_test_api)
        }
        _ => false,
    }
}

fn try_extract_js_test_call(
    expr: Node<'_>,
    ctx: &TsCtx<'_>,
    depth: usize,
    out: &mut Vec<OutlineSymbol>,
) {
    if expr.kind() != "call_expression" {
        return;
    }
    let Some(func) = expr.child_by_field_name("function") else {
        return;
    };
    let kind = match ctx.text(func).trim().split('.').next().unwrap_or("") {
        "describe" | "suite" => "suite",
        "it" | "test" => "test",
        _ => return,
    };
    let Some(args) = expr.child_by_field_name("arguments") else {
        return;
    };
    let Some(first_arg) = args
        .named_child(0)
        .filter(|n| matches!(n.kind(), "string" | "template_string"))
    else {
        return;
    };
    let label = clean_name(strip_quotes(ctx.text(first_arg)), 64);
    if label.is_empty() {
        return;
    }
    let mut children = Vec::new();
    if kind == "suite"
        && depth == 0
        && let Some(cb) = args.named_child(1)
        && let Some(body) = cb.child_by_field_name("body")
    {
        let mut c = body.walk();
        for stmt in body.named_children(&mut c) {
            if stmt.kind() == "expression_statement"
                && let Some(inner) = stmt.named_child(0)
            {
                try_extract_js_test_call(inner, ctx, depth + 1, &mut children);
            }
        }
    }
    out.push(make_symbol(
        kind,
        label,
        ctx.span(expr),
        false,
        None,
        children,
    ));
}
