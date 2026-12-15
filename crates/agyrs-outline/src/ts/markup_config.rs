//! Tree-sitter AST extractors for HTML, CSS, JSON/JSONC, TOML, YAML, and Bash.

use agyrs_core::OutlineSymbol;
use tree_sitter::Node;

use agyrs_core::lang::FileLang;

use super::extract::{
    TsCtx, clean_name, extract_ts_js_from_str, leaf_symbol, make_symbol, parse_tree_for_lang,
    shift_symbol_positions, strip_quotes,
};

pub(crate) fn extract_markup_config_symbols_from_root(
    lang: FileLang,
    root: Node<'_>,
    ctx: &TsCtx<'_>,
) -> Vec<OutlineSymbol> {
    match lang {
        FileLang::Html => extract_html_from_root(root, ctx),
        FileLang::Css => extract_css_from_root(root, ctx),
        FileLang::Json => extract_json_from_root(root, ctx),
        FileLang::Toml => extract_toml_from_root(root, ctx),
        FileLang::Yaml => extract_yaml_from_root(root, ctx),
        FileLang::Bash => extract_bash_from_root(root, ctx),
        _ => Vec::new(),
    }
}

pub(crate) fn extract_markup_config_symbols(
    lang: FileLang,
    source: &str,
    total_lines: usize,
) -> Vec<OutlineSymbol> {
    let Some(tree) = parse_tree_for_lang(lang, source) else {
        return Vec::new();
    };
    let ctx = TsCtx::new(source, total_lines);
    extract_markup_config_symbols_from_root(lang, tree.root_node(), &ctx)
}

pub(crate) fn extract_css_from_str(source: &str, total_lines: usize) -> Vec<OutlineSymbol> {
    extract_markup_config_symbols(FileLang::Css, source, total_lines)
}

// ---------- HTML ----------

const HTML_LANDMARK_TAGS: &[&str] = &[
    "head", "body", "header", "nav", "main", "aside", "section", "article", "footer", "form",
    "dialog", "template",
];

const HTML_CONTAINER_TAGS: &[&str] = &["div", "ul", "ol", "table", "fieldset", "details"];

const HTML_HEADING_TAGS: &[&str] = &["h1", "h2", "h3", "h4", "h5", "h6"];

fn extract_html_from_root(root: Node<'_>, ctx: &TsCtx<'_>) -> Vec<OutlineSymbol> {
    let mut out = Vec::new();
    collect_html_children(root, ctx, 0, &mut out);
    out
}

fn html_tag_info(node: Node<'_>, ctx: &TsCtx<'_>) -> Option<(String, Vec<(String, String)>)> {
    let mut c = node.walk();
    let tag_node = node
        .named_children(&mut c)
        .find(|ch| matches!(ch.kind(), "start_tag" | "self_closing_tag"))?;
    let mut tag_name = String::new();
    let mut attrs = Vec::new();
    let mut tc = tag_node.walk();
    for ch in tag_node.named_children(&mut tc) {
        match ch.kind() {
            "tag_name" => tag_name = ctx.text(ch).trim().to_ascii_lowercase(),
            "attribute" => {
                let mut attr_name = String::new();
                let mut attr_val = String::new();
                let mut ac = ch.walk();
                for part in ch.named_children(&mut ac) {
                    match part.kind() {
                        "attribute_name" => attr_name = ctx.text(part).trim().to_ascii_lowercase(),
                        "attribute_value" => attr_val = ctx.text(part).trim().to_string(),
                        "quoted_attribute_value" => {
                            attr_val = strip_quotes(ctx.text(part)).trim().to_string();
                        }
                        _ => {}
                    }
                }
                if !attr_name.is_empty() {
                    attrs.push((attr_name, attr_val));
                }
            }
            _ => {}
        }
    }
    (!tag_name.is_empty()).then_some((tag_name, attrs))
}

fn find_attr<'a>(attrs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
        .filter(|v| !v.is_empty())
}

fn format_html_label(tag: &str, attrs: &[(String, String)], heading_text: Option<&str>) -> String {
    if let Some(id) = find_attr(attrs, "id") {
        return format!("<{tag} #{}>", clean_name(id, 36));
    }
    if let Some(test_id) = find_attr(attrs, "data-testid") {
        return format!("<{tag} data-testid=\"{}\">", clean_name(test_id, 36));
    }
    if let Some(role) = find_attr(attrs, "role") {
        return format!("<{tag} role=\"{}\">", clean_name(role, 36));
    }
    if let Some(text) = heading_text.filter(|t| !t.is_empty()) {
        return format!("<{tag}> {}", clean_name(text, 48));
    }
    format!("<{tag}>")
}

