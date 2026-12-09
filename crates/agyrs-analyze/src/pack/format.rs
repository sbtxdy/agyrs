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
const MIN_BODY_RESERVE: usize = 360;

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

fn format_file_block_override(
    file: &PackedFile,
    body: &str,
    lines: usize,
    tokens_est: usize,
    tag_extra: &str,
) -> String {
    let role = match file.origin {
        PackOrigin::Seed => "seed".to_string(),
        PackOrigin::Dep(h) => format!("dep hop:{h}"),
    };
    let skel = if file.skeletonized { ", skeleton" } else { "" };
    format!(
        "\n## {} [{role}{skel}{tag_extra}, {lines}L, ~{tokens_est} tok]\n```{}\n{body}\n```\n",
        file.rel_path, file.lang_fence
    )
}

fn format_file_block(file: &PackedFile) -> String {
    format_file_block_override(file, &file.body, file.lines, file.tokens_est, "")
}

fn omission_footer(omitted: usize, compress: PackCompressMode) -> String {
    let compress_hint = match compress {
        PackCompressMode::None => "use --compress deps|skeleton, ",
        PackCompressMode::Deps => "use --compress skeleton, ",
        PackCompressMode::Skeleton => "",
    };
    format!(
        "\n... ({omitted} more file(s) omitted by budget; {compress_hint}raise --max-bytes, narrow paths, or --out <FILE>)"
    )
}

