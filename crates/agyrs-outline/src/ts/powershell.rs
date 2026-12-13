use super::extract::{MAX_CONTAINER_DEPTH, TsCtx, leaf_symbol, make_symbol, parse_tree_for_lang};
use super::walk::{MAX_AST_ANALYSIS_BYTES, WalkControl, walk_tree_preorder};
use agyrs_core::OutlineSymbol;
use agyrs_core::lang::FileLang;
use tree_sitter::Node;

/// Recurse only into named functions. A parameter default can contain arbitrary
/// expressions and variables, so only take the direct variable declaration.
pub(super) fn symbols(root: Node<'_>, ctx: &TsCtx<'_>, depth: usize) -> Vec<OutlineSymbol> {
    let mut output = Vec::new();
    walk_tree_preorder(root, |node| {
        if node == root {
            return WalkControl::Continue;
        }
        let (kind, token) = match node.kind() {
            "function_statement" => ("function", "function_name"),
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
            let children = if depth < MAX_CONTAINER_DEPTH {
                symbols(node, ctx, depth + 1)
            } else {
                Vec::new()
            };
            // Match the script-level visibility convention used by the shell outline.
            let visible = depth == 0 && !name.to_ascii_lowercase().starts_with("private:");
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
        if matches!(node.kind(), "command_name" | "function_name")
            && node.named_child_count() == 0
            && let Some(name) = source.get(node.byte_range())
        {
            output.push((node.start_position().column, name));
        }
        WalkControl::Continue
    });
    Some(output)
}