fn format_embedded_tag_label(tag: &str, attrs: &[(String, String)]) -> String {
    if attrs.is_empty() {
        return format!("<{tag}>");
    }
    let summary: Vec<String> = attrs
        .iter()
        .take(3)
        .map(|(k, v)| {
            if v.is_empty() {
                k.clone()
            } else {
                format!("{k}=\"{}\"", clean_name(v, 24))
            }
        })
        .collect();
    format!("<{tag} {}>", clean_name(&summary.join(" "), 40))
}

fn is_js_script_mime(mime: Option<&str>) -> bool {
    let Some(raw) = mime else {
        return true;
    };
    let lower = raw
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "" | "module"
            | "text/javascript"
            | "application/javascript"
            | "text/ecmascript"
            | "application/ecmascript"
            | "text/typescript"
            | "ts"
            | "tsx"
            | "jsx"
    )
}

fn collect_html_children(
    container: Node<'_>,
    ctx: &TsCtx<'_>,
    depth: usize,
    out: &mut Vec<OutlineSymbol>,
) {
    let mut cursor = container.walk();
    for node in container.named_children(&mut cursor) {
        match node.kind() {
            "script_element" | "style_element" => {
                let is_script = node.kind() == "script_element";
                let tag = if is_script { "script" } else { "style" };
                let attrs = html_tag_info(node, ctx).map(|(_, a)| a).unwrap_or_default();
                let label = format_embedded_tag_label(tag, &attrs);
                let allow_extract = !is_script
                    || (!attrs.iter().any(|(k, _)| k == "src")
                        && is_js_script_mime(find_attr(&attrs, "type")));
                let mut children = Vec::new();
                if allow_extract && let Some(raw_node) = find_named_child(node, "raw_text") {
                    let inner = ctx.text(raw_node);
                    if !inner.trim().is_empty() {
                        let inner_lines = inner.split('\n').count();
                        let mut syms = if is_script {
                            extract_ts_js_from_str(FileLang::TypeScript, inner, inner_lines)
                        } else {
                            extract_css_from_str(inner, inner_lines)
                        };
                        let pos = raw_node.start_position();
                        shift_symbol_positions(&mut syms, pos.row, pos.column);
                        children = syms;
                    }
                }
                out.push(make_symbol(
                    tag,
                    label,
                    ctx.span(node),
                    true,
                    None,
                    children,
                ));
            }
            "element" => {
                let Some((tag, attrs)) = html_tag_info(node, ctx) else {
                    continue;
                };
                if tag == "html" {
                    collect_html_children(node, ctx, depth, out);
                    continue;
                }
                let is_landmark = HTML_LANDMARK_TAGS.contains(&tag.as_str());
                let is_heading = HTML_HEADING_TAGS.contains(&tag.as_str());
                let has_identity = find_attr(&attrs, "id").is_some()
                    || find_attr(&attrs, "data-testid").is_some()
                    || find_attr(&attrs, "role").is_some();
                let is_id_container = HTML_CONTAINER_TAGS.contains(&tag.as_str()) && has_identity;

                if is_landmark || is_heading || is_id_container {
                    let heading_text = if is_heading {
                        find_named_child(node, "text").map(|t| ctx.text(t))
                    } else {
                        None
                    };
                    let kind = if tag == "template" { "template" } else { "tag" };
                    let label = format_html_label(&tag, &attrs, heading_text);
                    let mut children = Vec::new();
                    if depth < 2 && !is_heading {
                        collect_html_children(node, ctx, depth + 1, &mut children);
                    }
                    out.push(make_symbol(
                        kind,
                        label,
                        ctx.span(node),
                        true,
                        None,
                        children,
                    ));
                } else {
                    collect_html_children(node, ctx, depth, out);
                }
            }
            _ => {}
        }
    }
}

fn find_named_child<'t>(node: Node<'t>, kind: &str) -> Option<Node<'t>> {
    let mut c = node.walk();
    node.named_children(&mut c).find(|ch| ch.kind() == kind)
}

// ---------- CSS ----------

fn extract_css_from_root(root: Node<'_>, ctx: &TsCtx<'_>) -> Vec<OutlineSymbol> {
    let mut out = Vec::new();
    collect_css_nodes(root, ctx, 0, &mut out);
    out
}

