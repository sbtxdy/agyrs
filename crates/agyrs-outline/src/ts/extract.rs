//! Tree-sitter AST helpers and extractors for TS/TSX/JS, Rust, Python, and Go.

use agyrs_core::OutlineSymbol;
use agyrs_core::budget::slice_safe_chars;
use agyrs_core::lang::FileLang;
use std::cell::RefCell;
use tree_sitter::{Node, Parser, Tree};

use super::fields::{
    extract_go_type_fields, extract_python_class_fields, extract_rust_enum_variants,
    extract_rust_struct_fields,
};
use super::walk::tree_sitter_language;
use super::{c_oo, js};

#[cfg(test)]
#[path = "../tests/long_symbol_names.rs"]
mod long_symbol_names;

const TS_PARSER_SLOTS: usize = 19;

thread_local! {
    static TS_PARSERS: RefCell<[Option<Parser>; TS_PARSER_SLOTS]> =
        const { RefCell::new([const { None }; TS_PARSER_SLOTS]) };
}

fn ts_lang_slot(lang: FileLang) -> Option<usize> {
    match lang {
        FileLang::TypeScript => Some(0),
        FileLang::Tsx => Some(1),
        FileLang::JavaScript => Some(2),
        FileLang::Rust => Some(3),
        FileLang::Python => Some(4),
        FileLang::Go => Some(5),
        FileLang::C => Some(6),
        FileLang::Cpp => Some(7),
        FileLang::Java => Some(8),
        FileLang::CSharp => Some(9),
        FileLang::Html => Some(10),
        FileLang::Css => Some(11),
        FileLang::Json => Some(12),
        FileLang::Toml => Some(13),
        FileLang::Yaml => Some(14),
        FileLang::Bash => Some(15),
        FileLang::Php => Some(16),
        FileLang::Ruby => Some(17),
        FileLang::PowerShell => Some(18),
        _ => None,
    }
}

pub(crate) fn is_ts_lang(lang: FileLang) -> bool {
    ts_lang_slot(lang).is_some()
}

pub(crate) const MAX_CONTAINER_DEPTH: usize = 8;

pub(crate) struct TsCtx<'a> {
    pub src: &'a [u8],
    pub total_lines: usize,
}

impl<'a> TsCtx<'a> {
    pub(crate) fn new(source: &'a str, total_lines: usize) -> Self {
        Self {
            src: source.as_bytes(),
            total_lines,
        }
    }

