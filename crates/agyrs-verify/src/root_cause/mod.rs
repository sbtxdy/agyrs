//! Identify compiler/test diagnostics without swallowing surrounding, unrelated command output.

mod compiler;
mod js_pytest;
mod nextest_go;
mod node_test;

use compiler::{
    CompilerConsumeCtx, cascading_compiler_key, collect_rust_panic_diff_lines,
    consume_compiler_details, match_compiler_header, missing_key, rewrite_abort_count_line,
};
use js_pytest::{
    collect_js_diff_lines, collect_pytest_diff_lines, consume_js_test_details,
    consume_pytest_details, extract_js_test_key, extract_pytest_section_key,
    has_inline_line_number, is_jest_bullet_header, is_js_fail_header, is_pytest_section_header,
    is_vitest_failed_banner, match_js_test_header, parse_pytest_failed_line,
};
use nextest_go::{
    collect_go_test_diff_lines, collect_nextest_diff_lines, consume_go_test_details,
    consume_nextest_details, extract_go_test_key, extract_nextest_key, extract_nextest_test_name,
    is_go_test_fail_header, is_nextest_fail_header, is_nextest_run_reset_line,
    is_nextest_summary_line,
};
pub(crate) use nextest_go::{extract_nextest_case, extract_nextest_normalized_target};
use node_test::{
    collect_node_test_diff_lines, consume_node_test_details, extract_node_test_key,
    is_node_test_fail_header, match_node_test_header,
};
use regex::Regex;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::LazyLock;

pub(crate) use compiler::{
    is_bare_rust_eq_assertion, is_hint, is_rust_panic_header, is_rust_panic_payload_line,
};
pub(crate) use js_pytest::{
    is_js_test_error_line, is_js_test_frame_line, is_pytest_error_line, is_pytest_frame_line,
};
pub(crate) use nextest_go::{
    NextestOutputSection, is_go_test_error_line, is_go_test_frame_line, is_nextest_error_line,
    is_nextest_frame_line, is_nextest_output_boundary, parse_nextest_output_header,
};
pub(crate) use node_test::{find_node_test_error_line, is_node_test_frame_line};

static HEX_ADDR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b0x[0-9a-f]{6,}\b").expect("hex address pattern"));

const MAX_NEXTEST_DEDUP_NAMES: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiagnosticKind {
    Compiler,
    Traceback,
    JsTest,
    Pytest,
    Nextest,
    GoTest,
    NodeTest,
}

#[derive(Debug)]
pub(crate) struct Diagnostic {
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) kind: DiagnosticKind,
    pub(crate) key: Option<(String, String)>,
}

pub(crate) fn is_dedup_summary_line(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.starts_with("(+")
        && trimmed.ends_with(')')
        && (trimmed.contains(" cascaded/similar errors omitted") || trimmed.contains(" more: "))
}

pub(super) fn is_runner_boundary_header(trimmed: &str) -> bool {
    is_nextest_fail_header(trimmed)
        || is_go_test_fail_header(trimmed)
        || is_node_test_fail_header(trimmed)
        || is_js_fail_header(trimmed)
        || is_jest_bullet_header(trimmed)
        || is_vitest_failed_banner(trimmed)
        || is_pytest_section_header(trimmed)
        || parse_pytest_failed_line(trimmed).is_some()
}

pub(super) fn normalize_error_key(raw: &str) -> String {
    let mut s = raw.trim();
    if let Some((head, comment)) = s.rsplit_once(" // ") {
        let c = comment.trim();
        if c.eq_ignore_ascii_case("object.is equality")
            || c.eq_ignore_ascii_case("deep equality")
            || c.eq_ignore_ascii_case("strict equality")
        {
            s = head.trim_end();
        }
    }
    if (s.starts_with("Cannot find module ") || s.starts_with("Failed to resolve import "))
        && let Some((head, _)) = s.rsplit_once(" from ")
    {
        s = head.trim_end();
    }
    let collapsed = s.split_whitespace().collect::<Vec<_>>().join(" ");
    HEX_ADDR.replace_all(&collapsed, "0x<hex>").into_owned()
}

pub(super) fn next_non_empty<S: AsRef<str>>(lines: &[S], start: usize) -> Option<&str> {
    lines[start..]
        .iter()
        .map(|s| s.as_ref().trim())
        .find(|s| !s.is_empty())
}

