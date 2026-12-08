//! Tree rendering, token stats, and DualBudget formatting for `pack_context`.

use super::collect::{
    CollectResult, PackCompressMode, PackOrigin, PackedFile, SkippedFile, estimate_tokens,
};
use crate::workspace_io::DualBudget;
use agyrs_core::budget::enforce_char_and_byte_budget;
use std::collections::BTreeMap;
use std::fmt::Write as _;

const MAX_DISPLAY_SKIPPED: usize = 10;
const MAX_TREE_LINES: usize = 120;

#[derive(Default)]
struct TreeNode {
    children: BTreeMap<String, TreeNode>,
    file_info: Option<String>,
}

fn insert_tree_path(root: &mut TreeNode, file: &PackedFile) {
    let parts: Vec<&str> = file.rel_path.split('/').collect();
    let mut cur = root;
    for (idx, part) in parts.iter().enumerate() {
        cur = cur.children.entry((*part).to_string()).or_default();
        if idx + 1 == parts.len() {
            let role = match file.origin {
                PackOrigin::Seed => "seed".to_string(),
                PackOrigin::Dep(h) => format!("dep:{h}"),
            };
            let skel = if file.skeletonized { ", skel" } else { "" };
            cur.file_info = Some(format!("({role}{skel}, ~{} tok)", file.tokens_est));
        }
    }
}

fn render_tree_recursive(node: &TreeNode, prefix: &str, lines: &mut Vec<String>, max_lines: usize) {
    if lines.len() >= max_lines {
        return;
    }
    let count = node.children.len();
    for (idx, (name, child)) in node.children.iter().enumerate() {
        if lines.len() >= max_lines {
            return;
        }
        let is_last = idx + 1 == count;
        let branch = if is_last { "+-- " } else { "|-- " };
        if let Some(ref info) = child.file_info
            && child.children.is_empty()
        {
            lines.push(format!("{prefix}{branch}{name} {info}"));
        } else {
            lines.push(format!("{prefix}{branch}{name}/"));
            let next_prefix = if is_last {
                format!("{prefix}    ")
            } else {
                format!("{prefix}|   ")
            };
            render_tree_recursive(child, &next_prefix, lines, max_lines);
        }
    }
}

fn render_ascii_tree(files: &[PackedFile]) -> String {
    let mut root = TreeNode::default();
    for f in files {
        insert_tree_path(&mut root, f);
    }
    let mut lines = Vec::new();
    render_tree_recursive(&root, "", &mut lines, MAX_TREE_LINES);
    let mut out = lines.join("\n");
    if lines.len() >= MAX_TREE_LINES {
        out.push_str("\n... (tree truncated)");
    }
    out
}

fn format_skipped_section(skipped: &[SkippedFile]) -> String {
    if skipped.is_empty() {
        return String::new();
    }
    let mut out = format!("\nSkipped ({}):\n", skipped.len());
    for s in skipped.iter().take(MAX_DISPLAY_SKIPPED) {
        let _ = writeln!(out, "- {} ({})", s.rel_path, s.reason);
    }
    if skipped.len() > MAX_DISPLAY_SKIPPED {
        let _ = writeln!(out, "- ... (+{} more)", skipped.len() - MAX_DISPLAY_SKIPPED);
    }
    out
}

fn format_file_block(file: &PackedFile) -> String {
    let role = match file.origin {
        PackOrigin::Seed => "seed".to_string(),
        PackOrigin::Dep(h) => format!("dep hop:{h}"),
    };
    let skel = if file.skeletonized { ", skeleton" } else { "" };
    format!(
        "\n## {} [{role}{skel}, {}L, ~{} tok]\n```{}\n{}\n```\n",
        file.rel_path, file.lines, file.tokens_est, file.lang_fence, file.body
    )
}

pub(crate) fn render_pack_context(
    result: &CollectResult,
    compress: PackCompressMode,
    budget: DualBudget,
) -> String {
    let mut flags = Vec::new();
    if let Some(scanned) = result.graph_scanned_files {
        flags.push(format!("graph: {scanned} files"));
    }
    if result.scan_truncated {
        flags.push("incomplete scan".to_string());
    }
    if result.files_capped {
        flags.push(format!("capped at {}", result.files.len()));
    }
    let flags_suffix = if flags.is_empty() {
        String::new()
    } else {
        format!(" [{}]", flags.join("; "))
    };

    let make_header = |shown_files: &[PackedFile]| -> String {
        let total_bytes: usize = shown_files.iter().map(|f| f.bytes).sum();
        let total_tokens: usize = estimate_tokens(total_bytes);
        let total_lines: usize = shown_files.iter().map(|f| f.lines).sum();
        format!(
            "Pack Context: {}/{} files ({total_lines}L, {total_bytes} B, ~{total_tokens} tok, compress: {}){flags_suffix}\n",
            shown_files.len(),
            result.total_candidates,
            compress.as_str()
        )
    };

    if result.files.is_empty() {
        let mut empty_out = make_header(&[]);
        empty_out.push_str(&format_skipped_section(&result.skipped));
        empty_out.push_str("\nNo packable files matched.");
        return enforce_char_and_byte_budget(&empty_out, budget.chars, budget.bytes);
    }

    let probe_header = make_header(&result.files);
    let mut prefix = String::with_capacity(probe_header.len() + 512);
    let tree = render_ascii_tree(&result.files);
    let tree_block = format!("\nTree:\n```text\n{tree}\n```\n");
    if budget.fits_joined(&probe_header, &tree_block, "") {
        prefix.push_str(&tree_block);
    } else {
        let compact_tree = format!(
            "\nTree: {} files across {} roots (omitted under tight budget)\n",
            result.files.len(),
            result
                .files
                .iter()
                .filter_map(|f| f.rel_path.split('/').next())
                .collect::<std::collections::BTreeSet<_>>()
                .len()
        );
        if budget.fits_joined(&probe_header, &compact_tree, "") {
            prefix.push_str(&compact_tree);
        }
    }

    let skipped_sec = format_skipped_section(&result.skipped);
    if !skipped_sec.is_empty() && budget.fits_joined(&probe_header, &prefix, &skipped_sec) {
        prefix.push_str(&skipped_sec);
    }

    let total_files = result.files.len();
    let mut body = String::new();
    let mut rendered = 0usize;

    for (idx, file) in result.files.iter().enumerate() {
        let block = format_file_block(file);
        let rem = total_files.saturating_sub(idx + 1);
        let reserve = if rem > 0 {
            format!(
                "\n... (+{rem} more files omitted due to budget; use --compress deps|skeleton, narrow paths, or --out <FILE>)"
            )
        } else {
            String::new()
        };
        if budget.fits_joined(&probe_header, &prefix, &format!("{body}{block}{reserve}")) {
            body.push_str(&block);
            rendered += 1;
        } else {
            break;
        }
    }

    let mut out = make_header(&result.files[..rendered]);
    out.push_str(&prefix);
    out.push_str(&body);

    let omitted = total_files.saturating_sub(rendered);
    if omitted > 0 {
        let footer = format!(
            "\n... (+{omitted} more files omitted due to budget; use --compress deps|skeleton, narrow paths, or --out <FILE>)"
        );
        if budget.sub(&out).fits(&footer) {
            out.push_str(&footer);
        }
    }

    enforce_char_and_byte_budget(&out, budget.chars, budget.bytes)
}
