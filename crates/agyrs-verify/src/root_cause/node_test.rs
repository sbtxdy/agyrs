//! Structured diagnostic parsing, dedup keys, and diff extraction for Node.js `node --test`.

use super::js_pytest::{is_js_test_error_line, is_js_test_frame_line};
use super::{is_dedup_summary_line, is_runner_boundary_header, normalize_error_key};
use regex::Regex;
use std::collections::BTreeSet;
use std::sync::LazyLock;

static NODE_LOC_COLON: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:\([^\r\n()]+:\d+(?::\d+)?\)|(?:file:///|(?:[A-Za-z]:[\\/]))[^\s'\x22]+:\d+(?::\d+)?|[^\s'\x22]+\.[cm]?[jt]sx?:\d+(?::\d+)?)")
        .expect("node stack frame pattern")
});

pub(super) fn is_node_test_fail_header(trimmed: &str) -> bool {
    if let Some(rest) = trimmed.strip_prefix("✖ ") {
        let r = rest.trim();
        return !r.is_empty() && !r.eq_ignore_ascii_case("failing tests:");
    }
    if let Some(rest) = trimmed.strip_prefix("not ok ") {
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        return digits > 0
            && rest[digits..].starts_with(char::is_whitespace)
            && !rest[digits..].trim().is_empty();
    }
    false
}

fn is_tap_ok_line(trimmed: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix("ok ") else {
        return false;
    };
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    digits > 0 && rest[digits..].starts_with(char::is_whitespace)
}

fn is_tap_plan_line(trimmed: &str) -> bool {
    trimmed
        .strip_prefix("1..")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

fn is_node_test_stop(trimmed: &str) -> bool {
    is_runner_boundary_header(trimmed)
        || trimmed.eq_ignore_ascii_case("✖ failing tests:")
        || trimmed.starts_with("✔ ")
        || trimmed.starts_with("✓ ")
        || trimmed.starts_with("▶ ")
        || is_tap_ok_line(trimmed)
        || is_tap_plan_line(trimmed)
        || trimmed.starts_with("ℹ ")
        || trimmed.starts_with("# tests")
        || trimmed.starts_with("# suites")
        || trimmed.starts_with("# pass")
        || trimmed.starts_with("# fail")
        || trimmed.starts_with("# cancelled")
        || trimmed.starts_with("# skipped")
        || trimmed.starts_with("# todo")
        || trimmed.starts_with("# duration_ms")
        || trimmed.starts_with("test at ")
        || is_dedup_summary_line(trimmed)
        || trimmed.starts_with("Traceback (most recent call last):")
}

pub(super) fn match_node_test_header<S: AsRef<str>>(
    lines: &[S],
    raw: &str,
    trimmed: &str,
    next_idx: usize,
) -> bool {
    if !is_node_test_fail_header(trimmed) {
        return false;
    }
    if trimmed.starts_with("✖ ") {
        let block_indent = raw.len() - raw.trim_start().len();
        if let Some(next_raw) = lines[next_idx..]
            .iter()
            .map(|s| s.as_ref())
            .find(|l| !l.trim().is_empty())
        {
            let next_indent = next_raw.len() - next_raw.trim_start().len();
            let next_trim = next_raw.trim();
            if next_indent > block_indent
                && (next_trim.starts_with("✔ ")
                    || next_trim.starts_with("✓ ")
                    || next_trim.starts_with("✖ ")
                    || next_trim.starts_with("▶ "))
            {
                return false;
            }
        }
    }
    true
}

pub(super) fn consume_node_test_details<S: AsRef<str>>(
    lines: &[S],
    mut i: usize,
    block_indent: usize,
) -> usize {
    let mut next = i;
    while next < lines.len() {
        let raw = lines[next].as_ref();
        let trimmed = raw.trim();
        next += 1;
        if trimmed.is_empty() {
            continue;
        }
        if is_node_test_stop(trimmed) {
            break;
        }
        if trimmed == "..." {
            i = next;
            break;
        }
        let indent = raw.len() - raw.trim_start().len();
        if indent > block_indent
            || (block_indent == 0
                && (is_js_test_error_line(trimmed)
                    || is_js_test_frame_line(trimmed)
                    || trimmed == "---"))
        {
            i = next;
            continue;
        }
        break;
    }
    i
}

fn is_node_yaml_meta_line(trimmed: &str) -> bool {
    trimmed == "---"
        || trimmed == "..."
        || [
            "actual:",
            "expected:",
            "operator:",
            "error:",
            "code:",
            "name:",
            "generatedMessage:",
            "failureType:",
            "duration_ms:",
            "stack:",
            "location:",
        ]
        .iter()
        .any(|prefix| trimmed.starts_with(prefix))
}

fn is_node_diff_legend(trimmed: &str) -> bool {
    trimmed == "+ actual - expected"
        || trimmed == "- expected + actual"
        || trimmed == "+ actual"
        || trimmed == "- expected"
        || trimmed.starts_with("+ actual - expected ")
        || trimmed.starts_with("- expected + actual ")
}

fn is_generic_node_assertion_header(trimmed: &str) -> bool {
    trimmed.ends_with(':')
        || trimmed.starts_with("name:")
        || trimmed.starts_with("code:")
        || trimmed == "AssertionError"
        || trimmed == "AssertionError [ERR_ASSERTION]"
        || trimmed.starts_with("error: |-")
        || trimmed == "error:"
}

pub(crate) fn is_node_test_frame_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    if is_js_test_frame_line(trimmed) {
        return true;
    }
    if let Some(rest) = trimmed.strip_prefix("location:") {
        return NODE_LOC_COLON.is_match(rest);
    }
    if is_node_yaml_meta_line(trimmed) {
        return false;
    }
    NODE_LOC_COLON.is_match(trimmed)
}

