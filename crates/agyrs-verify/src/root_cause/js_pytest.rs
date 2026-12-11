//! Vitest/Jest and Pytest structured diagnostic parsing, dedup keys, and diff extraction.

use super::compiler::{is_coded_compiler_line, is_hint};
use super::{
    is_dedup_summary_line, is_runner_boundary_header, next_non_empty, normalize_error_key,
};
use regex::Regex;
use std::collections::BTreeSet;
use std::sync::LazyLock;

static JS_ERROR_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:[A-Za-z_][A-Za-z0-9_$.]*Error(?:\b|:)|Error:|AssertionError\b|Matcher error:|Cannot find module\b|Failed to resolve import\b|expect\(|thrown:)",
    )
    .expect("js test error pattern")
});
static JS_STACK_FRAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:❯\s+[^\r\n]+:\d+(?::\d+)?\)?$|at\s+(?:[^\r\n()]*\((?:[^\r\n()]+:\d+(?::\d+)?|<anonymous>|native|index \d+)\)|[^\r\n()]+:\d+(?::\d+)?)$)",
    )
    .expect("js stack frame pattern")
});
static JS_CODE_FRAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:>\s*)?\d+\s*\||^\|(?:\s|$|[~^])").expect("js code frame pattern")
});
static VITEST_DIVIDER_END: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^⎯+\[\d+/\d+\]⎯*$").expect("vitest block end divider pattern"));
static PYTEST_FRAME_LOC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:[A-Za-z]:[\\/])?[^\r\n:]+\.py:(\d+):(?:\s+(.*)|$)")
        .expect("pytest frame loc pattern")
});
static PYTEST_LOCAL_VAR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*\s*=\s*.+$").expect("pytest local var pattern")
});

// --- Vitest / Jest ---

pub(crate) fn is_js_test_error_line(line: &str) -> bool {
    JS_ERROR_HEADER.is_match(line.trim())
}

pub(crate) fn is_js_test_frame_line(line: &str) -> bool {
    JS_STACK_FRAME.is_match(line.trim())
}

fn strip_trailing_line_col(token: &str) -> &str {
    let mut s = token;
    for _ in 0..2 {
        if let Some((head, tail)) = s.rsplit_once(':')
            && !tail.is_empty()
            && tail.bytes().all(|b| b.is_ascii_digit())
        {
            s = head;
        } else {
            break;
        }
    }
    s
}

fn has_js_test_ext(token: &str) -> bool {
    let path = strip_trailing_line_col(token);
    let Some((_, ext)) = path.rsplit_once('.') else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs" | "vue" | "svelte" | "astro"
    )
}

pub(super) fn has_inline_line_number(trimmed: &str) -> bool {
    trimmed.split_whitespace().any(|tok| {
        let stripped = strip_trailing_line_col(tok);
        stripped.len() < tok.len() && has_js_test_ext(tok)
    })
}

pub(super) fn is_js_fail_header(trimmed: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix("FAIL ") else {
        return false;
    };
    let rest = rest.trim_start();
    if rest.is_empty() || rest.starts_with('[') {
        return false;
    }
    if rest.contains(" > ") || rest.contains(" [ ") {
        return true;
    }
    let first_tok = rest.split_whitespace().next().unwrap_or("");
    has_js_test_ext(first_tok)
}

pub(super) fn is_vitest_failed_banner(trimmed: &str) -> bool {
    trimmed.contains('⎯') && {
        let lower = trimmed.to_ascii_lowercase();
        lower.contains("failed tests") || lower.contains("failed suites")
    }
}

pub(super) fn is_jest_bullet_header(trimmed: &str) -> bool {
    trimmed.strip_prefix("● ").is_some_and(|rest| {
        let r = rest.trim();
        !r.is_empty()
            && r != "Console"
            && !["(SSG)", "(Static)", "(Dynamic)", "(ISR)"]
                .iter()
                .any(|p| r.starts_with(p))
    })
}

fn is_js_block_stop(trimmed: &str) -> bool {
    is_runner_boundary_header(trimmed)
        || is_dedup_summary_line(trimmed)
        || trimmed == "● Console"
        || trimmed.starts_with("Traceback (most recent call last):")
        || trimmed.starts_with("Test Files ")
        || trimmed.starts_with("Test Suites:")
        || trimmed.starts_with("Tests ")
        || trimmed.starts_with("Tests:")
        || trimmed.starts_with("Snapshots:")
        || trimmed.starts_with("Time:")
        || trimmed.starts_with("Start at ")
        || trimmed.starts_with("Duration ")
        || trimmed.starts_with("Ran all test suites")
        || trimmed.starts_with("Summary of all failing tests")
        || trimmed.starts_with("PASS ")
        || trimmed.starts_with("✓ ")
        || trimmed.starts_with("✔ ")
        || trimmed.starts_with("× ")
        || trimmed.starts_with("✕ ")
        || is_coded_compiler_line(trimmed)
        || (trimmed.starts_with("===") && trimmed.ends_with("==="))
}

