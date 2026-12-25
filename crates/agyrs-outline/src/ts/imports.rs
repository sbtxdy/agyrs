//! Multi-language static import / use / mod / include extractor powered by Tree-sitter.

use agyrs_core::ImportedModule;
use agyrs_core::lang::{FileLang, detect_file_lang};
use std::collections::HashSet;
use std::path::Path;
use tree_sitter::Node;

use super::extract::{
    node_line_span, parse_tree_for_lang, rust_has_cfg_test, rust_has_visibility, rust_is_test_item,
    strip_quotes,
};
use super::noise::has_interpolation_child;
use super::walk::{
    MAX_AST_ANALYSIS_BYTES, WalkControl, strip_utf8_bom, unwrap_parens, walk_tree_preorder,
    walk_tree_with_context,
};
use crate::sfc::extract_sfc_script_blocks;

pub(crate) fn collect_imports_from_root(
    lang: FileLang,
    root: Node<'_>,
    src: &[u8],
) -> Vec<ImportedModule> {
    let mut out = Vec::new();
    match lang {
        FileLang::TypeScript | FileLang::Tsx | FileLang::JavaScript => {
            collect_ts_js_imports(root, src, lang, 0, &mut out);
        }
        FileLang::Rust => collect_rust_imports(root, src, &mut out),
        FileLang::Python => collect_python_imports(root, src, &mut out),
        FileLang::Go => collect_go_imports(root, src, &mut out),
        FileLang::C | FileLang::Cpp => collect_c_cpp_imports(root, src, &mut out),
        FileLang::Java => collect_java_imports(root, src, &mut out),
        FileLang::CSharp => collect_csharp_imports(root, src, &mut out),
        FileLang::Php => collect_php_imports(root, src, &mut out),
        FileLang::Ruby => collect_ruby_imports(root, src, &mut out),
        FileLang::PowerShell => walk_tree_preorder(root, |node| {
            if node.kind() == "command"
                && let Some((spec, kind)) = super::powershell::local_import(node, src)
            {
                push_import(&mut out, spec, kind, node, 0, false);
            }
            WalkControl::Continue
        }),
        _ => {}
    }
    out
}

/// Fast zero-false-negative prefilter checking whether `clean` can contain any static import
/// syntax for `lang`, avoiding full Tree-sitter parses on import-free files during `dep_graph`.
pub(crate) fn source_may_have_imports(lang: FileLang, clean: &str) -> bool {
    match lang {
        FileLang::TypeScript
        | FileLang::Tsx
        | FileLang::JavaScript
        | FileLang::Vue
        | FileLang::Svelte => {
            clean.contains("import") || clean.contains("export") || clean.contains("require")
        }
        FileLang::Rust => {
            clean.contains("use")
                || clean.contains("mod")
                || clean.contains("::")
                || clean.contains("extern")
        }
        FileLang::Python => clean.contains("import"),
        FileLang::Go => clean.contains("import"),
        FileLang::C | FileLang::Cpp => clean.contains("include"),
        FileLang::Java => clean.contains("import"),
        FileLang::CSharp => clean.contains("using"),
        FileLang::Php => {
            let b = clean.as_bytes();
            b.windows(3).any(|w| w.eq_ignore_ascii_case(b"use"))
                || b.windows(7).any(|w| {
                    w.eq_ignore_ascii_case(b"require") || w.eq_ignore_ascii_case(b"include")
                })
        }
        FileLang::Ruby => clean.contains("require"),
        FileLang::PowerShell => clean.contains('.'),
        _ => false,
    }
}

pub(crate) fn extract_imports(path: &Path, source: &str) -> Vec<ImportedModule> {
    let (clean, _) = strip_utf8_bom(source);
    if clean.is_empty() || clean.len() > MAX_AST_ANALYSIS_BYTES {
        return Vec::new();
    }
    let Some(lang) = detect_file_lang(path) else {
        return Vec::new();
    };
    if !source_may_have_imports(lang, clean) {
        return Vec::new();
    }

    if matches!(lang, FileLang::Vue | FileLang::Svelte) {
        let mut out = Vec::new();
        for block in extract_sfc_script_blocks(clean) {
            if let Some(tree) = parse_tree_for_lang(block.lang, block.content) {
                collect_ts_js_imports(
                    tree.root_node(),
                    block.content.as_bytes(),
                    block.lang,
                    block.line_offset,
                    &mut out,
                );
            }
        }
        return out;
    }

    let Some(tree) = parse_tree_for_lang(lang, clean) else {
        return Vec::new();
    };
    collect_imports_from_root(lang, tree.root_node(), clean.as_bytes())
}