    pub(crate) fn text(&self, node: Node<'_>) -> &'a str {
        node.utf8_text(self.src).unwrap_or("")
    }

    pub(crate) fn clean_text(&self, node: Node<'_>) -> Option<String> {
        let cleaned = clean_identifier(self.text(node));
        (!cleaned.is_empty()).then_some(cleaned)
    }

    pub(crate) fn field_text(&self, node: Node<'_>, field: &str) -> Option<String> {
        self.clean_text(node.child_by_field_name(field)?)
    }

    pub(crate) fn span(&self, node: Node<'_>) -> (usize, usize) {
        node_line_span(node, self.total_lines)
    }
}

fn new_parser_for_lang(lang: FileLang) -> Option<Parser> {
    let ts_lang = tree_sitter_language(lang)?;
    let mut parser = Parser::new();
    parser.set_language(&ts_lang).ok()?;
    Some(parser)
}

/// Parses `source` using a thread-local `Parser` already configured for `lang`.
pub(crate) fn parse_tree_for_lang(lang: FileLang, source: &str) -> Option<Tree> {
    let slot_idx = ts_lang_slot(lang)?;
    TS_PARSERS.with(|cell| {
        if let Ok(mut pool) = cell.try_borrow_mut() {
            let slot = &mut pool[slot_idx];
            if slot.is_none() {
                *slot = Some(new_parser_for_lang(lang)?);
            }
            return slot.as_mut()?.parse(source, None);
        }
        new_parser_for_lang(lang)?.parse(source, None)
    })
}

pub(crate) fn node_line_span(node: Node<'_>, total_lines: usize) -> (usize, usize) {
    let start_pos = node.start_position();
    let end_pos = node.end_position();
    let start_line = start_pos.row + 1;
    let mut end_row = end_pos.row;
    if end_pos.column == 0 && end_row > start_pos.row {
        end_row -= 1;
    }
    let upper = total_lines.max(start_line);
    let end_line = (end_row + 1).clamp(start_line, upper);
    (start_line, end_line)
}

// Index keys and their owners must survive a round trip through symbol lookup.
// Only display labels (decorators, snippets, etc.) take a character limit.
pub(crate) fn clean_identifier(raw: &str) -> String {
    let mut out = String::new();
    for word in raw.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

pub(crate) fn clean_name(raw: &str, max_chars: usize) -> String {
    let mut name = clean_identifier(raw);
    name.truncate(slice_safe_chars(&name, max_chars).len());
    name
}

pub(crate) fn format_compact_tag(raw: &str, max_chars: usize) -> String {
    let mut compact = String::new();
    for word in raw.split_whitespace() {
        if !compact.is_empty() {
            let first = word.as_bytes()[0];
            if matches!(first, b')' | b']') && compact.ends_with(',') {
                compact.pop();
            }
            let tight = compact
                .as_bytes()
                .last()
                .is_some_and(|&prev| matches!(prev, b'(' | b'[' | b'#'))
                || matches!(first, b')' | b']' | b',' | b';');
            if !tight {
                compact.push(' ');
            }
        }
        compact.push_str(word);
    }
    if compact.chars().count() <= max_chars {
        return compact;
    }
    let suffix = if compact.starts_with("#[") && compact.ends_with(']') {
        if compact.contains('(') && compact.ends_with(")]") {
            "...)]"
        } else {
            "...]"
        }
    } else if compact.starts_with('@') && compact.contains('(') && compact.ends_with(')') {
        "...)"
    } else {
        "..."
    };
    let keep = max_chars.saturating_sub(suffix.len());
    let cut = slice_safe_chars(&compact, keep).trim_end_matches([' ', ',', '.']);
    format!("{cut}{suffix}")
}

pub(crate) fn summarize_tag_list(tags: &[String]) -> Option<String> {
    if tags.is_empty() {
        return None;
    }
    const MAX_SHOWN_TAGS: usize = 2;
    let shown = tags[..tags.len().min(MAX_SHOWN_TAGS)].join(", ");
    if tags.len() > MAX_SHOWN_TAGS {
        Some(format!("{shown}, +{}", tags.len() - MAX_SHOWN_TAGS))
    } else {
        Some(shown)
    }
}

pub(crate) fn strip_quotes(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\''))
            || (trimmed.starts_with('`') && trimmed.ends_with('`')))
    {
        &trimmed[1..trimmed.len() - 1]
    } else {
        trimmed
    }
}

pub(crate) fn make_symbol(
    kind: impl Into<String>,
    name: impl Into<String>,
    span: (usize, usize),
    exported: bool,
    detail: Option<String>,
    children: Vec<OutlineSymbol>,
) -> OutlineSymbol {
    let (start_line, end_line) = span;
    OutlineSymbol {
        name: name.into(),
        kind: kind.into(),
        start_line,
        end_line: end_line.max(start_line),
        decl_line: start_line,
        exported,
        inline_test: false,
        name_position: None,
        detail,
        fields: Vec::new(),
        children,
    }
}

pub(crate) fn leaf_symbol(
    kind: impl Into<String>,
    name: impl Into<String>,
    span: (usize, usize),
    exported: bool,
) -> OutlineSymbol {
    make_symbol(kind, name, span, exported, None, Vec::new())
}

pub(crate) fn shift_symbol_positions(
    symbols: &mut [OutlineSymbol],
    line_offset: usize,
    first_column: usize,
) {
    if line_offset == 0 && first_column == 0 {
        return;
    }
    for sym in symbols {
        sym.start_line += line_offset;
        sym.end_line += line_offset;
        if sym.decl_line > 0 {
            sym.decl_line += line_offset;
        }
        if let Some((line, column)) = &mut sym.name_position {
            if *line == 1 {
                *column += first_column as u32;
            }
            *line += line_offset as u32;
        }
        shift_symbol_positions(&mut sym.children, line_offset, first_column);
    }
}