fn css_header_before_brace(node: Node<'_>, ctx: &TsCtx<'_>, prefix: &str) -> String {
    let raw = ctx.text(node);
    let head = raw
        .split('{')
        .next()
        .unwrap_or(raw)
        .split(';')
        .next()
        .unwrap_or(raw);
    let cleaned = clean_name(head, 60);
    let stripped = cleaned
        .strip_prefix(prefix)
        .map(str::trim)
        .unwrap_or(&cleaned);
    if stripped.is_empty() {
        prefix.to_string()
    } else {
        stripped.to_string()
    }
}

fn collect_css_nodes(
    container: Node<'_>,
    ctx: &TsCtx<'_>,
    depth: usize,
    out: &mut Vec<OutlineSymbol>,
) {
    let mut cursor = container.walk();
    for node in container.named_children(&mut cursor) {
        let span = ctx.span(node);
        match node.kind() {
            "rule_set" => {
                if let Some(sel) = find_named_child(node, "selectors") {
                    let name = clean_name(ctx.text(sel), 60);
                    if !name.is_empty() {
                        out.push(leaf_symbol("rule", name, span, true));
                    }
                }
            }
            "keyframes_statement" => {
                let name = find_named_child(node, "keyframes_name")
                    .map(|n| clean_name(ctx.text(n), 60))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| css_header_before_brace(node, ctx, "@keyframes"));
                out.push(leaf_symbol("@keyframes", name, span, true));
            }
            "media_statement" | "supports_statement" | "scope_statement" | "at_rule" => {
                let kw = match node.kind() {
                    "media_statement" => "@media".to_string(),
                    "supports_statement" => "@supports".to_string(),
                    "scope_statement" => "@scope".to_string(),
                    _ => find_named_child(node, "at_keyword")
                        .map(|k| ctx.text(k).trim().to_ascii_lowercase())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "@rule".to_string()),
                };
                let name = css_header_before_brace(node, ctx, &kw);
                let mut children = Vec::new();
                if depth == 0
                    && let Some(block) = find_named_child(node, "block")
                {
                    collect_css_nodes(block, ctx, depth + 1, &mut children);
                }
                out.push(make_symbol(kw, name, span, true, None, children));
            }
            _ => {}
        }
    }
}

// ---------- JSON / JSONC and YAML ----------

const MAX_CONFIG_DEPTH: usize = 4;

fn extract_json_from_root(root: Node<'_>, ctx: &TsCtx<'_>) -> Vec<OutlineSymbol> {
    let mut cursor = root.walk();
    root.named_children(&mut cursor)
        .find(|child| matches!(child.kind(), "object" | "array"))
        .map(|value| config_symbols(value, ctx, 0))
        .unwrap_or_default()
}

fn extract_yaml_from_root(root: Node<'_>, ctx: &TsCtx<'_>) -> Vec<OutlineSymbol> {
    let mut out = Vec::new();
    let mut cursor = root.walk();
    for doc in root.named_children(&mut cursor) {
        out.extend(config_symbols(doc, ctx, 0));
    }
    out
}