fn is_js_diff_or_assertion_line(trimmed: &str) -> bool {
    trimmed.starts_with("Expected")
        || trimmed.starts_with("Received")
        || trimmed.starts_with("expected:")
        || trimmed.starts_with("actual:")
        || trimmed.starts_with("Difference:")
        || trimmed.starts_with("Number of calls:")
        || trimmed.starts_with("@@ ")
        || trimmed == "- Expected"
        || trimmed == "+ Received"
        || trimmed.starts_with("- ")
        || trimmed.starts_with("+ ")
}

fn is_js_detail_line(
    raw: &str,
    trimmed: &str,
    block_indent: usize,
    is_bullet: bool,
    seen_error: bool,
    seen_frame: bool,
) -> bool {
    if is_js_block_stop(trimmed) {
        return false;
    }
    if JS_STACK_FRAME.is_match(trimmed)
        || JS_CODE_FRAME.is_match(trimmed)
        || JS_ERROR_HEADER.is_match(trimmed)
        || is_hint(trimmed)
        || trimmed.starts_with("Caused by:")
        || trimmed.starts_with("Serialized Error:")
    {
        return true;
    }
    if !seen_frame {
        if is_js_diff_or_assertion_line(trimmed) {
            return true;
        }
        let indent = raw.len() - raw.trim_start().len();
        if (seen_error || is_bullet) && indent > block_indent {
            return true;
        }
    }
    false
}

pub(super) fn match_js_test_header<S: AsRef<str>>(
    lines: &[S],
    line: &str,
    next_idx: usize,
) -> Option<bool> {
    if is_jest_bullet_header(line) {
        return Some(true);
    }
    if is_js_fail_header(line) {
        if next_non_empty(lines, next_idx).is_some_and(is_jest_bullet_header) {
            return None;
        }
        return Some(false);
    }
    if is_vitest_failed_banner(line) {
        if next_non_empty(lines, next_idx)
            .is_some_and(|n| is_js_fail_header(n) || is_jest_bullet_header(n))
        {
            return None;
        }
        return Some(false);
    }
    None
}

pub(super) fn consume_js_test_details<S: AsRef<str>>(
    lines: &[S],
    mut i: usize,
    block_indent: usize,
    is_bullet: bool,
) -> usize {
    let mut next = i;
    let mut seen_error = false;
    let mut seen_frame = false;
    while next < lines.len() {
        let raw = lines[next].as_ref();
        let trimmed = raw.trim();
        next += 1;
        if trimmed.is_empty() {
            continue;
        }
        if (seen_error || seen_frame) && VITEST_DIVIDER_END.is_match(trimmed) {
            i = next;
            break;
        }
        if !is_js_detail_line(
            raw,
            trimmed,
            block_indent,
            is_bullet,
            seen_error,
            seen_frame,
        ) {
            break;
        }
        if JS_ERROR_HEADER.is_match(trimmed) {
            seen_error = true;
        }
        if JS_STACK_FRAME.is_match(trimmed) {
            seen_frame = true;
        }
        i = next;
    }
    i
}

pub(super) fn extract_js_test_key<S: AsRef<str>>(
    lines: &[S],
    start: usize,
    end: usize,
) -> Option<(String, String)> {
    let mut err_idx = None;
    for (offset, item) in lines[start + 1..end].iter().enumerate() {
        let trimmed = item.as_ref().trim();
        if trimmed.is_empty() || JS_CODE_FRAME.is_match(trimmed) || JS_STACK_FRAME.is_match(trimmed)
        {
            continue;
        }
        if JS_ERROR_HEADER.is_match(trimmed) {
            err_idx = Some(start + 1 + offset);
            break;
        }
    }
    let err_pos = err_idx?;
    let err_line = lines[err_pos].as_ref().trim();
    let mut key = normalize_error_key(err_line);
    if err_line.starts_with("expect(") {
        let mut expected = None;
        let mut received = None;
        let mut diff_minus = None;
        let mut diff_plus = None;
        for item in &lines[err_pos + 1..end] {
            let trimmed = item.as_ref().trim();
            if JS_STACK_FRAME.is_match(trimmed) || JS_CODE_FRAME.is_match(trimmed) {
                break;
            }
            if expected.is_none() && trimmed.starts_with("Expected") && trimmed.contains(':') {
                expected = Some(normalize_error_key(trimmed));
            } else if received.is_none() && trimmed.starts_with("Received") && trimmed.contains(':')
            {
                received = Some(normalize_error_key(trimmed));
            } else if diff_minus.is_none()
                && trimmed.starts_with("- ")
                && !trimmed.starts_with("- Expected")
            {
                diff_minus = Some(normalize_error_key(trimmed));
            } else if diff_plus.is_none()
                && trimmed.starts_with("+ ")
                && !trimmed.starts_with("+ Received")
            {
                diff_plus = Some(normalize_error_key(trimmed));
            }
        }
        if let Some(exp) = expected.or(diff_minus) {
            key.push_str(" | ");
            key.push_str(&exp);
        }
        if let Some(rec) = received.or(diff_plus) {
            key.push_str(" | ");
            key.push_str(&rec);
        }
    }
    Some(("JsTest".to_string(), key))
}