pub(crate) fn extract_code_symbols_from_root(
    lang: FileLang,
    root: Node<'_>,
    ctx: &TsCtx<'_>,
) -> Vec<OutlineSymbol> {
    match lang {
        FileLang::TypeScript | FileLang::Tsx | FileLang::JavaScript => {
            js::extract_ts_js_from_root(root, ctx)
        }
        FileLang::Rust => extract_rust_from_root(root, ctx),
        FileLang::Python => extract_python_from_root(root, ctx),
        FileLang::Go => extract_go_from_root(root, ctx),
        FileLang::C | FileLang::Cpp => c_oo::extract_c_cpp_from_root(root, ctx),
        FileLang::Java => c_oo::extract_java_from_root(root, ctx),
        FileLang::CSharp => c_oo::extract_csharp_from_root(root, ctx),
        FileLang::Php => c_oo::extract_php_from_root(root, ctx),
        FileLang::Ruby => c_oo::extract_ruby_from_root(root, ctx),
        FileLang::PowerShell => super::powershell::symbols(root, ctx, 0),
        _ => Vec::new(),
    }
}

pub(crate) fn extract_code_symbols(
    lang: FileLang,
    source: &str,
    total_lines: usize,
) -> Vec<OutlineSymbol> {
    let Some(tree) = parse_tree_for_lang(lang, source) else {
        return Vec::new();
    };
    let ctx = TsCtx::new(source, total_lines);
    extract_code_symbols_from_root(lang, tree.root_node(), &ctx)
}

pub(crate) fn extract_ts_js_from_str(
    lang: FileLang,
    source: &str,
    total_lines: usize,
) -> Vec<OutlineSymbol> {
    let ts_lang = match lang {
        FileLang::Tsx => FileLang::Tsx,
        FileLang::JavaScript => FileLang::JavaScript,
        _ => FileLang::TypeScript,
    };
    extract_code_symbols(ts_lang, source, total_lines)
}

// ---------- Rust ----------

fn extract_rust_from_root(root: Node<'_>, ctx: &TsCtx<'_>) -> Vec<OutlineSymbol> {
    let mut out = Vec::new();
    collect_rust_items(root, ctx, 0, RustItemWalk::default(), &mut out);
    out
}

pub(super) fn rust_has_visibility(node: Node<'_>) -> bool {
    let mut c = node.walk();
    node.children(&mut c)
        .any(|ch| ch.kind() == "visibility_modifier")
}

pub(super) fn rust_has_cfg_test(node: Node<'_>, src: &[u8]) -> bool {
    rust_has_test_attr(node, src, false)
}

pub(crate) fn rust_is_test_item(node: Node<'_>, src: &[u8]) -> bool {
    rust_has_test_attr(node, src, node.kind() == "function_item")
}

fn rust_has_test_attr(node: Node<'_>, src: &[u8], include_test_functions: bool) -> bool {
    let mut prev = node.prev_named_sibling();
    while let Some(sib) = prev {
        match sib.kind() {
            "attribute_item" => {
                let raw = sib.utf8_text(src).unwrap_or("");
                if agyrs_core::lang::is_rust_cfg_test_attr(raw)
                    || (include_test_functions
                        && rust_attr_head(raw).is_some_and(|head| {
                            let path = head.split(['(', '=']).next().unwrap_or_default().trim();
                            matches!(
                                path.rsplit("::").next().map(str::trim),
                                Some("test" | "rstest" | "test_case")
                            )
                        }))
                {
                    return true;
                }
            }
            "line_comment" | "block_comment" => {}
            _ => break,
        }
        prev = sib.prev_named_sibling();
    }
    false
}

pub(super) fn rust_impl_symbol_name(node: Node<'_>, src: &[u8]) -> Option<(String, bool)> {
    let field = |name: &str| {
        let raw = node.child_by_field_name(name)?.utf8_text(src).ok()?;
        let cleaned = clean_identifier(raw);
        (!cleaned.is_empty()).then_some(cleaned)
    };
    let ty = field("type").unwrap_or_default();
    let trait_name = field("trait");
    let is_trait_impl = trait_name.is_some();
    let name = match trait_name {
        Some(tr) if !ty.is_empty() => format!("{tr} for {ty}"),
        Some(tr) => tr,
        None => ty,
    };
    (!name.is_empty()).then_some((name, is_trait_impl))
}