fn node_text<'a>(node: Node<'_>, src: &'a [u8]) -> &'a str {
    node.utf8_text(src).unwrap_or("")
}

fn clean_path_whitespace(raw: &str) -> String {
    raw.chars().filter(|c| !c.is_whitespace()).collect()
}

fn push_import(
    out: &mut Vec<ImportedModule>,
    specifier: impl Into<String>,
    kind: &str,
    node: Node<'_>,
    line_offset: usize,
    is_reexport: bool,
) {
    let (start_line, raw_end_line) = node_line_span(node, usize::MAX);
    let line = start_line + line_offset;
    let end_line = (raw_end_line + line_offset).max(line);
    out.push(ImportedModule {
        specifier: specifier.into(),
        alias: None,
        kind: kind.to_string(),
        line,
        end_line,
        is_reexport,
    });
}

fn static_string_specifier(node: Node<'_>, src: &[u8], lang: FileLang) -> Option<String> {
    match node.kind() {
        "string" | "template_string" | "encapsed_string" => {
            if has_interpolation_child(node, lang) {
                return None;
            }
            let spec = strip_quotes(node_text(node, src)).trim();
            (!spec.is_empty()).then(|| spec.to_string())
        }
        _ => None,
    }
}

// ---------- TS / TSX / JS ----------

/// Read public names and import sites directly from specifier nodes.
pub(crate) fn js_module_names<'a>(
    path: &Path,
    source: &'a str,
) -> Option<agyrs_core::JsModuleNames<'a>> {
    let (source, _) = strip_utf8_bom(source);
    let tree = super::js::js_tree(path, source)?;
    let root = tree.root_node();
    if root.has_error() {
        return None;
    }
    let mut names = agyrs_core::JsModuleNames::default();
    let src = source.as_bytes();
    for stmt in root.named_children(&mut root.walk()) {
        let export = match stmt.kind() {
            "export_statement" => true,
            "import_statement" => false,
            _ => continue,
        };
        let clause = if export {
            stmt.named_children(&mut stmt.walk())
                .find(|n| n.kind() == "export_clause")
        } else {
            stmt.named_children(&mut stmt.walk())
                .find(|n| n.kind() == "import_clause")
                .and_then(|n| {
                    n.named_children(&mut n.walk())
                        .find(|c| c.kind() == "named_imports")
                })
        };
        let (Some(clause), Some(module)) = (clause, stmt.child_by_field_name("source")) else {
            names.other_exports |= export;
            continue;
        };
        if super::js::has_direct_anon_token(stmt, "type") {
            names.other_exports |= export;
            continue;
        }
        let mut requested = Vec::new();
        for item in clause.named_children(&mut clause.walk()) {
            if !matches!(item.kind(), "import_specifier" | "export_specifier") {
                continue;
            }
            if super::js::has_direct_anon_token(item, "type") {
                names.other_exports |= export;
                continue;
            }
            let original = item.child_by_field_name("name")?;
            let public = item.child_by_field_name("alias").unwrap_or(original);
            if export {
                let name = node_text(public, src);
                if public.kind() == "identifier" && !name.contains('\\') {
                    names
                        .forwarded
                        .push((name, public.start_position().row + 1));
                } else {
                    names.other_exports = true;
                }
            }
            if original.kind() == "identifier" {
                requested.push((node_text(original, src), original.start_position().row + 1));
            }
        }
        if !requested.is_empty() {
            names
                .imports
                .push((strip_quotes(node_text(module, src)), requested));
        }
    }
    Some(names)
}

