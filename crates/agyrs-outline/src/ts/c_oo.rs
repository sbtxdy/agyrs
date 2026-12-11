//! Tree-sitter AST extractors for C, C++, Java, C#, PHP, and Ruby.

use agyrs_core::OutlineSymbol;
use tree_sitter::Node;

use super::extract::{MAX_CONTAINER_DEPTH, TsCtx, leaf_symbol, make_symbol};
use super::fields::{extract_c_cpp_type_fields, extract_oo_type_fields};

// ---------- C / C++ ----------

pub(crate) fn extract_c_cpp_from_root(root: Node<'_>, ctx: &TsCtx<'_>) -> Vec<OutlineSymbol> {
    let mut out = Vec::new();
    collect_c_cpp_items(root, ctx, false, true, 0, &mut out);
    out
}

fn c_has_static_storage(node: Node<'_>, ctx: &TsCtx<'_>) -> bool {
    let mut c = node.walk();
    node.children(&mut c)
        .any(|ch| ch.kind() == "storage_class_specifier" && ctx.text(ch).trim() == "static")
}

pub(crate) fn c_contains_func_declarator(node: Node<'_>) -> bool {
    node.kind() == "function_declarator"
        || node
            .child_by_field_name("declarator")
            .is_some_and(c_contains_func_declarator)
}

pub(super) fn c_declarator_name_node<'tree>(node: Node<'tree>) -> Option<Node<'tree>> {
    match node.kind() {
        "identifier"
        | "field_identifier"
        | "type_identifier"
        | "qualified_identifier"
        | "destructor_name"
        | "operator_name"
        | "template_function" => Some(node),
        _ => {
            if let Some(inner) = node
                .child_by_field_name("declarator")
                .or_else(|| node.child_by_field_name("name"))
            {
                return c_declarator_name_node(inner);
            }
            let mut c = node.walk();
            node.named_children(&mut c).find_map(c_declarator_name_node)
        }
    }
}

fn extract_c_declarator_name(node: Node<'_>, ctx: &TsCtx<'_>) -> Option<String> {
    c_declarator_name_node(node).and_then(|n| ctx.clean_text(n))
}

fn emit_c_callable(
    node: Node<'_>,
    decl: Node<'_>,
    ctx: &TsCtx<'_>,
    in_class: bool,
    current_public: bool,
    span: (usize, usize),
    out: &mut Vec<OutlineSymbol>,
) {
    if let Some(name) = extract_c_declarator_name(decl, ctx) {
        let kind = if in_class { "method" } else { "function" };
        let exported = if in_class {
            current_public
        } else {
            !c_has_static_storage(node, ctx)
        };
        let mut sym = leaf_symbol(kind, name, span, exported);
        sym.decl_line = node.start_position().row + 1;
        out.push(sym);
    }
}

fn collect_c_cpp_items(
    container: Node<'_>,
    ctx: &TsCtx<'_>,
    in_class: bool,
    default_public: bool,
    depth: usize,
    out: &mut Vec<OutlineSymbol>,
) {
    let mut current_public = default_public;
    let mut cursor = container.walk();
    for node in container.named_children(&mut cursor) {
        if node.kind() == "access_specifier" {
            current_public = ctx.text(node).trim().starts_with("public");
            continue;
        }
        collect_c_cpp_node(node, ctx, in_class, current_public, depth, None, out);
    }
}