fn rust_attr_head(raw: &str) -> Option<&str> {
    raw.trim()
        .strip_prefix("#[")
        .and_then(|s| s.strip_suffix(']'))
        .map(str::trim)
}

/// Ordinary outlines summarize attributes. On an ambiguous read, collect cfg
/// predicates instead, including conditions inherited from enclosing items.
pub(crate) fn rust_symbols_with_conditions(source: &str) -> Vec<OutlineSymbol> {
    let mut symbols = Vec::new();
    if let Some(tree) = parse_tree_for_lang(FileLang::Rust, source) {
        let ctx = TsCtx::new(source, source.lines().count());
        collect_rust_items(
            tree.root_node(),
            &ctx,
            0,
            RustItemWalk {
                inherited_conditions: Some(""),
                ..RustItemWalk::default()
            },
            &mut symbols,
        );
    }
    symbols
}

fn rust_item_meta(
    node: Node<'_>,
    ctx: &TsCtx<'_>,
    inherited_conditions: Option<&str>,
) -> ((usize, usize), usize, Option<String>, bool) {
    let (decl_line, end_line) = ctx.span(node);
    let mut start_line = decl_line;
    let mut attrs = Vec::new();
    let mut prev = node.prev_named_sibling();
    while let Some(sib) = prev {
        match sib.kind() {
            "attribute_item" => attrs.push(sib),
            "line_comment" | "block_comment" => {}
            _ => break,
        }
        prev = sib.prev_named_sibling();
    }
    attrs.reverse();
    if let Some(first) = attrs.first() {
        start_line = start_line.min(first.start_position().row + 1);
    }

    let mut has_macro_export = false;
    let mut tags = Vec::new();
    for attr in attrs {
        let raw = ctx.text(attr);
        if let Some(head) = rust_attr_head(raw) {
            let ident_end = head
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
                .count();
            let ident = &head[..ident_end];
            if ident == "macro_export" {
                has_macro_export = true;
            }
            if inherited_conditions.is_some() && !matches!(ident, "cfg" | "cfg_attr") {
                continue;
            }
            if head
                .strip_prefix("doc")
                .is_some_and(|rest| rest.trim_start().starts_with('='))
            {
                continue;
            }
        }
        let tag = format_compact_tag(
            raw,
            if inherited_conditions.is_some() {
                320
            } else {
                36
            },
        );
        if !tag.is_empty() {
            tags.push(tag);
        }
    }
    let detail = match inherited_conditions {
        None => summarize_tag_list(&tags),
        Some(parent) => {
            if !parent.is_empty() {
                tags.insert(0, parent.to_owned());
            }
            // Bound inherited text before copying it into each child.
            (!tags.is_empty()).then(|| format_compact_tag(&tags.join(" "), 320))
        }
    };
    ((start_line, end_line), decl_line, detail, has_macro_export)
}

fn format_rust_use_argument(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_was_ws = false;
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '/' && chars.peek() == Some(&'/') {
            for c in chars.by_ref() {
                if c == '\n' {
                    break;
                }
            }
            prev_was_ws = true;
            continue;
        }
        if ch.is_whitespace() {
            prev_was_ws = true;
            continue;
        }
        if ch == '}' {
            while out.ends_with([' ', ',']) {
                out.pop();
            }
            out.push('}');
            prev_was_ws = false;
            continue;
        }
        if ch == ',' {
            while out.ends_with(' ') {
                out.pop();
            }
            out.push(',');
            prev_was_ws = true;
            continue;
        }
        if prev_was_ws && !out.is_empty() {
            let last = out.as_bytes()[out.len() - 1];
            if !matches!(last, b'{' | b':') && ch != ':' {
                out.push(' ');
            }
        }
        out.push(ch);
        prev_was_ws = false;
    }
    out
}

#[derive(Clone, Copy, Default)]
struct RustItemWalk<'a> {
    inherit_exported: Option<bool>,
    inherited_conditions: Option<&'a str>,
    in_cfg_test: bool,
    in_private_mod: bool,
}