pub(crate) fn collect_ts_js_imports(
    root: Node<'_>,
    src: &[u8],
    lang: FileLang,
    line_offset: usize,
    out: &mut Vec<ImportedModule>,
) {
    walk_tree_preorder(root, |node| match node.kind() {
        "import_statement" => {
            if let Some(src_node) = node.child_by_field_name("source") {
                if let Some(spec) = static_string_specifier(src_node, src, lang) {
                    push_import(out, spec, "import", node, line_offset, false);
                }
            } else {
                let mut c = node.walk();
                for ch in node.named_children(&mut c) {
                    if ch.kind() == "import_require_clause"
                        && let Some(src_node) = ch.child_by_field_name("source")
                        && let Some(spec) = static_string_specifier(src_node, src, lang)
                    {
                        push_import(out, spec, "require", node, line_offset, false);
                    }
                }
            }
            WalkControl::SkipChildren
        }
        "export_statement" => {
            if let Some(src_node) = node.child_by_field_name("source") {
                if let Some(spec) = static_string_specifier(src_node, src, lang) {
                    push_import(out, spec, "reexport", node, line_offset, true);
                }
                WalkControl::SkipChildren
            } else {
                WalkControl::Continue
            }
        }
        "call_expression" => {
            if let Some(func) = node.child_by_field_name("function") {
                let stmt_kind = if func.kind() == "import" {
                    Some("import")
                } else if func.kind() == "identifier" && node_text(func, src).trim() == "require" {
                    Some("require")
                } else {
                    None
                };
                if let Some(stmt_kind) = stmt_kind
                    && let Some(args) = node
                        .child_by_field_name("arguments")
                        .filter(|a| a.kind() == "arguments")
                    && let Some(first) = args.named_child(0)
                    && let Some(spec) = static_string_specifier(first, src, lang)
                {
                    push_import(out, spec, stmt_kind, node, line_offset, false);
                }
            }
            WalkControl::Continue
        }
        _ => WalkControl::Continue,
    });
}

// ---------- Rust ----------

fn join_rust_path(prefix: &str, seg: &str) -> String {
    let p = prefix.trim().trim_end_matches("::");
    let s = seg.trim().trim_start_matches("::");
    match (p.is_empty(), s.is_empty()) {
        (true, true) => String::new(),
        (true, false) => s.to_string(),
        (false, true) => p.to_string(),
        (false, false) => format!("{p}::{s}"),
    }
}

fn expand_rust_use_tree(root: Node<'_>, src: &[u8]) -> Vec<(String, Option<String>)> {
    let mut out = Vec::new();
    let mut stack: Vec<(Node<'_>, String)> = vec![(root, String::new())];

    while let Some((node, prefix)) = stack.pop() {
        match node.kind() {
            "use_as_clause" => {
                if let Some(path) = node.child_by_field_name("path") {
                    let original = if path.kind() == "self" && !prefix.is_empty() {
                        prefix
                    } else {
                        join_rust_path(&prefix, &clean_path_whitespace(node_text(path, src)))
                    };
                    let alias = node
                        .child_by_field_name("alias")
                        .map(|node| node_text(node, src).to_owned());
                    out.push((original, alias));
                }
            }
            "scoped_use_list" => {
                let next_prefix = match node.child_by_field_name("path") {
                    Some(p) => join_rust_path(&prefix, &clean_path_whitespace(node_text(p, src))),
                    None => prefix,
                };
                if let Some(list) = node.child_by_field_name("list") {
                    stack.push((list, next_prefix));
                }
            }
            "use_list" => {
                let mut c = node.walk();
                let children: Vec<Node<'_>> = node.named_children(&mut c).collect();
                for ch in children.into_iter().rev() {
                    stack.push((ch, prefix.clone()));
                }
            }
            "use_wildcard" => {
                let mut c = node.walk();
                let base = match node.named_children(&mut c).next() {
                    Some(p) => join_rust_path(&prefix, &clean_path_whitespace(node_text(p, src))),
                    None => prefix,
                };
                out.push((
                    if base.is_empty() {
                        "*".to_string()
                    } else {
                        format!("{base}::*")
                    },
                    None,
                ));
            }
            "self" => out.push((
                if prefix.is_empty() {
                    "self".to_string()
                } else {
                    prefix
                },
                None,
            )),
            "identifier" | "crate" | "super" | "metavariable" | "scoped_identifier" => {
                let full = join_rust_path(&prefix, &clean_path_whitespace(node_text(node, src)));
                if !full.is_empty() {
                    out.push((full, None));
                }
            }
            _ => {}
        }
    }
    out
}

fn rust_mod_has_body(node: Node<'_>) -> bool {
    node.child_by_field_name("body").is_some() || {
        let mut c = node.walk();
        node.named_children(&mut c)
            .any(|ch| ch.kind() == "declaration_list")
    }
}

fn parse_rust_path_attr(raw: &str) -> Option<String> {
    let inner = raw.trim().strip_prefix("#[")?.strip_suffix(']')?.trim();
    let after_key = inner.strip_prefix("path")?;
    if after_key
        .as_bytes()
        .first()
        .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
    {
        return None;
    }
    let rhs = after_key.trim_start().strip_prefix('=')?.trim();
    let unquoted = if let Some(s) = rhs.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        s
    } else {
        let after_r = rhs.strip_prefix('r')?;
        let hashes = after_r.bytes().take_while(|&b| b == b'#').count();
        let body = &after_r[hashes..];
        let stripped = body.strip_prefix('"')?;
        let suffix = format!("\"{}", "#".repeat(hashes));
        stripped.strip_suffix(&suffix)?
    };
    let normalized = unquoted.trim().replace('\\', "/");
    (!normalized.is_empty()).then_some(normalized)
}