pub(crate) fn find_node_test_error_line(
    lines: &[String],
    start: usize,
    end: usize,
) -> Option<usize> {
    find_node_test_error_idx(lines, start, end)
}

fn find_node_test_error_idx<S: AsRef<str>>(lines: &[S], start: usize, end: usize) -> Option<usize> {
    for idx in start..end {
        let trimmed = lines[idx].as_ref().trim();
        if is_js_test_error_line(trimmed) {
            return Some(idx);
        }
        if let Some(val) = trimmed.strip_prefix("error:") {
            let v = val.trim();
            if (v.is_empty() || matches!(v, "|-" | "|" | "|+" | ">-" | ">"))
                && let Some(offset) = lines[idx + 1..end]
                    .iter()
                    .position(|l| !l.as_ref().trim().is_empty())
            {
                return Some(idx + 1 + offset);
            }
            return Some(idx);
        }
    }
    (start..end).find(|&idx| {
        let trimmed = lines[idx].as_ref().trim();
        trimmed.starts_with("name:") || trimmed.starts_with("code:")
    })
}

pub(super) fn extract_node_test_key<S: AsRef<str>>(
    lines: &[S],
    start: usize,
    end: usize,
) -> Option<(String, String)> {
    let err_idx = find_node_test_error_idx(lines, start + 1, end)?;
    let err_trimmed = lines[err_idx].as_ref().trim();
    let mut key = normalize_error_key(err_trimmed);
    let mut actual = None;
    let mut expected = None;
    let mut operator = None;
    let mut diff_plus: Vec<String> = Vec::new();
    let mut diff_minus: Vec<String> = Vec::new();
    for item in &lines[start + 1..end] {
        let trimmed = item.as_ref().trim();
        if trimmed.is_empty() {
            continue;
        }
        if actual.is_none()
            && let Some(val) = trimmed.strip_prefix("actual:")
            && !val.trim().is_empty()
        {
            actual = Some(normalize_error_key(trimmed));
        } else if expected.is_none()
            && let Some(val) = trimmed.strip_prefix("expected:")
            && !val.trim().is_empty()
        {
            expected = Some(normalize_error_key(trimmed));
        } else if operator.is_none()
            && let Some(val) = trimmed.strip_prefix("operator:")
            && !val.trim().is_empty()
        {
            operator = Some(normalize_error_key(trimmed));
        } else if diff_plus.len() < 2
            && trimmed.starts_with("+ ")
            && !trimmed.starts_with("+++ ")
            && !is_node_diff_legend(trimmed)
        {
            diff_plus.push(normalize_error_key(trimmed));
        } else if diff_minus.len() < 2
            && trimmed.starts_with("- ")
            && !trimmed.starts_with("--- ")
            && !is_node_diff_legend(trimmed)
        {
            diff_minus.push(normalize_error_key(trimmed));
        }
    }
    let has_actual_or_expected = actual.is_some() || expected.is_some();
    for detail in [actual, expected, operator].into_iter().flatten() {
        key.push_str(" | ");
        key.push_str(&detail);
    }
    let mut has_distinguishing_detail = has_actual_or_expected;
    if !has_actual_or_expected {
        if !diff_plus.is_empty() || !diff_minus.is_empty() {
            for diff in diff_plus.into_iter().chain(diff_minus) {
                key.push_str(" | ");
                key.push_str(&diff);
            }
            has_distinguishing_detail = true;
        } else if is_generic_node_assertion_header(err_trimmed)
            && let Some(detail) = lines[err_idx + 1..end].iter().find_map(|item| {
                let t = item.as_ref().trim();
                if t.is_empty()
                    || t == "{"
                    || t == "}"
                    || is_node_diff_legend(t)
                    || is_node_yaml_meta_line(t)
                    || is_node_test_frame_line(t)
                {
                    None
                } else {
                    Some(normalize_error_key(t))
                }
            })
        {
            key.push_str(" | ");
            key.push_str(&detail);
            has_distinguishing_detail = true;
        }
    }
    if !has_distinguishing_detail && is_generic_node_assertion_header(err_trimmed) {
        return None;
    }
    Some(("NodeTest".to_string(), key))
}