pub(crate) fn collect_diagnostic_diff_lines(
    kind: DiagnosticKind,
    lines: &[String],
    start: usize,
    end: usize,
    existing: &BTreeSet<usize>,
) -> Vec<usize> {
    let mut extras = match kind {
        DiagnosticKind::Traceback => Vec::new(),
        DiagnosticKind::Compiler => collect_rust_panic_diff_lines(lines, start, end, existing),
        DiagnosticKind::JsTest => collect_js_diff_lines(lines, start, end),
        DiagnosticKind::Pytest => collect_pytest_diff_lines(lines, start, end, existing),
        DiagnosticKind::Nextest => collect_nextest_diff_lines(lines, start, end, existing),
        DiagnosticKind::GoTest => collect_go_test_diff_lines(lines, start, end, existing),
        DiagnosticKind::NodeTest => collect_node_test_diff_lines(lines, start, end, existing),
    };
    extras.retain(|idx| !existing.contains(idx));
    extras
}

fn scan_diagnostics<S: AsRef<str>>(lines: &[S]) -> (Vec<Diagnostic>, Vec<usize>) {
    let mut found = Vec::new();
    let mut redundant_nextest_recaps = Vec::new();
    let mut seen_nextest_summary = false;
    let mut covered_nextest_targets = HashSet::new();
    let mut i = 0;
    while i < lines.len() {
        let start = i;
        i += 1;
        let raw = lines[start].as_ref();
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if seen_nextest_summary && is_nextest_run_reset_line(line) {
            seen_nextest_summary = false;
            covered_nextest_targets.clear();
            continue;
        }
        if is_nextest_summary_line(line) {
            seen_nextest_summary = true;
            continue;
        }
        if line.starts_with("Traceback (most recent call last):") {
            while i < lines.len() && lines[i].as_ref().starts_with(char::is_whitespace) {
                i += 1;
            }
            let key = lines.get(i).and_then(|tail| {
                let (kind, message) = tail.as_ref().split_once(':')?;
                if !kind
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, '_' | '.'))
                {
                    return None;
                }
                i += 1;
                missing_key(kind, message.trim())
            });
            found.push(Diagnostic {
                start,
                end: i,
                kind: DiagnosticKind::Traceback,
                key,
            });
            continue;
        }
        if is_nextest_fail_header(line) {
            let end = consume_nextest_details(lines, start, i);
            if seen_nextest_summary
                && end == start + 1
                && let Some(target) = extract_nextest_normalized_target(line)
                && covered_nextest_targets.contains(&target)
            {
                redundant_nextest_recaps.push(start);
                i = end;
                continue;
            }
            i = end;
            if !seen_nextest_summary && let Some(target) = extract_nextest_normalized_target(line) {
                covered_nextest_targets.insert(target);
            }
            let key = extract_nextest_key(lines, start, i);
            found.push(Diagnostic {
                start,
                end: i,
                kind: DiagnosticKind::Nextest,
                key,
            });
            continue;
        }
        if is_go_test_fail_header(line) {
            i = consume_go_test_details(lines, i);
            let key = extract_go_test_key(lines, start, i);
            found.push(Diagnostic {
                start,
                end: i,
                kind: DiagnosticKind::GoTest,
                key,
            });
            continue;
        }
        if match_node_test_header(lines, raw, line, i) {
            let block_indent = raw.len() - raw.trim_start().len();
            i = consume_node_test_details(lines, i, block_indent);
            let key = extract_node_test_key(lines, start, i);
            found.push(Diagnostic {
                start,
                end: i,
                kind: DiagnosticKind::NodeTest,
                key,
            });
            continue;
        }
        if let Some(mut header) = match_compiler_header(lines, line, i) {
            let is_panic = is_rust_panic_header(line);
            i = consume_compiler_details(
                lines,
                i,
                CompilerConsumeCtx {
                    block_indent: raw.len() - raw.trim_start().len(),
                    is_panic,
                    expect_panic_payload: is_panic && line.ends_with(':'),
                    is_ts: header.is_ts,
                },
            );
            let key = header
                .missing_key
                .take()
                .or_else(|| cascading_compiler_key(&header, lines, start, i));
            found.push(Diagnostic {
                start,
                end: i,
                kind: DiagnosticKind::Compiler,
                key,
            });
            continue;
        }
        if is_pytest_section_header(line) {
            i = consume_pytest_details(lines, i, true);
            let key = extract_pytest_section_key(lines, start, i);
            found.push(Diagnostic {
                start,
                end: i,
                kind: DiagnosticKind::Pytest,
                key,
            });
            continue;
        }
        if let Some(inline_reason) = parse_pytest_failed_line(line) {
            i = consume_pytest_details(lines, i, false);
            let key = inline_reason
                .map(|r| ("PytestFailed".to_string(), normalize_error_key(r)))
                .or_else(|| {
                    extract_pytest_section_key(lines, start, i)
                        .map(|(_, msg)| ("PytestFailed".to_string(), msg))
                });
            found.push(Diagnostic {
                start,
                end: i,
                kind: DiagnosticKind::Pytest,
                key,
            });
            continue;
        }
        if let Some(is_bullet) = match_js_test_header(lines, line, i) {
            let block_indent = raw.len() - raw.trim_start().len();
            let end = consume_js_test_details(lines, i, block_indent, is_bullet);
            if end > start + 1 || has_inline_line_number(line) {
                i = end;
                let key = extract_js_test_key(lines, start, i);
                found.push(Diagnostic {
                    start,
                    end: i,
                    kind: DiagnosticKind::JsTest,
                    key,
                });
            }
        }
    }
    (found, redundant_nextest_recaps)
}