fn rust_mod_path_attr(node: Node<'_>, src: &[u8]) -> Option<String> {
    let mut prev = node.prev_named_sibling();
    while let Some(sib) = prev {
        match sib.kind() {
            "attribute_item" => {
                if let Some(path) = parse_rust_path_attr(node_text(sib, src)) {
                    return Some(path);
                }
            }
            "line_comment" | "block_comment" => {}
            _ => break,
        }
        prev = sib.prev_named_sibling();
    }
    None
}

fn rust_mod_specifier(node: Node<'_>, src: &[u8]) -> Option<String> {
    let leaf = if let Some(attr_path) = rust_mod_path_attr(node, src) {
        attr_path
    } else {
        let name_node = node.child_by_field_name("name")?;
        let raw_name = node_text(name_node, src).trim();
        let name = raw_name.strip_prefix("r#").unwrap_or(raw_name);
        if name.is_empty() {
            return None;
        }
        name.to_string()
    };

    let mut prefixes = Vec::new();
    let mut cur = node;
    while let Some(parent) = cur.parent() {
        if parent.kind() == "mod_item" && rust_mod_has_body(parent) {
            if let Some(attr_path) = rust_mod_path_attr(parent, src) {
                let trimmed = attr_path.trim_matches('/');
                if !trimmed.is_empty() {
                    prefixes.push(trimmed.to_string());
                }
            } else if let Some(name_node) = parent.child_by_field_name("name") {
                let raw_name = node_text(name_node, src).trim();
                let name = raw_name.strip_prefix("r#").unwrap_or(raw_name);
                if !name.is_empty() {
                    prefixes.push(name.to_string());
                }
            }
        }
        cur = parent;
    }
    prefixes.reverse();
    if prefixes.is_empty() {
        Some(leaf)
    } else {
        prefixes.push(leaf.trim_start_matches('/').to_string());
        Some(prefixes.join("/"))
    }
}

fn normalize_rust_inline_use(spec: &str, inline_mod_depth: usize) -> Option<String> {
    if inline_mod_depth == 0 {
        return Some(spec.to_string());
    }
    let segs: Vec<&str> = spec.split("::").filter(|s| !s.is_empty()).collect();
    if segs.is_empty() || segs[0] == "self" {
        return None;
    }
    let super_count = segs.iter().take_while(|&&s| s == "super").count();
    if super_count == 0 {
        return Some(spec.to_string());
    }
    if super_count < inline_mod_depth {
        return None;
    }
    if super_count == inline_mod_depth {
        let rest = &segs[super_count..];
        if rest.is_empty() || rest.iter().all(|&s| s == "*" || s == "self") {
            return None;
        }
        return Some(format!("self::{}", rest.join("::")));
    }
    Some(segs[inline_mod_depth..].join("::"))
}

pub(crate) fn is_pure_rust_scoped_path(mut node: Node<'_>) -> bool {
    loop {
        match node.kind() {
            "scoped_identifier" | "scoped_type_identifier" => {
                let Some(path) = node.child_by_field_name("path") else {
                    return true;
                };
                node = path;
            }
            "identifier" | "crate" | "super" | "self" => return true,
            _ => return false,
        }
    }
}