fn collect_rust_items(
    container: Node<'_>,
    ctx: &TsCtx<'_>,
    depth: usize,
    walk: RustItemWalk<'_>,
    out: &mut Vec<OutlineSymbol>,
) {
    let RustItemWalk {
        inherit_exported,
        inherited_conditions,
        in_cfg_test,
        in_private_mod,
    } = walk;
    let mut cursor = container.walk();
    for node in container.named_children(&mut cursor) {
        let kind_str = match node.kind() {
            "function_item" | "function_signature_item" => "fn",
            "struct_item" => "struct",
            "enum_item" => "enum",
            "union_item" => "union",
            "trait_item" => "trait",
            "impl_item" => "impl",
            "mod_item" => "mod",
            "type_item" | "associated_type" => "type",
            "const_item" => "const",
            "static_item" => "static",
            "macro_definition" => "macro",
            "use_declaration" if rust_has_visibility(node) => "reexport",
            _ => continue,
        };
        let (span, decl_line, detail, has_macro_export) =
            rust_item_meta(node, ctx, inherited_conditions);
        let child_conditions = inherited_conditions.map(|_| detail.as_deref().unwrap_or_default());
        let eff_cfg_test = in_cfg_test || rust_is_test_item(node, ctx.src);

        let mut sym = match node.kind() {
            "use_declaration" => {
                let Some(arg) = node.child_by_field_name("argument") else {
                    continue;
                };
                let name = format_rust_use_argument(ctx.text(arg));
                if name.is_empty() {
                    continue;
                }
                make_symbol(
                    "reexport",
                    name,
                    span,
                    !eff_cfg_test && !in_private_mod,
                    detail,
                    Vec::new(),
                )
            }
            "impl_item" => {
                let Some((name, is_trait_impl)) = rust_impl_symbol_name(node, ctx.src) else {
                    continue;
                };
                let mut children = Vec::new();
                if depth < MAX_CONTAINER_DEPTH
                    && let Some(body) = node.child_by_field_name("body")
                {
                    collect_rust_items(
                        body,
                        ctx,
                        depth + 1,
                        RustItemWalk {
                            inherit_exported: is_trait_impl
                                .then_some(!eff_cfg_test && !in_private_mod),
                            inherited_conditions: child_conditions,
                            in_cfg_test: eff_cfg_test,
                            in_private_mod,
                        },
                        &mut children,
                    );
                }
                make_symbol(
                    "impl",
                    name,
                    span,
                    !eff_cfg_test && !in_private_mod && is_trait_impl,
                    detail,
                    children,
                )
            }
            "trait_item" | "mod_item" => {
                let Some(name) = ctx.field_text(node, "name") else {
                    continue;
                };
                let node_is_pub = rust_has_visibility(node);
                let is_pub = !eff_cfg_test && !in_private_mod && node_is_pub;
                let mut children = Vec::new();
                if depth < MAX_CONTAINER_DEPTH
                    && let Some(body) = node.child_by_field_name("body")
                {
                    let child_inherit = (node.kind() == "trait_item").then_some(is_pub);
                    let child_in_private_mod =
                        in_private_mod || (node.kind() == "mod_item" && !node_is_pub);
                    collect_rust_items(
                        body,
                        ctx,
                        depth + 1,
                        RustItemWalk {
                            inherit_exported: child_inherit,
                            inherited_conditions: child_conditions,
                            in_cfg_test: eff_cfg_test,
                            in_private_mod: child_in_private_mod,
                        },
                        &mut children,
                    );
                }
                make_symbol(kind_str, name, span, is_pub, detail, children)
            }
            other => {
                let Some(name) = ctx.field_text(node, "name") else {
                    continue;
                };
                let exported = match other {
                    "macro_definition" => !eff_cfg_test && has_macro_export,
                    _ => {
                        let base_exported = match other {
                            "function_item"
                            | "function_signature_item"
                            | "type_item"
                            | "associated_type"
                            | "const_item" => {
                                inherit_exported.unwrap_or_else(|| rust_has_visibility(node))
                            }
                            _ => rust_has_visibility(node),
                        };
                        !eff_cfg_test && !in_private_mod && base_exported
                    }
                };
                let mut sym = make_symbol(kind_str, name, span, exported, detail, Vec::new());
                match other {
                    "struct_item" | "union_item" => {
                        sym.fields = extract_rust_struct_fields(node, ctx);
                    }
                    "enum_item" => {
                        sym.fields = extract_rust_enum_variants(node, ctx);
                    }
                    _ => {}
                }
                sym
            }
        };
        sym.decl_line = decl_line;
        sym.inline_test = eff_cfg_test;
        out.push(sym);
    }
}