fn collect_c_cpp_node(
    node: Node<'_>,
    ctx: &TsCtx<'_>,
    in_class: bool,
    current_public: bool,
    depth: usize,
    outer_span: Option<(usize, usize)>,
    out: &mut Vec<OutlineSymbol>,
) {
    let span = outer_span.unwrap_or_else(|| ctx.span(node));
    match node.kind() {
        "preproc_ifdef" | "preproc_if" | "preproc_else" | "preproc_elif" | "preproc_elifdef" => {
            let name_id = node.child_by_field_name("name").map(|n| n.id());
            let cond_id = node.child_by_field_name("condition").map(|n| n.id());
            let mut cur_pub = current_public;
            let mut c = node.walk();
            for ch in node.named_children(&mut c) {
                let id = ch.id();
                if name_id == Some(id) || cond_id == Some(id) {
                    continue;
                }
                if ch.kind() == "access_specifier" {
                    cur_pub = ctx.text(ch).trim().starts_with("public");
                    continue;
                }
                let child_pub = if matches!(
                    ch.kind(),
                    "preproc_else" | "preproc_elif" | "preproc_elifdef"
                ) {
                    current_public
                } else {
                    cur_pub
                };
                collect_c_cpp_node(ch, ctx, in_class, child_pub, depth, None, out);
            }
        }
        "template_declaration" => {
            let mut c = node.walk();
            for ch in node.named_children(&mut c) {
                if ch.kind() != "template_parameter_list" && ch.kind() != "requires_clause" {
                    collect_c_cpp_node(ch, ctx, in_class, current_public, depth, Some(span), out);
                }
            }
        }
        "linkage_specification" => {
            if let Some(body) = node.child_by_field_name("body") {
                if body.kind() == "declaration_list" {
                    collect_c_cpp_items(body, ctx, in_class, current_public, depth, out);
                } else {
                    collect_c_cpp_node(body, ctx, in_class, current_public, depth, Some(span), out);
                }
            }
        }
        "namespace_definition" => {
            let name = ctx
                .field_text(node, "name")
                .unwrap_or_else(|| "<anonymous>".to_string());
            let mut children = Vec::new();
            if depth < MAX_CONTAINER_DEPTH
                && let Some(body) = node.child_by_field_name("body")
            {
                collect_c_cpp_items(body, ctx, false, true, depth + 1, &mut children);
            }
            out.push(make_symbol("namespace", name, span, true, None, children));
        }
        "class_specifier" | "struct_specifier" | "union_specifier" | "enum_specifier" => {
            emit_c_cpp_type_spec(node, ctx, current_public, depth, span, out);
        }
        "type_definition" => {
            if let Some(decl) = node.child_by_field_name("declarator")
                && let Some(name) = extract_c_declarator_name(decl, ctx)
            {
                let mut sym = leaf_symbol("type", name, span, current_public);
                sym.decl_line = node.start_position().row + 1;
                if let Some(ty) = node.child_by_field_name("type")
                    && matches!(
                        ty.kind(),
                        "struct_specifier" | "union_specifier" | "enum_specifier"
                    )
                {
                    sym.fields = extract_c_cpp_type_fields(ty, ctx);
                }
                out.push(sym);
            }
        }
        "alias_declaration" => {
            if let Some(name) = ctx.field_text(node, "name") {
                let mut sym = leaf_symbol("type", name, span, current_public);
                sym.decl_line = node.start_position().row + 1;
                out.push(sym);
            }
        }
        "function_definition" => {
            if let Some(decl) = node.child_by_field_name("declarator") {
                emit_c_callable(node, decl, ctx, in_class, current_public, span, out);
            }
        }
        "field_declaration" | "declaration" => {
            if let Some(decl) = node.child_by_field_name("declarator")
                && c_contains_func_declarator(decl)
            {
                emit_c_callable(node, decl, ctx, in_class, current_public, span, out);
                return;
            }
            if (!in_class || node.child_by_field_name("declarator").is_none())
                && let Some(ty) = node.child_by_field_name("type")
                && matches!(
                    ty.kind(),
                    "class_specifier" | "struct_specifier" | "union_specifier" | "enum_specifier"
                )
            {
                emit_c_cpp_type_spec(ty, ctx, current_public, depth, span, out);
            }
        }
        "preproc_function_def" => {
            if let Some(name) = ctx.field_text(node, "name") {
                out.push(leaf_symbol("macro", name, span, true));
            }
        }
        _ => {}
    }
}

fn emit_c_cpp_type_spec(
    node: Node<'_>,
    ctx: &TsCtx<'_>,
    current_public: bool,
    depth: usize,
    span: (usize, usize),
    out: &mut Vec<OutlineSymbol>,
) {
    let Some(body) = node.child_by_field_name("body") else {
        return;
    };
    let Some(name) = ctx.field_text(node, "name") else {
        return;
    };
    let kind = match node.kind() {
        "class_specifier" => "class",
        "struct_specifier" => "struct",
        "union_specifier" => "union",
        "enum_specifier" => "enum",
        _ => return,
    };
    let mut children = Vec::new();
    if depth < MAX_CONTAINER_DEPTH && matches!(node.kind(), "class_specifier" | "struct_specifier")
    {
        let member_default_pub = node.kind() == "struct_specifier";
        collect_c_cpp_items(
            body,
            ctx,
            true,
            member_default_pub,
            depth + 1,
            &mut children,
        );
    }
    let mut sym = make_symbol(kind, name, span, current_public, None, children);
    sym.decl_line = node.start_position().row + 1;
    if matches!(
        node.kind(),
        "struct_specifier" | "union_specifier" | "enum_specifier"
    ) {
        sym.fields = extract_c_cpp_type_fields(node, ctx);
    }
    out.push(sym);
}