fn unwrap_yaml_value(mut node: Node<'_>) -> Node<'_> {
    while matches!(
        node.kind(),
        "document" | "block_node" | "flow_node" | "block_sequence_item"
    ) {
        let mut cursor = node.walk();
        let next = node.named_children(&mut cursor).find(|child| {
            !matches!(
                child.kind(),
                "comment" | "anchor" | "tag" | "directive" | "yaml_directive" | "tag_directive"
            )
        });
        let Some(value) = next else { break };
        node = value;
    }
    node
}

fn config_pairs(node: Node<'_>) -> Vec<Node<'_>> {
    let mut pairs = Vec::new();
    for child in node.named_children(&mut node.walk()) {
        match child.kind() {
            "pair" | "block_mapping_pair" | "flow_pair" => pairs.push(child),
            // JSONC trailing commas may wrap valid pairs in a recovery node.
            "ERROR" => pairs.extend(
                child
                    .named_children(&mut child.walk())
                    .filter(|n| n.kind() == "pair"),
            ),
            _ => {}
        }
    }
    pairs
}

fn pair_key(pair: Node<'_>, ctx: &TsCtx<'_>) -> Option<String> {
    let key = pair.child_by_field_name("key")?;
    let name = clean_name(strip_quotes(ctx.text(key)), 80);
    (!name.is_empty()).then_some(name)
}

fn pair_label(pair: Node<'_>, ctx: &TsCtx<'_>) -> Option<String> {
    let value = unwrap_yaml_value(pair.child_by_field_name("value")?);
    if !matches!(
        value.kind(),
        "string" | "number" | "plain_scalar" | "double_quote_scalar" | "single_quote_scalar"
    ) {
        return None;
    }
    let label = clean_name(strip_quotes(ctx.text(value)), 80);
    (!label.is_empty()).then_some(label)
}

fn config_symbols(node: Node<'_>, ctx: &TsCtx<'_>, depth: usize) -> Vec<OutlineSymbol> {
    if depth >= MAX_CONFIG_DEPTH {
        return Vec::new();
    }
    let value = unwrap_yaml_value(node);
    let mut out = Vec::new();
    match value.kind() {
        "object" | "block_mapping" | "flow_mapping" => {
            for pair in config_pairs(value) {
                let Some(name) = pair_key(pair, ctx) else {
                    continue;
                };
                let children = pair
                    .child_by_field_name("value")
                    .map(|v| config_symbols(v, ctx, depth + 1))
                    .unwrap_or_default();
                let detail = match name.as_str() {
                    "name" | "id" => pair_label(pair, ctx),
                    _ => None,
                };
                out.push(make_symbol(
                    "key",
                    name,
                    ctx.span(pair),
                    true,
                    detail,
                    children,
                ));
            }
        }
        "array" | "block_sequence" | "flow_sequence" => {
            for item in value.named_children(&mut value.walk()) {
                let object = unwrap_yaml_value(item);
                if !matches!(object.kind(), "object" | "block_mapping" | "flow_mapping") {
                    continue;
                }
                let pairs = config_pairs(object);
                let label = ["name", "id"].into_iter().find_map(|wanted| {
                    pairs.iter().find_map(|&pair| {
                        let key = pair.child_by_field_name("key")?;
                        if strip_quotes(ctx.text(key)) == wanted {
                            pair_label(pair, ctx)
                        } else {
                            None
                        }
                    })
                });
                let name = label.or_else(|| pair_key(*pairs.first()?, ctx));
                if let Some(name) = name {
                    let children = config_symbols(object, ctx, depth + 1);
                    out.push(make_symbol(
                        "key",
                        name,
                        ctx.span(item),
                        true,
                        None,
                        children,
                    ));
                }
            }
        }
        _ => {}
    }
    out
}

// ---------- TOML ----------

fn extract_toml_from_root(root: Node<'_>, ctx: &TsCtx<'_>) -> Vec<OutlineSymbol> {
    let mut out = Vec::new();
    let mut cursor = root.walk();
    for node in root.named_children(&mut cursor) {
        match node.kind() {
            "table" | "table_array_element" => {
                let kind = if node.kind() == "table_array_element" {
                    "array-table"
                } else {
                    "table"
                };
                if let Some(name) = extract_toml_key(node, ctx) {
                    let mut children = Vec::new();
                    let mut tc = node.walk();
                    for ch in node.named_children(&mut tc) {
                        if ch.kind() == "pair"
                            && let Some(k) = extract_toml_key(ch, ctx)
                        {
                            children.push(leaf_symbol("key", k, ctx.span(ch), true));
                        }
                    }
                    out.push(make_symbol(
                        kind,
                        name,
                        ctx.span(node),
                        true,
                        None,
                        children,
                    ));
                }
            }
            "pair" => {
                if let Some(name) = extract_toml_key(node, ctx) {
                    out.push(leaf_symbol("key", name, ctx.span(node), true));
                }
            }
            _ => {}
        }
    }
    out
}

fn extract_toml_key(node: Node<'_>, ctx: &TsCtx<'_>) -> Option<String> {
    let mut c = node.walk();
    for ch in node.named_children(&mut c) {
        if matches!(ch.kind(), "bare_key" | "dotted_key" | "quoted_key") {
            let raw = ctx.text(ch);
            let cleaned = if ch.kind() == "quoted_key" {
                clean_name(strip_quotes(raw), 80)
            } else {
                clean_name(raw, 80)
            };
            if !cleaned.is_empty() {
                return Some(cleaned);
            }
        }
    }
    None
}

// ---------- Bash ----------

fn extract_bash_from_root(root: Node<'_>, ctx: &TsCtx<'_>) -> Vec<OutlineSymbol> {
    let mut out = Vec::new();
    let mut cursor = root.walk();
    for node in root.named_children(&mut cursor) {
        if node.kind() == "function_definition"
            && let Some(name) = ctx.field_text(node, "name")
        {
            out.push(leaf_symbol("function", name, ctx.span(node), true));
        }
    }
    out
}