// ---------- Python ----------

#[derive(Clone, Copy)]
struct PyDefCtx {
    in_class: bool,
    parent_exported: bool,
    depth: usize,
}

fn extract_python_from_root(root: Node<'_>, ctx: &TsCtx<'_>) -> Vec<OutlineSymbol> {
    let mut out = Vec::new();
    let root_ctx = PyDefCtx {
        in_class: false,
        parent_exported: true,
        depth: 0,
    };
    collect_python_block(root, ctx, root_ctx, &mut out);
    out
}

fn collect_python_block(
    block: Node<'_>,
    ctx: &TsCtx<'_>,
    def_ctx: PyDefCtx,
    out: &mut Vec<OutlineSymbol>,
) {
    let mut cursor = block.walk();
    for node in block.named_children(&mut cursor) {
        match node.kind() {
            "decorated_definition" => {
                let outer_span = ctx.span(node);
                let detail = summarize_python_decorators(node, ctx);
                if let Some(def) = node.child_by_field_name("definition") {
                    emit_python_def(def, ctx, def_ctx, Some(outer_span), detail, out);
                }
            }
            "class_definition" | "function_definition" => {
                emit_python_def(node, ctx, def_ctx, None, None, out);
            }
            "expression_statement" if !def_ctx.in_class && def_ctx.depth == 0 => {
                try_emit_python_module_var(node, ctx, out);
            }
            _ => {}
        }
    }
}

fn is_python_all_caps_const(name: &str) -> bool {
    let mut has_upper = false;
    for b in name.bytes() {
        if b.is_ascii_uppercase() {
            has_upper = true;
        } else if !(b.is_ascii_digit() || b == b'_') {
            return false;
        }
    }
    has_upper
}

fn try_emit_python_module_var(stmt: Node<'_>, ctx: &TsCtx<'_>, out: &mut Vec<OutlineSymbol>) {
    let Some(assign) = stmt.named_child(0).filter(|n| n.kind() == "assignment") else {
        return;
    };
    let Some(left) = assign
        .child_by_field_name("left")
        .filter(|n| n.kind() == "identifier")
    else {
        return;
    };
    let Some(name) = ctx.clean_text(left) else {
        return;
    };
    let is_all_caps = is_python_all_caps_const(&name);
    if !is_all_caps && assign.child_by_field_name("type").is_none() {
        return;
    }
    let kind = if is_all_caps { "const" } else { "var" };
    let exported = !name.starts_with('_');
    out.push(leaf_symbol(kind, name, ctx.span(assign), exported));
}

fn summarize_python_decorators(decorated: Node<'_>, ctx: &TsCtx<'_>) -> Option<String> {
    let mut tags = Vec::new();
    let mut c = decorated.walk();
    for ch in decorated.named_children(&mut c) {
        if ch.kind() == "decorator" {
            let txt = clean_name(ctx.text(ch), 48);
            if !txt.is_empty() {
                tags.push(txt);
            }
        }
    }
    (!tags.is_empty()).then(|| clean_name(&tags.join(", "), 56))
}

fn emit_python_def(
    node: Node<'_>,
    ctx: &TsCtx<'_>,
    def_ctx: PyDefCtx,
    outer_span: Option<(usize, usize)>,
    detail: Option<String>,
    out: &mut Vec<OutlineSymbol>,
) {
    let decl_span = ctx.span(node);
    let span = outer_span.unwrap_or(decl_span);
    let Some(name) = ctx.field_text(node, "name") else {
        return;
    };
    let mut sym = match node.kind() {
        "class_definition" => {
            let exported = def_ctx.parent_exported && !name.starts_with('_');
            let mut children = Vec::new();
            if def_ctx.depth < MAX_CONTAINER_DEPTH
                && let Some(body) = node.child_by_field_name("body")
            {
                let child_ctx = PyDefCtx {
                    in_class: true,
                    parent_exported: exported,
                    depth: def_ctx.depth + 1,
                };
                collect_python_block(body, ctx, child_ctx, &mut children);
            }
            let mut sym = make_symbol("class", name, span, exported, detail, children);
            sym.fields = extract_python_class_fields(node, ctx);
            sym
        }
        "function_definition" => {
            let kind = if def_ctx.in_class {
                "method"
            } else {
                "function"
            };
            let is_dunder = def_ctx.in_class
                && name.starts_with("__")
                && name.ends_with("__")
                && name.len() > 4;
            let exported = def_ctx.parent_exported && (!name.starts_with('_') || is_dunder);
            make_symbol(kind, name, span, exported, detail, Vec::new())
        }
        _ => return,
    };
    sym.decl_line = decl_span.0;
    out.push(sym);
}