// ---------- Java & C# (unified OO extractor) ----------

#[derive(Clone, Copy)]
struct InterfaceVis {
    in_interface: bool,
    parent_exported: bool,
}

impl InterfaceVis {
    const ROOT: Self = Self {
        in_interface: false,
        parent_exported: true,
    };
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OoDialect {
    Java,
    CSharp,
}

impl OoDialect {
    fn has_modifier(self, node: Node<'_>, ctx: &TsCtx<'_>, target: &str) -> bool {
        let mut c = node.walk();
        match self {
            Self::Java => node.children(&mut c).any(|ch| {
                ch.kind() == "modifiers" && ctx.text(ch).split_whitespace().any(|w| w == target)
            }),
            Self::CSharp => node
                .children(&mut c)
                .any(|ch| ch.kind() == "modifier" && ctx.text(ch).trim() == target),
        }
    }

    fn is_public(self, node: Node<'_>, ctx: &TsCtx<'_>) -> bool {
        self.has_modifier(node, ctx, "public")
    }

    fn is_non_public(self, node: Node<'_>, ctx: &TsCtx<'_>) -> bool {
        self.has_modifier(node, ctx, "private")
            || self.has_modifier(node, ctx, "protected")
            || (self == Self::CSharp && self.has_modifier(node, ctx, "internal"))
    }

    fn member_exported(
        self,
        node: Node<'_>,
        ctx: &TsCtx<'_>,
        default_pub_in_iface: bool,
        vis: InterfaceVis,
    ) -> bool {
        if default_pub_in_iface {
            vis.parent_exported && !self.is_non_public(node, ctx)
        } else {
            vis.parent_exported && self.is_public(node, ctx)
        }
    }

    fn decl_line(self, node: Node<'_>) -> usize {
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            let k = ch.kind();
            if k.contains("comment") {
                continue;
            }
            match self {
                Self::Java if k == "modifiers" => {
                    let mut mc = ch.walk();
                    for mch in ch.children(&mut mc) {
                        let mk = mch.kind();
                        if !matches!(mk, "annotation" | "marker_annotation")
                            && !mk.contains("comment")
                        {
                            return mch.start_position().row + 1;
                        }
                    }
                }
                Self::CSharp if k == "attribute_list" => {}
                _ => return ch.start_position().row + 1,
            }
        }
        node.start_position().row + 1
    }
}

pub(crate) fn extract_java_from_root(root: Node<'_>, ctx: &TsCtx<'_>) -> Vec<OutlineSymbol> {
    extract_oo_from_root(OoDialect::Java, root, ctx)
}

pub(crate) fn extract_csharp_from_root(root: Node<'_>, ctx: &TsCtx<'_>) -> Vec<OutlineSymbol> {
    extract_oo_from_root(OoDialect::CSharp, root, ctx)
}

fn extract_oo_from_root(dialect: OoDialect, root: Node<'_>, ctx: &TsCtx<'_>) -> Vec<OutlineSymbol> {
    let mut out = Vec::new();
    collect_oo_nodes(root, ctx, dialect, 0, InterfaceVis::ROOT, &mut out);
    out
}