pub(super) fn collect_js_diff_lines(lines: &[String], start: usize, end: usize) -> Vec<usize> {
    let mut expected = None;
    let mut received = None;
    let mut diff_minus = None;
    let mut diff_plus = None;
    for (offset, line) in lines[start..end].iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || is_js_test_frame_line(trimmed) {
            continue;
        }
        let idx = start + offset;
        if expected.is_none()
            && ((trimmed.starts_with("Expected") && trimmed.contains(':'))
                || trimmed.starts_with("expected:"))
        {
            expected = Some(idx);
        } else if received.is_none()
            && ((trimmed.starts_with("Received") && trimmed.contains(':'))
                || trimmed.starts_with("actual:"))
        {
            received = Some(idx);
        } else if diff_minus.is_none()
            && trimmed.starts_with("- ")
            && !trimmed.starts_with("- Expected")
        {
            diff_minus = Some(idx);
        } else if diff_plus.is_none()
            && trimmed.starts_with("+ ")
            && !trimmed.starts_with("+ Received")
        {
            diff_plus = Some(idx);
        }
    }
    let mut out = Vec::new();
    if let Some(i) = expected.or(diff_minus) {
        out.push(i);
    }
    if let Some(i) = received.or(diff_plus)
        && !out.contains(&i)
    {
        out.push(i);
    }
    out
}

// --- Pytest ---

pub(crate) fn is_pytest_error_line(line: &str) -> bool {
    let s = line.trim_end();
    s == "E" || s.starts_with("E ") || s.starts_with("E\t")
}

pub(crate) fn is_pytest_frame_line(line: &str) -> bool {
    PYTEST_FRAME_LOC.is_match(line.trim())
}

pub(super) fn is_pytest_section_header(trimmed: &str) -> bool {
    let leading = trimmed.bytes().take_while(|&b| b == b'_').count();
    let trailing = trimmed.bytes().rev().take_while(|&b| b == b'_').count();
    if leading < 3 || trailing < 3 || leading + trailing >= trimmed.len() {
        return false;
    }
    let middle = &trimmed[leading..trimmed.len() - trailing];
    middle.starts_with(' ')
        && middle.ends_with(' ')
        && middle.trim().bytes().any(|b| b.is_ascii_alphanumeric())
}

pub(super) fn parse_pytest_failed_line(trimmed: &str) -> Option<Option<&str>> {
    let rest = trimmed.strip_prefix("FAILED ")?;
    let (target, reason) = match rest.split_once(" - ") {
        Some((t, r)) => (t.trim(), Some(r.trim()).filter(|s| !s.is_empty())),
        None => (rest.trim(), None),
    };
    let is_py_node = target.contains(".py::") || target.ends_with(".py");
    is_py_node.then_some(reason)
}

fn is_pytest_subframe_sep(trimmed: &str) -> bool {
    let mut underscores = 0usize;
    for b in trimmed.bytes() {
        if b == b'_' {
            underscores += 1;
        } else if b != b' ' {
            return false;
        }
    }
    underscores >= 3
}

fn is_pytest_code_caret_line(raw: &str) -> bool {
    raw.starts_with("> ") || raw.starts_with(">\t")
}

fn is_pytest_block_stop(trimmed: &str) -> bool {
    is_runner_boundary_header(trimmed)
        || is_dedup_summary_line(trimmed)
        || (trimmed.starts_with("===") && trimmed.ends_with("==="))
        || trimmed.starts_with("Traceback (most recent call last):")
}