// ---------- Go ----------

fn go_is_exported(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_uppercase())
}

fn extract_go_from_root(root: Node<'_>, ctx: &TsCtx<'_>) -> Vec<OutlineSymbol> {
    let mut out = Vec::new();
    let mut cursor = root.walk();
    for node in root.named_children(&mut cursor) {
        match node.kind() {
            "function_declaration" => {
                if let Some(name) = ctx.field_text(node, "name") {
                    let exp = go_is_exported(&name);
                    out.push(leaf_symbol("function", name, ctx.span(node), exp));
                }
            }
            "method_declaration" => {
                if let Some(method_name) = ctx.field_text(node, "name") {
                    let exp = go_is_exported(&method_name);
                    let display = match ctx.field_text(node, "receiver") {
                        Some(recv) => format!("{recv} {method_name}"),
                        None => method_name,
                    };
                    out.push(leaf_symbol("method", display, ctx.span(node), exp));
                }
            }
            "type_declaration" => {
                let mut c = node.walk();
                for spec in node.named_children(&mut c) {
                    if !matches!(spec.kind(), "type_spec" | "type_alias") {
                        continue;
                    }
                    let Some(name) = ctx.field_text(spec, "name") else {
                        continue;
                    };
                    let type_node = spec.child_by_field_name("type");
                    let kind = match (spec.kind(), type_node.map(|t| t.kind())) {
                        ("type_spec", Some("struct_type")) => "struct",
                        ("type_spec", Some("interface_type")) => "interface",
                        _ => "type",
                    };
                    let exp = go_is_exported(&name);
                    let mut sym = leaf_symbol(kind, name, ctx.span(spec), exp);
                    if let Some(tn) = type_node {
                        sym.fields = extract_go_type_fields(tn, ctx);
                    }
                    out.push(sym);
                }
            }
            "const_declaration" | "var_declaration" => {
                let sym_kind = if node.kind() == "const_declaration" {
                    "const"
                } else {
                    "var"
                };
                for_each_go_value_spec(node, |spec| {
                    emit_go_value_spec(sym_kind, spec, ctx, &mut out);
                });
            }
            _ => {}
        }
    }
    out
}

pub(super) fn for_each_go_value_spec<'tree>(node: Node<'tree>, mut visit: impl FnMut(Node<'tree>)) {
    let (spec_kind, list_kind) = if node.kind() == "const_declaration" {
        ("const_spec", "const_spec_list")
    } else {
        ("var_spec", "var_spec_list")
    };
    let mut c = node.walk();
    for ch in node.named_children(&mut c) {
        if ch.kind() == spec_kind {
            visit(ch);
        } else if ch.kind() == list_kind {
            let mut lc = ch.walk();
            for spec in ch.named_children(&mut lc) {
                if spec.kind() == spec_kind {
                    visit(spec);
                }
            }
        }
    }
}

fn emit_go_value_spec(kind: &str, spec: Node<'_>, ctx: &TsCtx<'_>, out: &mut Vec<OutlineSymbol>) {
    let span = ctx.span(spec);
    let mut nc = spec.walk();
    for name_node in spec.children_by_field_name("name", &mut nc) {
        if name_node.kind() != "identifier" {
            continue;
        }
        if let Some(name) = ctx.clean_text(name_node)
            && name != "_"
        {
            let exp = go_is_exported(&name);
            out.push(leaf_symbol(kind, name, span, exp));
        }
    }
}
