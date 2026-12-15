use super::extract::{
    MAX_CONTAINER_DEPTH, TsCtx, leaf_symbol, make_symbol, parse_tree_for_lang, strip_quotes,
};
use super::walk::{MAX_AST_ANALYSIS_BYTES, WalkControl, walk_tree_preorder};
use agyrs_core::OutlineSymbol;
use agyrs_core::lang::FileLang;
use tree_sitter::Node;

/// Recurse into named declarations. A parameter default can contain arbitrary
/// expressions and variables, so only take the direct variable declaration.
pub(super) fn symbols(root: Node<'_>, ctx: &TsCtx<'_>, depth: usize) -> Vec<OutlineSymbol> {
    let mut output = Vec::new();
    walk_tree_preorder(root, |node| {
        if node == root {
            return WalkControl::Continue;
        }
        let (kind, token) = match node.kind() {
            "function_statement" => ("function", "function_name"),
            "class_statement" => ("class", "simple_name"),
            "enum_statement" => ("enum", "simple_name"),
            "class_method_definition" => ("method", "simple_name"),
            "class_property_definition" => ("property", "variable"),
            "enum_member" => ("variant", "simple_name"),
            "script_parameter" => ("param", "variable"),
            "string_literal" | "comment" => return WalkControl::SkipChildren,
            _ => return WalkControl::Continue,
        };
        let mut cursor = node.walk();
        let Some(name) = node
            .named_children(&mut cursor)
            .find(|child| child.kind() == token)
            .and_then(|child| ctx.clean_text(child))
        else {
            return WalkControl::SkipChildren;
        };
        if kind == "param" {
            let in_script_block = std::iter::successors(node.parent(), Node::parent)
                .take_while(|ancestor| *ancestor != root)
                .any(|ancestor| ancestor.kind() == "script_block_expression");
            if !in_script_block {
                output.push(leaf_symbol(kind, name, ctx.span(node), false));
            }
        } else {
            let children = if depth < MAX_CONTAINER_DEPTH && !matches!(kind, "property" | "variant")
            {
                symbols(node, ctx, depth + 1)
            } else {
                Vec::new()
            };
            let visible = match kind {
                "variant" => true,
                "method" | "property" => {
                    let mut attributes = node.walk();
                    !node.named_children(&mut attributes).any(|child| {
                        child.kind() == "class_attribute"
                            && ctx.text(child).eq_ignore_ascii_case("hidden")
                    })
                }
                _ => depth == 0 && !name.to_ascii_lowercase().starts_with("private:"),
            };
            output.push(make_symbol(
                kind,
                name,
                ctx.span(node),
                visible,
                None,
                children,
            ));
        }
        WalkControl::SkipChildren
    });
    output
}

pub(crate) fn is_manifest(path: &std::path::Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("psd1"))
}

/// Read static data-file keys directly from the parsed hash entries, never their values.
pub(crate) fn manifest_keys(root: Node<'_>, ctx: &TsCtx<'_>, depth: usize) -> Vec<OutlineSymbol> {
    let mut output = Vec::new();
    walk_tree_preorder(root, |node| match node.kind() {
        "string_literal" | "comment" | "script_block_expression" => WalkControl::SkipChildren,
        "hash_entry" if node != root => {
            if let Some(key) = node.named_child(0).filter(|n| n.kind() == "key_expression") {
                let raw = ctx.text(key).trim();
                let name = strip_quotes(raw);
                if !name.is_empty()
                    && (name.len() < raw.len()
                        || key
                            .named_child(0)
                            .is_some_and(|n| n.kind() == "simple_name"))
                {
                    let children = if depth < MAX_CONTAINER_DEPTH {
                        manifest_keys(node, ctx, depth + 1)
                    } else {
                        Vec::new()
                    };
                    output.push(make_symbol(
                        "key",
                        name,
                        ctx.span(node),
                        true,
                        None,
                        children,
                    ));
                }
            }
            WalkControl::SkipChildren
        }
        _ => WalkControl::Continue,
    });
    output
}
/// `&` wraps even a bare command in a command_name_expr. Keep only literal
/// command names and preserve the start of the name inside a quoted token.
pub(crate) fn command_site<'a>(node: Node<'_>, src: &'a [u8]) -> Option<(usize, &'a str)> {
    let token = node.child_by_field_name("command_name")?;
    let raw = token.utf8_text(src).ok()?;
    let name = strip_quotes(raw);
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | ':'))
    {
        return None;
    }
    let inset = usize::from(raw.starts_with(['\'', '"']));
    Some((token.start_position().column + inset, name))
}