fn is_pytest_detail_line(
    raw: &str,
    trimmed: &str,
    allow_indented: bool,
    seen_final_loc: bool,
) -> bool {
    if is_pytest_block_stop(trimmed) {
        return false;
    }
    is_pytest_error_line(raw)
        || is_pytest_code_caret_line(raw)
        || PYTEST_FRAME_LOC.is_match(trimmed)
        || is_pytest_subframe_sep(trimmed)
        || (allow_indented && !seen_final_loc && raw.starts_with([' ', '\t']))
        || (allow_indented && !seen_final_loc && PYTEST_LOCAL_VAR.is_match(trimmed))
        || trimmed.starts_with("During handling of the above exception")
        || trimmed.starts_with("The above exception was the direct cause")
}

pub(super) fn consume_pytest_details<S: AsRef<str>>(
    lines: &[S],
    mut i: usize,
    allow_indented: bool,
) -> usize {
    let mut next = i;
    let mut seen_final_loc = false;
    while next < lines.len() {
        let raw = lines[next].as_ref();
        let trimmed = raw.trim();
        next += 1;
        if trimmed.is_empty() {
            continue;
        }
        if !is_pytest_detail_line(raw, trimmed, allow_indented, seen_final_loc) {
            break;
        }
        if is_pytest_subframe_sep(trimmed)
            || trimmed.starts_with("During handling of the above exception")
            || trimmed.starts_with("The above exception was the direct cause")
        {
            seen_final_loc = false;
        } else if let Some(cap) = PYTEST_FRAME_LOC.captures(trimmed)
            && let Some(suffix) = cap.get(2)
        {
            let tail = suffix.as_str().trim();
            if !tail.is_empty() && !tail.starts_with("in ") {
                seen_final_loc = true;
            }
        }
        i = next;
    }
    i
}

pub(super) fn extract_pytest_section_key<S: AsRef<str>>(
    lines: &[S],
    start: usize,
    end: usize,
) -> Option<(String, String)> {
    for (offset, item) in lines[start + 1..end].iter().enumerate() {
        let raw = item.as_ref();
        if !is_pytest_error_line(raw) {
            continue;
        }
        let msg = raw.trim_start_matches('E').trim();
        if msg.is_empty() {
            continue;
        }
        let mut key = normalize_error_key(msg);
        let next_idx = start + 1 + offset + 1;
        if msg.starts_with("assert ")
            && next_idx < end
            && is_pytest_error_line(lines[next_idx].as_ref())
        {
            let next_msg = lines[next_idx].as_ref().trim_start_matches('E').trim();
            if next_msg.starts_with("+  where ") || next_msg.starts_with("+ where ") {
                key.push_str(" | ");
                key.push_str(&normalize_error_key(next_msg));
            }
        }
        return Some(("Pytest".to_string(), key));
    }
    for item in lines[start + 1..end].iter().rev() {
        let trimmed = item.as_ref().trim();
        if let Some(cap) = PYTEST_FRAME_LOC.captures(trimmed)
            && let Some(suffix) = cap.get(2)
        {
            let exc = suffix.as_str().trim();
            if !exc.is_empty() && !exc.starts_with("in ") {
                return Some(("Pytest".to_string(), normalize_error_key(exc)));
            }
        }
    }
    None
}

pub(super) fn collect_pytest_diff_lines(
    lines: &[String],
    start: usize,
    end: usize,
    existing: &BTreeSet<usize>,
) -> Vec<usize> {
    let mut primary = Vec::new();
    let mut diff_minus = None;
    let mut diff_plus = None;
    let mut secondary = Vec::new();
    for (offset, line) in lines[start..end].iter().enumerate() {
        let idx = start + offset;
        if existing.contains(&idx) || !is_pytest_error_line(line) {
            continue;
        }
        let body = line.trim_start_matches('E').trim();
        if body.is_empty()
            || matches!(
                body,
                "Full diff:"
                    | "Differing items:"
                    | "Common items:"
                    | "Left contains more items:"
                    | "Right contains more items:"
            )
            || body.starts_with("Use -v ")
            || body.starts_with("Omitting ")
        {
            continue;
        }
        if body.starts_with("assert ")
            || body.starts_with("AssertionError:")
            || body.starts_with("+  where ")
            || body.starts_with("+ where ")
        {
            if primary.len() < 2 {
                primary.push(idx);
            }
        } else if diff_minus.is_none() && body.starts_with("- ") {
            diff_minus = Some(idx);
        } else if diff_plus.is_none() && body.starts_with("+ ") {
            diff_plus = Some(idx);
        } else if secondary.len() < 2 && (body.contains(" != ") || body.contains(" == ")) {
            secondary.push(idx);
        }
    }
    let mut out = primary;
    for idx in [diff_minus, diff_plus].into_iter().flatten() {
        if out.len() < 2 && !out.contains(&idx) {
            out.push(idx);
        }
    }
    for idx in secondary {
        if out.len() < 2 && !out.contains(&idx) {
            out.push(idx);
        }
    }
    out
}