fn collect_oo_nodes(
    container: Node<'_>,
    ctx: &TsCtx<'_>,
    dialect: OoDialect,
    depth: usize,
    vis: InterfaceVis,
    out: &mut Vec<OutlineSymbol>,
) {
    let mut cursor = container.walk();
    for node in container.named_children(&mut cursor) {
        let span = ctx.span(node);
        match node.kind() {
            "namespace_declaration" | "file_scoped_namespace_declaration" => {
                if let Some(name) = ctx.field_text(node, "name") {
                    let mut children = Vec::new();
                    if depth < MAX_CONTAINER_DEPTH {
                        let body = if node.kind() == "file_scoped_namespace_declaration" {
                            Some(node)
                        } else {
                            node.child_by_field_name("body")
                        };
                        if let Some(body) = body {
                            collect_oo_nodes(
                                body,
                                ctx,
                                dialect,
                                depth + 1,
                                InterfaceVis::ROOT,
                                &mut children,
                            );
                        }
                    }
                    out.push(make_symbol("namespace", name, span, true, None, children));
                }
            }
            "class_declaration"
            | "struct_declaration"
            | "interface_declaration"
            | "enum_declaration"
            | "record_declaration"
            | "annotation_type_declaration" => {
                let Some(name) = ctx.field_text(node, "name") else {
                    continue;
                };
                let is_iface = matches!(
                    node.kind(),
                    "interface_declaration" | "annotation_type_declaration"
                );
                let kind = match node.kind() {
                    "class_declaration" => "class",
                    "struct_declaration" => "struct",
                    "interface_declaration" | "annotation_type_declaration" => "interface",
                    "enum_declaration" => "enum",
                    "record_declaration" => "record",
                    _ => "type",
                };
                let exported = dialect.member_exported(node, ctx, is_iface, vis);
                let mut children = Vec::new();
                let descend = depth < MAX_CONTAINER_DEPTH
                    && !(dialect == OoDialect::CSharp && node.kind() == "enum_declaration");
                if descend && let Some(body) = node.child_by_field_name("body") {
                    let child_vis = InterfaceVis {
                        in_interface: is_iface,
                        parent_exported: exported,
                    };
                    if body.kind() == "enum_body" {
                        let mut c = body.walk();
                        for ch in body.named_children(&mut c) {
                            if ch.kind() == "enum_body_declarations" {
                                collect_oo_nodes(
                                    ch,
                                    ctx,
                                    dialect,
                                    depth + 1,
                                    child_vis,
                                    &mut children,
                                );
                            }
                        }
                    } else {
                        collect_oo_nodes(body, ctx, dialect, depth + 1, child_vis, &mut children);
                    }
                }
                let mut sym = make_symbol(kind, name, span, exported, None, children);
                sym.decl_line = dialect.decl_line(node);
                if matches!(kind, "enum" | "interface" | "struct") {
                    sym.fields = extract_oo_type_fields(node, ctx, kind);
                }
                out.push(sym);
            }
            "delegate_declaration" => {
                if let Some(name) = ctx.field_text(node, "name") {
                    let exported = vis.parent_exported && dialect.is_public(node, ctx);
                    let mut sym = leaf_symbol("delegate", name, span, exported);
                    sym.decl_line = dialect.decl_line(node);
                    out.push(sym);
                }
            }
            "method_declaration"
            | "constructor_declaration"
            | "annotation_type_element_declaration"
            | "property_declaration" => {
                if let Some(name) = ctx.field_text(node, "name") {
                    let kind = if node.kind() == "property_declaration" {
                        "property"
                    } else {
                        "method"
                    };
                    let exported = dialect.member_exported(node, ctx, vis.in_interface, vis);
                    let mut sym = leaf_symbol(kind, name, span, exported);
                    sym.decl_line = dialect.decl_line(node);
                    out.push(sym);
                }
            }
            _ => {}
        }
    }
}

// ---------- PHP ----------

pub(crate) fn extract_php_from_root(root: Node<'_>, ctx: &TsCtx<'_>) -> Vec<OutlineSymbol> {
    let mut out = Vec::new();
    collect_php_nodes(root, ctx, 0, &mut out);
    out
}

fn php_is_public(node: Node<'_>, ctx: &TsCtx<'_>) -> bool {
    let mut c = node.walk();
    !node.children(&mut c).any(|ch| {
        ch.kind() == "visibility_modifier" && matches!(ctx.text(ch).trim(), "private" | "protected")
    })
}

