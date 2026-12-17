//! Tree rendering, token stats, and DualBudget formatting for `pack_context`.

use super::collect::{
    CollectResult, PackCompressMode, PackOrigin, PackedFile, SkippedFile, estimate_tokens,
};
use crate::workspace_io::{DualBudget, Report};
use agyrs_core::continuation::Coverage;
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

fn insert_tree_path(root: &mut TreeNode, file: &PackedFile, status: &str) {
    let parts: Vec<&str> = file.rel_path.split('/').collect();
    let mut cur = root;
    for (idx, part) in parts.iter().enumerate() {
        cur = cur.children.entry((*part).to_string()).or_default();
        if idx + 1 == parts.len() {
            let role = match file.origin {
                PackOrigin::Seed => "seed".to_string(),
                PackOrigin::Dep(h) => format!("dep:{h}"),
            };
            cur.file_info = Some(format!("[{status}] ({role})"));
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

fn render_ascii_tree(files: &[PackedFile], statuses: &[&str]) -> String {
    let mut root = TreeNode::default();
    for (file, status) in files.iter().zip(statuses) {
        insert_tree_path(&mut root, file, status);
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

struct FileBlock {
    text: String,
    body_start: usize,
    lines: usize,
    bytes: usize,
}

fn format_file_block_override(
    file: &PackedFile,
    body: &str,
    lines: usize,
    tokens_est: usize,
    tag_extra: &str,
) -> FileBlock {
    let role = match file.origin {
        PackOrigin::Seed => "seed".to_string(),
        PackOrigin::Dep(h) => format!("dep hop:{h}"),
    };
    let skel = if file.skeletonized { ", skeleton" } else { "" };
    let mut width = 3;
    let mut run = 0;
    for byte in body.bytes() {
        if byte == b'`' {
            run += 1;
            width = width.max(run + 1);
        } else {
            run = 0;
        }
    }
    let fence = "`".repeat(width);
    let mut text = format!(
        "\n## {} [{role}{skel}{tag_extra}, {lines}L, ~{tokens_est} tok]\n{fence}{}\n",
        file.rel_path, file.lang_fence
    );
    let body_start = text.len();
    text.reserve(body.len() + width + 2);
    text.push_str(body);
    let _ = writeln!(text, "\n{fence}");
    FileBlock {
        text,
        body_start,
        lines,
        bytes: body.len(),
    }
}

fn format_file_block(file: &PackedFile) -> FileBlock {
    format_file_block_override(file, &file.body, file.lines, file.tokens_est, "")
}

fn omission_footer(omitted: usize, compress: PackCompressMode) -> String {
    let compress_hint = match compress {
        PackCompressMode::None => "set compress to deps or skeleton, ",
        PackCompressMode::Deps => "set compress to skeleton, ",
        PackCompressMode::Skeleton => "",
    };
    format!(
        "\n... ({omitted} more file(s) omitted by budget; {compress_hint}narrow paths or raise max_chars)"
    )
}

fn try_truncated_first_file_block(file: &PackedFile, available: DualBudget) -> Option<FileBlock> {
    let (src_body, tag_extra) = match file.fallback_skeleton.as_deref() {
        Some(skel) => (skel, ", skeleton (budget fallback, truncated)"),
        None => (file.body.as_str(), ", truncated"),
    };
    let marker = "\n... [truncated to fit budget; raise max_chars or read by line range]";
    // Both the fence and the numeric labels grow monotonically with the prefix.
    // Probe the rendered block so even a split run of backticks fits both limits.
    let fit = |limit: usize, ends: Option<&[usize]>| {
        let mut low = 0;
        let mut high = limit;
        let mut best = None;
        while low < high {
            let mid = (low + high) / 2;
            let (end, lines) = match ends {
                Some(rows) => (rows[mid], mid + 1),
                None => (mid + 1, 1),
            };
            let head = agyrs_core::budget::slice_utf8_bytes(src_body, end);
            let body = format!("{head}{marker}");
            let block = format_file_block_override(
                file,
                &body,
                lines,
                estimate_tokens(body.len()),
                tag_extra,
            );
            if available.fits(&block.text) {
                best = Some(block);
                low = mid + 1;
            } else {
                high = mid;
            }
        }
        best
    };
    let ends: Vec<_> = src_body
        .match_indices('\n')
        .map(|(idx, _)| idx)
        .chain(std::iter::once(src_body.len()))
        .take_while(|end| *end < available.bytes)
        .collect();
    if let Some(block) = fit(ends.len(), Some(&ends)) {
        return Some(block);
    }
    // A single long line can exceed the whole budget. Only show a nonblank prefix.
    fit(src_body.len().min(available.bytes), None)
        .filter(|block| !src_body[..block.bytes - marker.len()].trim().is_empty())
}

#[cfg(test)]
pub(crate) fn render_pack_context(
    result: &CollectResult,
    compress: PackCompressMode,
    budget: DualBudget,
) -> Report {
    render(result, compress, budget, false).0
}

/// Only source rows can be observed, even when the next line in the file
/// happens to match a truncation notice or a closing fence.
pub(super) struct SourceBlock {
    pub index: usize,
    pub start: usize,
    pub lines: usize,
}

pub(super) fn render(
    result: &CollectResult,
    compress: PackCompressMode,
    budget: DualBudget,
    tree_last: bool,
) -> (Report, Vec<SourceBlock>) {
    let mut flags = Vec::new();
    let mut coverage = Coverage::default();
    if let Some(scanned) = result.graph_scanned_files {
        flags.push(format!("graph: {scanned} files"));
    }
    if result.scan_truncated {
        coverage.scan_gap("incomplete_scan");
        flags.push("incomplete scan".to_string());
    }
    for name in &result.missing_grammars {
        coverage.scan_gap("missing_grammar");
        flags.push(agyrs_core::lang::grammar_unavailable(name));
    }
    if result.files_capped {
        coverage.omit("max_files");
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

    if !result.skipped.is_empty() {
        coverage.scan_gap("skipped_files");
    }
    if result.skipped.len() > MAX_DISPLAY_SKIPPED {
        coverage.omit("skipped_file_list");
    }
    if result.files.is_empty() {
        let mut empty_out = make_header(0, 0, 0);
        empty_out.push_str(&format_skipped_section(&result.skipped));
        empty_out.push_str("\nNo packable files matched.");
        return (Report::bounded(empty_out, budget, coverage), Vec::new());
    }

    let all_lines: usize = result.files.iter().map(|f| f.lines).sum();
    let all_bytes: usize = result.files.iter().map(|f| f.bytes).sum();
    let probe_header = make_header(result.files.len(), all_lines, all_bytes);
    let probe_header_chars = probe_header.chars().count();
    let first = &result.files[0];
    let first_block = format_file_block(first);
    let first_footer = if result.files.len() > 1 {
        omission_footer(result.files.len() - 1, compress)
    } else {
        String::new()
    };
    let primary_fits = budget.fits_joined(&probe_header, &first_block.text, &first_footer);
    let body_reserve = if primary_fits {
        MIN_BODY_RESERVE.max(first_block.text.len() + first_footer.len())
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
    // Reserve the longest label before packing; render actual outcomes below.
    let mut statuses = vec!["skeleton"; result.files.len()];
    let tree = render_ascii_tree(&result.files, &statuses);
    let tree_block = format!("\nTree:\n```text\n{tree}\n```\n");
    if tree_block.len() <= tree_max_bytes
        && tree_block.chars().count() <= tree_max_chars
        && budget.fits_joined(&probe_header, &tree_block, "")
    {
        prefix.push_str(&tree_block);
    } else {
        coverage.omit("tree_budget");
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
            || (rem_after_skipped.bytes >= body_reserve && rem_after_skipped.chars >= body_reserve)
        {
            prefix.push_str(&skipped_sec);
        }
    }

    let mut remaining = budget.sub(&probe_header).sub(&prefix);
    let total_files = result.files.len();
    let mut body = String::new();
    let mut rendered = 0usize;
    let mut rendered_lines = 0usize;
    let mut rendered_bytes = 0usize;

    let mut offsets = Vec::new();
    statuses.fill("omitted");
    for (index, file) in result.files.iter().enumerate() {
        let rem = total_files.saturating_sub(rendered + 1);
        let reserve = if rem > 0 {
            omission_footer(rem, compress)
        } else {
            String::new()
        };

        let full_block = format_file_block(file);
        if remaining.fits_joined(&full_block.text, &reserve, "") {
            if file.skeletonized {
                statuses[index] = "skeleton";
            } else {
                statuses[index] = "full";
                offsets.push(SourceBlock {
                    index,
                    start: body.len() + full_block.body_start,
                    lines: file.lines,
                });
            }
            remaining = remaining.sub(&full_block.text);
            body.push_str(&full_block.text);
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
            if remaining.fits_joined(&skel_block.text, &reserve, "") {
                statuses[index] = "skeleton";
                coverage.omit("skeleton_fallback");
                remaining = remaining.sub(&skel_block.text);
                body.push_str(&skel_block.text);
                rendered += 1;
                rendered_lines += skel_lines;
                rendered_bytes += skel.len();
                continue;
            }
        }

        if rendered == 0
            && let Some(trunc_block) = try_truncated_first_file_block(file, remaining.sub(&reserve))
        {
            if file.skeletonized || file.fallback_skeleton.is_some() {
                statuses[index] = "skeleton";
            } else {
                statuses[index] = "partial";
                offsets.push(SourceBlock {
                    index,
                    start: body.len() + trunc_block.body_start,
                    lines: trunc_block.lines,
                });
            }
            coverage.omit("output_budget");
            remaining = remaining.sub(&trunc_block.text);
            body.push_str(&trunc_block.text);
            rendered += 1;
            rendered_lines += trunc_block.lines;
            rendered_bytes += trunc_block.bytes;
            continue;
        }

        if rendered == 0 || remaining.bytes < 80 || remaining.chars < 80 {
            break;
        }
    }

    let mut out = make_header(rendered, rendered_lines, rendered_bytes);
    if prefix.starts_with(&tree_block) {
        let final_tree = render_ascii_tree(&result.files, &statuses);
        prefix.replace_range(
            ..tree_block.len(),
            &format!("\nTree:\n```text\n{final_tree}\n```\n"),
        );
    }
    // A spill preview is a verbatim prefix. Put the tree after the blocks so
    // that a visible [full] entry always follows its entire source on a page.
    if !tree_last {
        out.push_str(&prefix);
    }
    for block in &mut offsets {
        block.start += out.len();
    }
    out.push_str(&body);
    if tree_last {
        out.push_str(&prefix);
    }

    let omitted = total_files.saturating_sub(rendered);
    if omitted > 0 {
        coverage.omit("output_budget");
        let footer = omission_footer(omitted, compress);
        if budget.sub(&out).fits(&footer) {
            out.push_str(&footer);
        }
    }

    (Report::bounded(out, budget, coverage), offsets)
}