/// Only relative, literal script paths are meaningful without executing PowerShell.
pub(super) fn local_import<'a>(node: Node<'_>, src: &'a [u8]) -> Option<(&'a str, &'static str)> {
    let first = node.named_child(0)?.utf8_text(src).ok()?;
    let (path, kind) = if first == "." {
        (node.child_by_field_name("command_name")?, "dot-source")
    } else if first.eq_ignore_ascii_case("Import-Module") {
        let args = node.child_by_field_name("command_elements")?;
        let path = args
            .named_children(&mut args.walk())
            .find(|arg| !matches!(arg.kind(), "command_argument_sep" | "command_parameter"))?;
        (path, "import-module")
    } else {
        return None;
    };
    let raw = path.utf8_text(src).ok()?;
    let mut spec = strip_quotes(raw);
    if !raw.starts_with('\'')
        && let Some((prefix, rest)) = spec.split_once(['/', '\\'])
        && (prefix.eq_ignore_ascii_case("$PSScriptRoot")
            || prefix.eq_ignore_ascii_case("${PSScriptRoot}"))
    {
        spec = rest;
    }
    if spec.starts_with(['/', '\\'])
        || spec.contains(['$', '`', ':', '*', '?', '\'', '"', ',', '\n'])
    {
        return None;
    }
    let (_, extension) = spec.rsplit_once('.')?;
    (extension.eq_ignore_ascii_case("ps1")
        || extension.eq_ignore_ascii_case("psm1")
        || extension.eq_ignore_ascii_case("psd1"))
    .then_some((spec, kind))
}

/// PowerShell command names are not identifiers followed by a parenthesis.
/// Include top-level command sites and preserve byte columns for inspect.
pub fn powershell_sites(source: &str, line0: usize) -> Option<Vec<(usize, &str)>> {
    if source.len() > MAX_AST_ANALYSIS_BYTES {
        return None;
    }
    let tree = parse_tree_for_lang(FileLang::PowerShell, source)?;
    let mut output = Vec::new();
    walk_tree_preorder(tree.root_node(), |node| {
        if node.start_position().row > line0 {
            return WalkControl::Stop;
        }
        if node.end_position().row < line0 || matches!(node.kind(), "string_literal" | "comment") {
            return WalkControl::SkipChildren;
        }
        if node.kind() == "command"
            && let Some(token) = node.child_by_field_name("command_name")
            && token.start_position().row == line0
            && let Some(site) = command_site(node, source.as_bytes())
        {
            output.push(site);
        } else if node.kind() == "function_name"
            && let Some(name) = source.get(node.byte_range())
        {
            output.push((node.start_position().column, name));
        }
        WalkControl::Continue
    });
    Some(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn powershell_local_imports_and_call_operator() {
        let source = r#". ./lib/read.ps1
. .\local.ps1
. "$PSScriptRoot\path with spaces.ps1"
Import-Module ./api/schema.psm1 -Force
import-module -Name '.\local.psm1'
Import-Module $dynamic
. "$OtherRoot\input.ps1"
function global:Invoke-Read { & rEAd-data; & $dynamic }
& 'Read-Data'
"#;
        let mut imports = Vec::new();
        let graph =
            crate::trace::extract_with_imports(Path::new("main.ps1"), source, Some(&mut imports))
                .unwrap();
        let paths: Vec<_> = imports
            .iter()
            .map(|imp| (imp.line, imp.specifier.as_str()))
            .collect();
        assert_eq!(
            paths,
            [
                (1, "./lib/read.ps1"),
                (2, r".\local.ps1"),
                (3, "path with spaces.ps1"),
                (4, "./api/schema.psm1"),
                (5, r".\local.psm1")
            ]
        );
        assert_eq!(graph.functions[0].calls[0].name, "rEAd-data");
        assert_eq!(
            graph.functions[0].calls[1].dispatch,
            agyrs_core::CallDispatch::Dynamic
        );
        assert_eq!(graph.module_calls.last().unwrap().name, "Read-Data");
        assert_eq!(powershell_sites(source, 8).unwrap(), [(3, "Read-Data")]);
    }
}