fn try_truncated_first_file_block(
    file: &PackedFile,
    probe_header: &str,
    prefix: &str,
    reserve_footer: &str,
    budget: DualBudget,
) -> Option<(String, usize, usize)> {
    let (src_body, tag_extra) = match file.fallback_skeleton.as_deref() {
        Some(skel) => (skel, ", skeleton (budget fallback, truncated)"),
        None => (file.body.as_str(), ", truncated"),
    };
    let marker = "\n... [truncated to fit budget; raise --max-bytes or use --out <FILE>]";
    let mut kept_lines = Vec::new();
    let mut best: Option<(String, usize, usize)> = None;
    for line in src_body.split('\n') {
        kept_lines.push(line);
        let candidate_body = format!("{}{marker}", kept_lines.join("\n"));
        let line_count = kept_lines.len();
        let tok_est = estimate_tokens(candidate_body.len());
        let block =
            format_file_block_override(file, &candidate_body, line_count, tok_est, tag_extra);
        let probe_tail = format!("{block}{reserve_footer}");
        if budget.fits_joined(probe_header, prefix, &probe_tail) {
            best = Some((block, line_count, candidate_body.len()));
        } else {
            break;
        }
    }
    best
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

    let make_header = |shown_count: usize, total_lines: usize, total_bytes: usize| -> String {
        let total_tokens = estimate_tokens(total_bytes);
        format!(
            "Pack Context: {shown_count}/{} files ({total_lines}L, {total_bytes} B, ~{total_tokens} tok, compress: {}){flags_suffix}\n",
            result.total_candidates,
            compress.as_str()
        )
    };

    if result.files.is_empty() {
        let mut empty_out = make_header(0, 0, 0);
        empty_out.push_str(&format_skipped_section(&result.skipped));
        empty_out.push_str("\nNo packable files matched.");
        return enforce_char_and_byte_budget(&empty_out, budget.chars, budget.bytes);
    }

    let all_lines: usize = result.files.iter().map(|f| f.lines).sum();
    let all_bytes: usize = result.files.iter().map(|f| f.bytes).sum();
    let probe_header = make_header(result.files.len(), all_lines, all_bytes);
    let probe_header_chars = probe_header.chars().count();
    let body_reserve = if result.files.is_empty() {
        0
    } else {
        MIN_BODY_RESERVE
    };
    let tree_max_bytes = (budget.bytes.saturating_mul(45) / 100).min(
        budget
            .bytes
            .saturating_sub(probe_header.len().saturating_add(body_reserve)),
    );
    let tree_max_chars = (budget.chars.saturating_mul(45) / 100).min(
        budget
            .chars
            .saturating_sub(probe_header_chars.saturating_add(body_reserve)),
    );

    let mut prefix = String::with_capacity(probe_header.len() + 512);
    let tree = render_ascii_tree(&result.files);
    let tree_block = format!("\nTree:\n```text\n{tree}\n```\n");
    if tree_block.len() <= tree_max_bytes
        && tree_block.chars().count() <= tree_max_chars
        && budget.fits_joined(&probe_header, &tree_block, "")
    {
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
        let rem_after_compact = budget.sub(&probe_header).sub(&compact_tree);
        if budget.fits_joined(&probe_header, &compact_tree, "")
            && rem_after_compact.bytes >= body_reserve
            && rem_after_compact.chars >= body_reserve
        {
            prefix.push_str(&compact_tree);
        }
    }

    let skipped_sec = format_skipped_section(&result.skipped);
    if !skipped_sec.is_empty() && budget.fits_joined(&probe_header, &prefix, &skipped_sec) {
        let rem_after_skipped = budget.sub(&probe_header).sub(&prefix).sub(&skipped_sec);
        if result.files.is_empty()
            || (rem_after_skipped.bytes >= MIN_BODY_RESERVE
                && rem_after_skipped.chars >= MIN_BODY_RESERVE)
        {
            prefix.push_str(&skipped_sec);
        }
    }

    let total_files = result.files.len();
    let mut body = String::new();
    let mut rendered = 0usize;
    let mut rendered_lines = 0usize;
    let mut rendered_bytes = 0usize;

    for file in &result.files {
        let rem = total_files.saturating_sub(rendered + 1);
        let reserve = if rem > 0 {
            omission_footer(rem, compress)
        } else {
            String::new()
        };

        let full_block = format_file_block(file);
        if budget.fits_joined(
            &probe_header,
            &prefix,
            &format!("{body}{full_block}{reserve}"),
        ) {
            body.push_str(&full_block);
            rendered += 1;
            rendered_lines += file.lines;
            rendered_bytes += file.bytes;
            continue;
        }

        if !file.skeletonized
            && let Some(ref skel) = file.fallback_skeleton
        {
            let skel_lines = if skel.is_empty() {
                0
            } else {
                skel.split('\n').count()
            };
            let skel_tokens = estimate_tokens(skel.len());
            let skel_block = format_file_block_override(
                file,
                skel,
                skel_lines,
                skel_tokens,
                ", skeleton (budget fallback)",
            );
            if budget.fits_joined(
                &probe_header,
                &prefix,
                &format!("{body}{skel_block}{reserve}"),
            ) {
                body.push_str(&skel_block);
                rendered += 1;
                rendered_lines += skel_lines;
                rendered_bytes += skel.len();
                continue;
            }
        }

        if rendered == 0
            && let Some((trunc_block, trunc_lines, trunc_bytes)) =
                try_truncated_first_file_block(file, &probe_header, &prefix, &reserve, budget)
        {
            body.push_str(&trunc_block);
            rendered += 1;
            rendered_lines += trunc_lines;
            rendered_bytes += trunc_bytes;
            continue;
        }

        if budget
            .bytes
            .saturating_sub(probe_header.len() + prefix.len() + body.len())
            < 80
            || budget.chars.saturating_sub(
                probe_header.chars().count() + prefix.chars().count() + body.chars().count(),
            ) < 80
        {
            break;
        }
    }

    let mut out = make_header(rendered, rendered_lines, rendered_bytes);
    out.push_str(&prefix);
    out.push_str(&body);

    let omitted = total_files.saturating_sub(rendered);
    if omitted > 0 {
        let footer = omission_footer(omitted, compress);
        if budget.sub(&out).fits(&footer) {
            out.push_str(&footer);
        }
    }

    enforce_char_and_byte_budget(&out, budget.chars, budget.bytes)
}