fn is_valid_rust_qualified_path(raw: &str) -> bool {
    let has_leading_root = raw.starts_with("::");
    let mut segs = raw
        .trim_start_matches("::")
        .split("::")
        .filter(|s| !s.is_empty());
    let (Some(first), Some(_)) = (segs.next(), segs.next()) else {
        return false;
    };
    if matches!(first, "crate" | "super" | "self") {
        return !has_leading_root;
    }
    if matches!(
        first,
        "std"
            | "core"
            | "alloc"
            | "proc_macro"
            | "test"
            | "bool"
            | "char"
            | "str"
            | "i8"
            | "i16"
            | "i32"
            | "i64"
            | "i128"
            | "isize"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "u128"
            | "usize"
            | "f16"
            | "f32"
            | "f64"
            | "f128"
    ) {
        return false;
    }
    let bytes = first.as_bytes();
    bytes.len() >= 2
        && bytes[0].is_ascii_lowercase()
        && bytes
            .iter()
            .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn collect_rust_imports(root: Node<'_>, src: &[u8], out: &mut Vec<ImportedModule>) {
    #[derive(Clone, Copy, Default)]
    struct Scope {
        inline_depth: usize,
        scoped_parent: bool,
    }
    let mut seen_specs: HashSet<String> = HashSet::new();
    walk_tree_with_context(root, Scope::default(), |node, scope| {
        let scoped_parent = std::mem::take(&mut scope.scoped_parent);
        match node.kind() {
            "use_declaration" => {
                if rust_has_cfg_test(node, src) {
                    return WalkControl::SkipChildren;
                }
                let is_reexport = rust_has_visibility(node);
                if let Some(arg) = node.child_by_field_name("argument") {
                    for (spec, alias) in expand_rust_use_tree(arg, src) {
                        if let Some(normalized) =
                            normalize_rust_inline_use(&spec, scope.inline_depth)
                        {
                            seen_specs.insert(normalized.clone());
                            push_import(out, normalized, "use", node, 0, is_reexport);
                            if let Some(import) = out.last_mut() {
                                import.alias = alias;
                            }
                        }
                    }
                }
                WalkControl::SkipChildren
            }
            "mod_item" => {
                if rust_has_cfg_test(node, src) {
                    return WalkControl::SkipChildren;
                }
                if rust_mod_has_body(node) {
                    scope.inline_depth += 1;
                    return WalkControl::Continue;
                }
                if let Some(spec) = rust_mod_specifier(node, src) {
                    push_import(out, spec, "mod", node, 0, false);
                }
                WalkControl::SkipChildren
            }
            "extern_crate_declaration" => {
                // Only an unrestricted, top-level export creates a root alias.
                if node.parent() == Some(root)
                    && node
                        .child(0)
                        .is_some_and(|child| node_text(child, src) == "pub")
                    && !rust_is_test_item(node, src)
                    && let Some(name) = node.child_by_field_name("name")
                {
                    push_import(out, node_text(name, src), "use", node, 0, true);
                    if let Some(import) = out.last_mut() {
                        import.alias = node
                            .child_by_field_name("alias")
                            .map(|alias| node_text(alias, src).to_owned());
                    }
                }
                WalkControl::SkipChildren
            }
            "function_item" | "impl_item" | "struct_item" | "enum_item" | "trait_item"
            | "const_item" | "static_item" | "type_item" | "macro_definition" => {
                if rust_is_test_item(node, src) {
                    WalkControl::SkipChildren
                } else {
                    WalkControl::Continue
                }
            }
            "scoped_identifier" | "scoped_type_identifier" => {
                scope.scoped_parent = true;
                if !scoped_parent && is_pure_rust_scoped_path(node) {
                    let raw_text = node_text(node, src);
                    let raw_cow: std::borrow::Cow<'_, str> =
                        if raw_text.bytes().any(|b| b.is_ascii_whitespace()) {
                            std::borrow::Cow::Owned(clean_path_whitespace(raw_text))
                        } else {
                            std::borrow::Cow::Borrowed(raw_text)
                        };
                    if is_valid_rust_qualified_path(&raw_cow)
                        && let Some(normalized) =
                            normalize_rust_inline_use(&raw_cow, scope.inline_depth)
                        && seen_specs.insert(normalized.clone())
                    {
                        push_import(out, normalized, "path", node, 0, false);
                    }
                    return WalkControl::SkipChildren;
                }
                WalkControl::Continue
            }
            "line_comment" | "block_comment" | "string_literal" | "raw_string_literal"
            | "char_literal" | "integer_literal" | "float_literal" => WalkControl::SkipChildren,
            _ => WalkControl::Continue,
        }
    });
}

// ---------- Python ----------

fn extract_python_import_name(node: Node<'_>, src: &[u8]) -> Option<String> {
    let target = if node.kind() == "aliased_import" {
        node.child_by_field_name("name")?
    } else {
        node
    };
    let cleaned = clean_path_whitespace(node_text(target, src));
    (!cleaned.is_empty() && cleaned != "*").then_some(cleaned)
}

fn collect_python_imports(root: Node<'_>, src: &[u8], out: &mut Vec<ImportedModule>) {
    walk_tree_preorder(root, |node| match node.kind() {
        "import_statement" => {
            let mut c = node.walk();
            for ch in node.children_by_field_name("name", &mut c) {
                if let Some(spec) = extract_python_import_name(ch, src) {
                    push_import(out, spec, "import", node, 0, false);
                    if let Some(import) = out.last_mut() {
                        import.alias = ch
                            .child_by_field_name("alias")
                            .map(|alias| node_text(alias, src).to_owned());
                    }
                }
            }
            WalkControl::SkipChildren
        }
        "import_from_statement" => {
            if let Some(mod_node) = node.child_by_field_name("module_name") {
                let mut nc = node.walk();
                let (base, needs_dot_sep) = if mod_node.kind() == "relative_import" {
                    let (mut dots, mut dotted) = (String::new(), String::new());
                    let mut rc = mod_node.walk();
                    for ch in mod_node.named_children(&mut rc) {
                        match ch.kind() {
                            "import_prefix" => dots = clean_path_whitespace(node_text(ch, src)),
                            "dotted_name" => dotted = clean_path_whitespace(node_text(ch, src)),
                            _ => {}
                        }
                    }
                    let has_dotted = !dotted.is_empty();
                    (format!("{dots}{dotted}"), has_dotted)
                } else {
                    (clean_path_whitespace(node_text(mod_node, src)), true)
                };

                if !base.is_empty() {
                    let start = out.len();
                    let sep = if needs_dot_sep { "." } else { "" };
                    for child in node.children_by_field_name("name", &mut nc) {
                        let Some(item) = extract_python_import_name(child, src) else {
                            continue;
                        };
                        push_import(out, format!("{base}{sep}{item}"), "import", node, 0, false);
                        if let Some(import) = out.last_mut() {
                            import.alias = child
                                .child_by_field_name("alias")
                                .map(|alias| node_text(alias, src).to_owned());
                        }
                    }
                    if out.len() == start {
                        push_import(out, base, "import", node, 0, false);
                        if node
                            .named_children(&mut nc)
                            .any(|child| child.kind() == "wildcard_import")
                            && let Some(import) = out.last_mut()
                        {
                            import.alias = Some("*".to_owned());
                        }
                    }
                }
            }
            WalkControl::SkipChildren
        }
        "future_import_statement" => {
            push_import(out, "__future__", "import", node, 0, false);
            WalkControl::SkipChildren
        }
        _ => WalkControl::Continue,
    });
}

// ---------- Go / C / C++ / Java / C# / PHP / Ruby ----------

fn collect_go_imports(root: Node<'_>, src: &[u8], out: &mut Vec<ImportedModule>) {
    walk_tree_preorder(root, |node| {
        if node.kind() == "import_spec" {
            if let Some(path_node) = node.child_by_field_name("path") {
                let spec = strip_quotes(node_text(path_node, src)).trim();
                if !spec.is_empty() {
                    push_import(out, spec, "import", node, 0, false);
                }
            }
            return WalkControl::SkipChildren;
        }
        WalkControl::Continue
    });
}

fn collect_c_cpp_imports(root: Node<'_>, src: &[u8], out: &mut Vec<ImportedModule>) {
    walk_tree_preorder(root, |node| {
        if node.kind() == "preproc_include" {
            if let Some(path_node) = node.child_by_field_name("path") {
                let raw = node_text(path_node, src).trim();
                let spec = match path_node.kind() {
                    "string_literal" => strip_quotes(raw).trim(),
                    "system_lib_string" => raw,
                    _ => "",
                };
                if !spec.is_empty() {
                    push_import(out, spec, "include", node, 0, false);
                }
            }
            return WalkControl::SkipChildren;
        }
        WalkControl::Continue
    });
}

fn collect_java_imports(root: Node<'_>, src: &[u8], out: &mut Vec<ImportedModule>) {
    walk_tree_preorder(root, |node| {
        if node.kind() == "import_declaration" {
            let (mut base, mut wildcard) = (String::new(), false);
            let mut c = node.walk();
            for ch in node.named_children(&mut c) {
                match ch.kind() {
                    "scoped_identifier" | "identifier" => {
                        base = clean_path_whitespace(node_text(ch, src));
                    }
                    "asterisk" => wildcard = true,
                    _ => {}
                }
            }
            if !base.is_empty() {
                let spec = if wildcard { format!("{base}.*") } else { base };
                push_import(out, spec, "import", node, 0, false);
            }
            return WalkControl::SkipChildren;
        }
        WalkControl::Continue
    });
}

fn collect_csharp_imports(root: Node<'_>, src: &[u8], out: &mut Vec<ImportedModule>) {
    walk_tree_preorder(root, |node| {
        if node.kind() == "using_directive" {
            let alias_id = node.child_by_field_name("name").map(|n| n.id());
            let mut c = node.walk();
            if let Some(target) = node
                .named_children(&mut c)
                .find(|ch| alias_id != Some(ch.id()))
            {
                let spec = clean_path_whitespace(node_text(target, src));
                if !spec.is_empty() {
                    push_import(out, spec, "using", node, 0, false);
                }
            }
            return WalkControl::SkipChildren;
        }
        WalkControl::Continue
    });
}

fn extract_php_use_clause(clause: Node<'_>, src: &[u8], prefix: &str) -> Option<String> {
    let alias_id = clause.child_by_field_name("alias").map(|n| n.id());
    let type_id = clause.child_by_field_name("type").map(|n| n.id());
    let mut c = clause.walk();
    let target = clause.named_children(&mut c).find(|ch| {
        alias_id != Some(ch.id())
            && type_id != Some(ch.id())
            && matches!(ch.kind(), "qualified_name" | "name")
    })?;
    let cleaned = clean_path_whitespace(node_text(target, src))
        .trim_start_matches('\\')
        .to_string();
    if cleaned.is_empty() {
        return None;
    }
    Some(if prefix.is_empty() {
        cleaned
    } else {
        format!("{prefix}\\{cleaned}")
    })
}

fn collect_php_imports(root: Node<'_>, src: &[u8], out: &mut Vec<ImportedModule>) {
    walk_tree_preorder(root, |node| match node.kind() {
        "namespace_use_declaration" => {
            let mut prefix = String::new();
            let mut c = node.walk();
            for ch in node.named_children(&mut c) {
                match ch.kind() {
                    "namespace_name" => {
                        prefix = clean_path_whitespace(node_text(ch, src))
                            .trim_matches('\\')
                            .to_string();
                    }
                    "namespace_use_clause" => {
                        if let Some(spec) = extract_php_use_clause(ch, src, "") {
                            push_import(out, spec, "use", node, 0, false);
                        }
                    }
                    "namespace_use_group" => {
                        let mut gc = ch.walk();
                        for sub in ch.named_children(&mut gc) {
                            if sub.kind() == "namespace_use_clause"
                                && let Some(spec) = extract_php_use_clause(sub, src, &prefix)
                            {
                                push_import(out, spec, "use", node, 0, false);
                            }
                        }
                    }
                    _ => {}
                }
            }
            WalkControl::SkipChildren
        }
        "require_expression"
        | "require_once_expression"
        | "include_expression"
        | "include_once_expression" => {
            let stmt_kind = if node.kind().starts_with("require") {
                "require"
            } else {
                "include"
            };
            if let Some(first) = node.named_child(0)
                && let Some(spec) =
                    static_string_specifier(unwrap_parens(first), src, FileLang::Php)
            {
                push_import(out, spec, stmt_kind, node, 0, false);
            }
            WalkControl::Continue
        }
        _ => WalkControl::Continue,
    });
}

fn collect_ruby_imports(root: Node<'_>, src: &[u8], out: &mut Vec<ImportedModule>) {
    walk_tree_preorder(root, |node| {
        if node.kind() == "call"
            && node.child_by_field_name("receiver").is_none()
            && let Some(method_node) = node.child_by_field_name("method")
        {
            let method_name = node_text(method_node, src).trim();
            if matches!(method_name, "require" | "require_relative")
                && let Some(args) = node.child_by_field_name("arguments")
                && let Some(first) = args.named_child(0)
                && let Some(spec) = static_string_specifier(first, src, FileLang::Ruby)
            {
                push_import(out, spec, method_name, node, 0, false);
            }
        }
        WalkControl::Continue
    });
}