pub(crate) fn diagnostics<S: AsRef<str>>(lines: &[S]) -> Vec<Diagnostic> {
    scan_diagnostics(lines).0
}

fn format_nextest_dedup_note(count: usize, names: &[String]) -> String {
    if names.is_empty() {
        return format!("(+{count} cascaded/similar errors omitted)");
    }
    let shown = names.len().min(MAX_NEXTEST_DEDUP_NAMES);
    let mut joined = names[..shown].join(", ");
    if count > shown {
        joined.push_str(", ...");
    }
    format!("(+{count} more: {joined})")
}

pub(crate) fn group_failure_lines(mut lines: Vec<String>) -> Vec<String> {
    let (blocks, redundant_recaps) = scan_diagnostics(&lines);
    let mut first = HashMap::new();
    let mut counts = vec![0usize; blocks.len()];
    let mut omit = vec![false; lines.len()];
    for idx in redundant_recaps {
        omit[idx] = true;
    }
    let mut repeated_hints = HashMap::<usize, Vec<String>>::new();
    let mut omitted_nextest_names = HashMap::<usize, Vec<String>>::new();
    for (idx, block) in blocks.iter().enumerate() {
        let Some(key) = block.key.as_ref() else {
            continue;
        };
        let initial = *first.entry(key).or_insert(idx);
        if idx != initial {
            counts[initial] += 1;
            omit[block.start..block.end].fill(true);
            if block.kind == DiagnosticKind::Nextest
                && let Some(name) = extract_nextest_test_name(&lines[block.start])
            {
                let list = omitted_nextest_names.entry(initial).or_default();
                if list.len() < MAX_NEXTEST_DEDUP_NAMES && !list.contains(&name) {
                    list.push(name);
                }
            }
            let first_block = &blocks[initial];
            let existing = &lines[first_block.start..first_block.end];
            let hints = repeated_hints.entry(initial).or_default();
            let inline_hint = lines[block.start]
                .split_once(". Did you mean")
                .map(|(_, ending)| format!("Did you mean{ending}"));
            for hint in lines[block.start..block.end]
                .iter()
                .filter(|s| is_hint(s))
                .chain(inline_hint.iter())
            {
                if existing.iter().filter(|s| is_hint(s)).take(2).count() + hints.len() >= 2 {
                    break;
                }
                if !existing.contains(hint) && !hints.contains(hint) {
                    hints.push(hint.clone());
                }
            }
        }
    }
    let mut insertions = HashMap::new();
    for (idx, block) in blocks.iter().enumerate() {
        if counts[idx] > 0 {
            let mut extra = repeated_hints.remove(&idx).unwrap_or_default();
            let note = if block.kind == DiagnosticKind::Nextest {
                let names = omitted_nextest_names.remove(&idx).unwrap_or_default();
                format_nextest_dedup_note(counts[idx], &names)
            } else {
                format!("(+{} cascaded/similar errors omitted)", counts[idx])
            };
            extra.push(note);
            insertions.insert(block.end, extra);
        }
    }
    for line in &mut lines {
        rewrite_abort_count_line(line);
    }
    if insertions.is_empty() && !omit.iter().any(|&skip| skip) {
        return lines;
    }
    let mut out = Vec::with_capacity(lines.len());
    for (i, line) in lines.into_iter().enumerate() {
        if !omit[i] {
            out.push(line);
        }
        if let Some(extra) = insertions.remove(&(i + 1)) {
            out.extend(extra);
        }
    }
    out
}

#[cfg(test)]
mod tests;