pub(super) fn collect_node_test_diff_lines(
    lines: &[String],
    start: usize,
    end: usize,
    existing: &BTreeSet<usize>,
) -> Vec<usize> {
    let mut actual = None;
    let mut expected = None;
    let mut operator = None;
    let mut diff_plus = None;
    let mut diff_minus = None;
    for (offset, line) in lines[start..end].iter().enumerate() {
        let idx = start + offset;
        let trimmed = line.trim();
        if trimmed.is_empty() || existing.contains(&idx) || is_node_test_frame_line(trimmed) {
            continue;
        }
        if actual.is_none() && trimmed.starts_with("actual:") {
            actual = Some(idx);
        } else if expected.is_none() && trimmed.starts_with("expected:") {
            expected = Some(idx);
        } else if operator.is_none() && trimmed.starts_with("operator:") {
            operator = Some(idx);
        } else if diff_plus.is_none()
            && trimmed.starts_with("+ ")
            && !trimmed.starts_with("+++ ")
            && !is_node_diff_legend(trimmed)
        {
            diff_plus = Some(idx);
        } else if diff_minus.is_none()
            && trimmed.starts_with("- ")
            && !trimmed.starts_with("--- ")
            && !is_node_diff_legend(trimmed)
        {
            diff_minus = Some(idx);
        }
    }
    let mut out = Vec::new();
    for idx in [actual, expected, operator].into_iter().flatten() {
        if out.len() < 4 && !out.contains(&idx) {
            out.push(idx);
        }
    }
    if actual.is_none() && expected.is_none() {
        for idx in [diff_plus, diff_minus].into_iter().flatten() {
            if out.len() < 4 && !out.contains(&idx) {
                out.push(idx);
            }
        }
    }
    out
}