fn collect_php_nodes(
    container: Node<'_>,
    ctx: &TsCtx<'_>,
    depth: usize,
    out: &mut Vec<OutlineSymbol>,
) {
    let mut cursor = container.walk();
    for node in container.named_children(&mut cursor) {
        let span = ctx.span(node);
        match node.kind() {
            "namespace_definition" => {
                let name = ctx
                    .field_text(node, "name")
                    .unwrap_or_else(|| "global".to_string());
                let mut children = Vec::new();
                if depth < MAX_CONTAINER_DEPTH
                    && let Some(body) = node.child_by_field_name("body")
                {
                    collect_php_nodes(body, ctx, depth + 1, &mut children);
                }
                out.push(make_symbol("namespace", name, span, true, None, children));
            }
            "class_declaration"
            | "interface_declaration"
            | "trait_declaration"
            | "enum_declaration" => {
                if let Some(name) = ctx.field_text(node, "name") {
                    let kind = match node.kind() {
                        "class_declaration" => "class",
                        "interface_declaration" => "interface",
                        "trait_declaration" => "trait",
                        "enum_declaration" => "enum",
                        _ => "type",
                    };
                    let mut children = Vec::new();
                    if depth < MAX_CONTAINER_DEPTH
                        && let Some(body) = node.child_by_field_name("body")
                    {
                        collect_php_nodes(body, ctx, depth + 1, &mut children);
                    }
                    let mut sym = make_symbol(kind, name, span, true, None, children);
                    if kind == "enum" {
                        sym.fields = extract_oo_type_fields(node, ctx, "enum");
                    }
                    out.push(sym);
                }
            }
            "function_definition" => {
                if let Some(name) = ctx.field_text(node, "name") {
                    out.push(leaf_symbol("function", name, span, true));
                }
            }
            "method_declaration" => {
                if let Some(name) = ctx.field_text(node, "name") {
                    out.push(leaf_symbol("method", name, span, php_is_public(node, ctx)));
                }
            }
            _ => {}
        }
    }
}

// ---------- Ruby ----------

pub(crate) fn extract_ruby_from_root(root: Node<'_>, ctx: &TsCtx<'_>) -> Vec<OutlineSymbol> {
    let mut out = Vec::new();
    collect_ruby_nodes(root, ctx, false, 0, &mut out);
    out
}

fn collect_ruby_nodes(
    container: Node<'_>,
    ctx: &TsCtx<'_>,
    in_scope: bool,
    depth: usize,
    out: &mut Vec<OutlineSymbol>,
) {
    let mut current_public = true;
    let mut cursor = container.walk();
    for node in container.named_children(&mut cursor) {
        let span = ctx.span(node);
        match node.kind() {
            "identifier" if in_scope => match ctx.text(node).trim() {
                "private" | "protected" => current_public = false,
                "public" => current_public = true,
                _ => {}
            },
            "call" if in_scope => {
                let method_word = node
                    .child_by_field_name("method")
                    .map(|m| ctx.text(m).trim())
                    .unwrap_or("");
                if matches!(method_word, "private" | "protected" | "public")
                    && let Some(args) = node.child_by_field_name("arguments")
                {
                    let vis = method_word == "public";
                    let mut c = args.walk();
                    for arg in args.named_children(&mut c) {
                        if arg.kind() == "method"
                            && let Some(name) = ctx.field_text(arg, "name")
                        {
                            out.push(leaf_symbol("method", name, ctx.span(node), vis));
                        }
                    }
                }
            }
            "module" | "class" | "singleton_class" => {
                let (kind, name) = match node.kind() {
                    "module" => ("module", ctx.field_text(node, "name")),
                    "class" => ("class", ctx.field_text(node, "name")),
                    _ => (
                        "class",
                        ctx.field_text(node, "value").map(|v| format!("<< {v}")),
                    ),
                };
                if let Some(name) = name {
                    let mut children = Vec::new();
                    if depth < MAX_CONTAINER_DEPTH
                        && let Some(body) = node.child_by_field_name("body")
                    {
                        collect_ruby_nodes(body, ctx, true, depth + 1, &mut children);
                    }
                    out.push(make_symbol(kind, name, span, true, None, children));
                }
            }
            "method" => {
                if let Some(name) = ctx.field_text(node, "name") {
                    let kind = if in_scope { "method" } else { "function" };
                    out.push(leaf_symbol(kind, name, span, current_public));
                }
            }
            "singleton_method" => {
                if let Some(name) = ctx.field_text(node, "name") {
                    let display = match ctx.field_text(node, "object") {
                        Some(obj) => format!("{obj}.{name}"),
                        None => name,
                    };
                    out.push(leaf_symbol("method", display, span, current_public));
                }
            }
            _ => {}
        }
    }
}
