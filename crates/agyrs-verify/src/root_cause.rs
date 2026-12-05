//! Identify compiler/test diagnostics without swallowing surrounding, unrelated command output.

use regex::Regex;
use std::collections::{BTreeSet, HashMap};
use std::sync::LazyLock;

static CODED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:^|:\s+|\s+-\s+)(?:fatal )?error(?:\[(E[0-9]{4})\]| (TS[0-9]+|C[0-9]{4})):\s*(.*)$",
    )
    .expect("compiler diagnostic pattern")
});
static GO: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^.+\.go:\d+(?::\d+)?:\s+(.+)$").expect("Go diagnostic pattern"));
static GCC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^.+:\d+(?::\d+)?:\s+(?:fatal )?error:\s*(.*)$").expect("GCC diagnostic pattern")
});
static MISSING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:cannot find|can't find|could not find|not found|unresolved (?:import|name)|undefined|undeclared|no (?:such|field|method|module)|not (?:defined|declared)|has no (?:member|attribute)|does not exist)\b")
        .expect("missing symbol pattern")
});
static ABORT_COUNT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:error:\s+)?aborting due to (?:(\d+) previous errors?|previous error)\s*;?$")
        .expect("rustc abort summary pattern")
});
static HEX_ADDR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b0x[0-9a-f]{6,}\b").expect("hex address pattern"));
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiagnosticKind {
    Compiler,
    Traceback,
    JsTest,
    Pytest,
}

#[derive(Debug)]
pub(crate) struct Diagnostic {
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) kind: DiagnosticKind,
    pub(crate) key: Option<(String, String)>,
}

pub(crate) fn is_js_test_error_line(line: &str) -> bool {
    JS_ERROR_HEADER.is_match(line.trim())
}

pub(crate) fn is_js_test_frame_line(line: &str) -> bool {
    JS_STACK_FRAME.is_match(line.trim())
}

pub(crate) fn is_pytest_error_line(line: &str) -> bool {
    let s = line.trim_end();
    s == "E" || s.starts_with("E ") || s.starts_with("E\t")
}

pub(crate) fn is_pytest_frame_line(line: &str) -> bool {
    PYTEST_FRAME_LOC.is_match(line.trim())
}

pub(crate) fn is_hint(line: &str) -> bool {
    let line = line.trim().trim_start_matches("= ").trim();
    line.starts_with("help:")
        || line.starts_with("suggestion:")
        || line
            .get(..12)
            .is_some_and(|head| head.eq_ignore_ascii_case("did you mean"))
}

const MAX_PANIC_PAYLOAD_LINES: usize = 4;

fn collect_rust_panic_diff_lines(
    lines: &[String],
    start: usize,
    end: usize,
    existing: &BTreeSet<usize>,
) -> Vec<usize> {
    let mut out = Vec::new();
    let is_panic = start
        .checked_sub(1)
        .and_then(|h| lines.get(h))
        .is_some_and(|h| is_rust_panic_header(h));
    if is_panic {
        let mut extra_payload = 0usize;
        for (offset, line) in lines[start..end].iter().enumerate() {
            let idx = start + offset;
            if !is_rust_panic_payload_line(line) {
                break;
            }
            if existing.contains(&idx) {
                continue;
            }
            out.push(idx);
            extra_payload += 1;
            if extra_payload >= 2 {
                break;
            }
        }
    }
    let mut left = None;
    let mut right = None;
    for (offset, line) in lines[start..end].iter().enumerate() {
        let trimmed = line.trim_start();
        let idx = start + offset;
        if left.is_none() && trimmed.starts_with("left:") {
            left = Some(idx);
        } else if right.is_none() && trimmed.starts_with("right:") {
            right = Some(idx);
        }
    }
    if let Some(i) = left {
        out.push(i);
    }
    if let Some(i) = right {
        out.push(i);
    }
    out
}

fn collect_js_diff_lines(lines: &[String], start: usize, end: usize) -> Vec<usize> {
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

fn collect_pytest_diff_lines(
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
    };
    extras.retain(|idx| !existing.contains(idx));
    extras
}

fn compiler_detail(line: &str) -> bool {
    let line = line.trim_start();
    ["-->", ":::", "|", "= ", "^", "note:"]
        .iter()
        .any(|prefix| line.starts_with(prefix))
        || line
            .trim_start_matches(|c: char| c.is_ascii_digit())
            .trim_start()
            .starts_with('|')
        || is_hint(line)
}

pub(crate) fn is_rust_panic_header(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("thread '") && trimmed.contains(" panicked at ")
}

pub(crate) fn is_rust_panic_payload_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    !trimmed.is_empty()
        && !trimmed.starts_with("left:")
        && !trimmed.starts_with("right:")
        && !compiler_detail(trimmed)
}

fn is_rust_assertion_line(line: &str) -> bool {
    let line = line.trim_start();
    line.starts_with("assertion ") || line.starts_with("left:") || line.starts_with("right:")
}

fn missing_key(code: &str, message: &str) -> Option<(String, String)> {
    // Include qualifiers (e.g. the receiver of a missing method) so unrelated types stay distinct.
    // Inline Did-you-mean text is ancillary and often differs between occurrences.
    let subject = message
        .split(". Did you mean")
        .next()
        .unwrap_or(message)
        .trim_end_matches('.');
    MISSING
        .is_match(subject)
        .then(|| (code.to_string(), subject.to_string()))
}

fn normalize_test_error_key(raw: &str) -> String {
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

fn has_inline_line_number(trimmed: &str) -> bool {
    trimmed.split_whitespace().any(|tok| {
        let stripped = strip_trailing_line_col(tok);
        stripped.len() < tok.len() && has_js_test_ext(tok)
    })
}

fn is_js_fail_header(trimmed: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix("FAIL ") else {
        return false;
    };
    let rest = rest.trim_start();
    if rest.is_empty() {
        return false;
    }
    if rest.contains(" > ") || rest.contains(" [ ") {
        return true;
    }
    let first_tok = rest.split_whitespace().next().unwrap_or("");
    has_js_test_ext(first_tok)
}

fn is_vitest_failed_banner(trimmed: &str) -> bool {
    trimmed.contains('⎯') && {
        let lower = trimmed.to_ascii_lowercase();
        lower.contains("failed tests") || lower.contains("failed suites")
    }
}

fn is_jest_bullet_header(trimmed: &str) -> bool {
    trimmed.strip_prefix("● ").is_some_and(|rest| {
        let r = rest.trim();
        !r.is_empty()
            && r != "Console"
            && !["(SSG)", "(Static)", "(Dynamic)", "(ISR)"]
                .iter()
                .any(|p| r.starts_with(p))
    })
}

fn is_pytest_section_header(trimmed: &str) -> bool {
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

fn parse_pytest_failed_line(trimmed: &str) -> Option<Option<&str>> {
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

fn next_non_empty<S: AsRef<str>>(lines: &[S], start: usize) -> Option<&str> {
    lines[start..]
        .iter()
        .map(|s| s.as_ref().trim())
        .find(|s| !s.is_empty())
}

fn match_compiler_header<S: AsRef<str>>(
    lines: &[S],
    line: &str,
    next_idx: usize,
) -> Option<Option<(String, String)>> {
    if line.contains("error")
        && let Some(cap) = CODED.captures(line)
    {
        let code = cap
            .get(1)
            .or_else(|| cap.get(2))
            .expect("diagnostic code capture");
        Some(missing_key(code.as_str(), &cap[3]))
    } else if line.contains(".go:")
        && let Some(cap) = GO.captures(line)
    {
        Some(missing_key("Go", &cap[1]))
    } else if line.contains("error:")
        && let Some(cap) = GCC.captures(line)
    {
        Some(missing_key("GCC", &cap[1]))
    } else if (line.starts_with("error:")
        && lines[next_idx..]
            .iter()
            .map(|s| s.as_ref().trim_start())
            .find(|s| !s.is_empty())
            .is_some_and(|s| s.starts_with("-->")))
        || (line.starts_with("test ") && line.ends_with(" ... FAILED"))
        || (line.starts_with("thread '") && line.contains(" panicked at "))
    {
        Some(None)
    } else {
        None
    }
}

fn is_panic_payload_stop<S: AsRef<str>>(
    lines: &[S],
    raw: &str,
    trimmed: &str,
    next_idx: usize,
) -> bool {
    trimmed.is_empty()
        || trimmed.starts_with("note:")
        || trimmed.starts_with("stack backtrace:")
        || trimmed.starts_with("left:")
        || trimmed.starts_with("right:")
        || trimmed == "failures:"
        || (trimmed.starts_with("---- ") && trimmed.ends_with(" ----"))
        || (trimmed.starts_with("test ")
            && (trimmed.ends_with(" ... ok")
                || trimmed.ends_with(" ... FAILED")
                || trimmed.ends_with(" ... ignored")))
        || trimmed.starts_with("test result:")
        || trimmed.starts_with("Traceback (most recent call last):")
        || is_js_fail_header(trimmed)
        || is_jest_bullet_header(trimmed)
        || is_vitest_failed_banner(trimmed)
        || is_pytest_section_header(trimmed)
        || parse_pytest_failed_line(trimmed).is_some()
        || match_compiler_header(lines, trimmed, next_idx).is_some()
        || compiler_detail(raw)
}

fn consume_compiler_details<S: AsRef<str>>(
    lines: &[S],
    mut i: usize,
    is_panic: bool,
    expect_panic_payload: bool,
) -> usize {
    let mut next = i;
    if is_panic && expect_panic_payload {
        let mut payload_lines = 0usize;
        while next < lines.len() && payload_lines < MAX_PANIC_PAYLOAD_LINES {
            let raw = lines[next].as_ref();
            let trimmed = raw.trim();
            if is_panic_payload_stop(lines, raw, trimmed, next + 1) {
                break;
            }
            next += 1;
            i = next;
            payload_lines += 1;
        }
    }
    while next < lines.len() {
        let detail = lines[next].as_ref();
        next += 1;
        if detail.trim().is_empty() {
            continue;
        }
        if !(compiler_detail(detail) || (is_panic && is_rust_assertion_line(detail))) {
            break;
        }
        i = next;
    }
    i
}

fn is_js_block_stop(trimmed: &str) -> bool {
    is_js_fail_header(trimmed)
        || is_jest_bullet_header(trimmed)
        || trimmed == "● Console"
        || is_vitest_failed_banner(trimmed)
        || is_pytest_section_header(trimmed)
        || parse_pytest_failed_line(trimmed).is_some()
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
        || (trimmed.contains("error") && CODED.is_match(trimmed))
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

fn match_js_test_header<S: AsRef<str>>(lines: &[S], line: &str, next_idx: usize) -> Option<bool> {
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

fn consume_js_test_details<S: AsRef<str>>(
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

fn extract_js_test_key<S: AsRef<str>>(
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
    let mut key = normalize_test_error_key(err_line);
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
                expected = Some(normalize_test_error_key(trimmed));
            } else if received.is_none() && trimmed.starts_with("Received") && trimmed.contains(':')
            {
                received = Some(normalize_test_error_key(trimmed));
            } else if diff_minus.is_none()
                && trimmed.starts_with("- ")
                && !trimmed.starts_with("- Expected")
            {
                diff_minus = Some(normalize_test_error_key(trimmed));
            } else if diff_plus.is_none()
                && trimmed.starts_with("+ ")
                && !trimmed.starts_with("+ Received")
            {
                diff_plus = Some(normalize_test_error_key(trimmed));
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

fn is_pytest_block_stop(trimmed: &str) -> bool {
    is_pytest_section_header(trimmed)
        || parse_pytest_failed_line(trimmed).is_some()
        || (trimmed.starts_with("===") && trimmed.ends_with("==="))
        || trimmed.starts_with("Traceback (most recent call last):")
        || is_js_fail_header(trimmed)
        || is_jest_bullet_header(trimmed)
        || is_vitest_failed_banner(trimmed)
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

fn consume_pytest_details<S: AsRef<str>>(lines: &[S], mut i: usize, allow_indented: bool) -> usize {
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

fn extract_pytest_section_key<S: AsRef<str>>(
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
        let mut key = normalize_test_error_key(msg);
        let next_idx = start + 1 + offset + 1;
        if msg.starts_with("assert ")
            && next_idx < end
            && is_pytest_error_line(lines[next_idx].as_ref())
        {
            let next_msg = lines[next_idx].as_ref().trim_start_matches('E').trim();
            if next_msg.starts_with("+  where ") || next_msg.starts_with("+ where ") {
                key.push_str(" | ");
                key.push_str(&normalize_test_error_key(next_msg));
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
                return Some(("Pytest".to_string(), normalize_test_error_key(exc)));
            }
        }
    }
    None
}

pub(crate) fn diagnostics<S: AsRef<str>>(lines: &[S]) -> Vec<Diagnostic> {
    let mut found = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let start = i;
        i += 1;
        let raw = lines[start].as_ref();
        let line = raw.trim();
        if line.is_empty() {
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
        if let Some(key) = match_compiler_header(lines, line, i) {
            let is_panic = is_rust_panic_header(line);
            let expect_panic_payload = is_panic && line.ends_with(':');
            i = consume_compiler_details(lines, i, is_panic, expect_panic_payload);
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
                .map(|r| ("PytestFailed".to_string(), normalize_test_error_key(r)))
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
    found
}

pub(crate) fn group_failure_lines(mut lines: Vec<String>) -> Vec<String> {
    let blocks = diagnostics(&lines);
    let mut first = HashMap::new();
    let mut counts = vec![0usize; blocks.len()];
    let mut omit = vec![false; lines.len()];
    let mut repeated_hints = HashMap::<usize, Vec<String>>::new();
    for (idx, block) in blocks.iter().enumerate() {
        let Some(key) = block.key.as_ref() else {
            continue;
        };
        let initial = *first.entry(key).or_insert(idx);
        if idx != initial {
            counts[initial] += 1;
            omit[block.start..block.end].fill(true);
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
            extra.push(format!(
                "(+{} cascaded/similar errors omitted)",
                counts[idx]
            ));
            insertions.insert(block.end, extra);
        }
    }
    for line in &mut lines {
        if line.contains("aborting due to")
            && let Some(cap) = ABORT_COUNT.captures(line.trim())
        {
            let count = cap.get(1).map_or("1", |v| v.as_str());
            *line = format!("Compiler errors reported: {count}");
        }
    }
    if insertions.is_empty() {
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
mod tests {
    use super::*;
    #[test]
    fn keys_require_same_missing_entity_and_same_language_code() {
        let log = [
            "one.ts(2,3): error TS2304: Cannot find name 'Box'.",
            "two.ts(5,8): error TS2304: Cannot find name 'Box'. Did you mean 'Boxes'?",
            "three.ts(8,2): error TS2304: Cannot find name 'Square'.",
            "foo.cpp(1): error C2065: 'foo': undeclared identifier",
            "foo.cpp(2): error C2065: 'foo': undeclared identifier",
            "foo.cpp:8:3: error: 'foo' was not declared in this scope",
            "foo.cpp:9:3: error: 'foo' was not declared in this scope",
            "fail.go:1:2: undefined: Foo",
            "fail.go:2:3: undefined: Foo",
            "error[E0308]: mismatched types",
            "error[E0308]: mismatched types",
            "test suite::alpha ... FAILED",
            "test suite::beta ... FAILED",
            "test result: FAILED. 0 passed; 2 failed",
        ];
        let out = group_failure_lines(log.iter().map(ToString::to_string).collect()).join("\n");
        assert_eq!(
            out.matches("(+1 cascaded/similar errors omitted)").count(),
            4
        );
        for needle in [
            "Square",
            "Did you mean 'Boxes'?",
            "C2065",
            "foo.cpp:8:3",
            "fail.go:1:2",
            "suite::alpha",
            "suite::beta",
            "2 failed",
        ] {
            assert!(out.contains(needle), "{out}");
        }
        assert_eq!(out.matches("mismatched types").count(), 2);
    }

    #[test]
    fn duplicate_tracebacks_keep_unrelated_log_and_skip_only_their_frames() {
        let log = concat!(
            "prefix\nTraceback (most recent call last):\n  File \"a.py\", line 2\nNameError: name 'bad' is not defined\n",
            "progress\nTraceback (most recent call last):\n  File \"b.py\", line 2\nNameError: name 'bad' is not defined\n",
            "unexpected service failure\n"
        );
        let out = group_failure_lines(log.lines().map(ToString::to_string).collect()).join("\n");
        assert!(out.contains("a.py") && !out.contains("b.py"));
        assert!(out.contains("progress\nunexpected service failure"));
    }

    #[test]
    fn vitest_and_jest_failures_deduplicate_same_cause_and_preserve_distinct_errors() {
        let vitest_log = concat!(
            "⎯⎯⎯⎯⎯⎯⎯ Failed Tests 3 ⎯⎯⎯⎯⎯⎯⎯\n",
            "\n",
            " FAIL  src/auth.test.ts > auth > rejects expired\n",
            "TypeError: Cannot read properties of undefined (reading 'verify')\n",
            " ❯ verify src/auth.ts:12:5\n",
            " ❯ src/auth.test.ts:20:10\n",
            "⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯[1/3]⎯\n",
            "\n",
            " FAIL  src/auth.test.ts > auth > rejects revoked\n",
            "TypeError: Cannot read properties of undefined (reading 'verify')\n",
            " ❯ verify src/auth.ts:12:5\n",
            " ❯ src/auth.test.ts:35:10\n",
            "⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯[2/3]⎯\n",
            "\n",
            " FAIL  src/math.test.ts > math > adds\n",
            "AssertionError: expected 5 to be 4 // Object.is equality\n",
            " ❯ src/math.test.ts:8:17\n",
            "⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯[3/3]⎯\n",
            "\n",
            " Test Files  2 failed (2)\n",
        );
        let vitest_out =
            group_failure_lines(vitest_log.lines().map(ToString::to_string).collect()).join("\n");
        assert_eq!(
            vitest_out
                .matches("(+1 cascaded/similar errors omitted)")
                .count(),
            1,
            "{vitest_out}"
        );
        assert!(vitest_out.contains("rejects expired"), "{vitest_out}");
        assert!(!vitest_out.contains("rejects revoked"), "{vitest_out}");
        assert!(
            vitest_out.contains("AssertionError: expected 5 to be 4"),
            "{vitest_out}"
        );
        assert!(
            vitest_out.contains("Test Files  2 failed (2)"),
            "{vitest_out}"
        );

        let jest_log = concat!(
            "FAIL src/auth.test.ts\n",
            "  ● AuthService › rejects expired\n",
            "\n",
            "    TypeError: Cannot read properties of undefined (reading 'verify')\n",
            "\n",
            "      at AuthService.check (src/auth.ts:24:15)\n",
            "\n",
            "  ● AuthService › rejects malformed\n",
            "\n",
            "    TypeError: Cannot read properties of undefined (reading 'verify')\n",
            "\n",
            "      at AuthService.check (src/auth.ts:24:15)\n",
            "\n",
            "  ● math › case a\n",
            "\n",
            "    expect(received).toBe(expected) // Object.is equality\n",
            "\n",
            "    Expected: 2\n",
            "    Received: 3\n",
            "\n",
            "      at Object.<anonymous> (src/math.test.ts:4:21)\n",
            "\n",
            "  ● math › case b\n",
            "\n",
            "    expect(received).toBe(expected) // Object.is equality\n",
            "\n",
            "    Expected: 4\n",
            "    Received: 5\n",
            "\n",
            "      at Object.<anonymous> (src/math.test.ts:9:21)\n",
            "\n",
            "  ● Console\n",
            "    console.log debug\n",
            "Test Suites: 1 failed, 1 total\n",
        );
        let jest_out =
            group_failure_lines(jest_log.lines().map(ToString::to_string).collect()).join("\n");
        assert_eq!(
            jest_out
                .matches("(+1 cascaded/similar errors omitted)")
                .count(),
            1,
            "{jest_out}"
        );
        assert!(jest_out.contains("FAIL src/auth.test.ts"), "{jest_out}");
        assert!(jest_out.contains("rejects expired"), "{jest_out}");
        assert!(!jest_out.contains("rejects malformed"), "{jest_out}");
        assert!(
            jest_out.contains("math › case a") && jest_out.contains("math › case b"),
            "distinct expect() Expected/Received values must stay separate:\n{jest_out}"
        );
        assert!(
            jest_out.contains("Test Suites: 1 failed, 1 total"),
            "{jest_out}"
        );
    }

    #[test]
    fn pytest_sections_and_failed_summary_lines_deduplicate_and_preserve_trailing_logs() {
        let log = concat!(
            "=================================== FAILURES ===================================\n",
            "_____________________________ test_login_expired _______________________________\n",
            "\n",
            "    def test_login_expired():\n",
            ">       assert verify('expired')\n",
            "\n",
            "tests/test_auth.py:12:\n",
            "_ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _\n",
            "\n",
            "self = <AuthClient object at 0x7f8a12345678>\n",
            "\n",
            "    def verify(self, token):\n",
            ">       return decode_jwt(token)\n",
            "E       NameError: name 'decode_jwt' is not defined\n",
            "\n",
            "src/auth.py:28: NameError\n",
            "____________________________ test_login_malformed ______________________________\n",
            "\n",
            "    def test_login_malformed():\n",
            ">       assert verify('bad')\n",
            "\n",
            "tests/test_auth.py:18:\n",
            "_ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _\n",
            "\n",
            "    def verify(self, token):\n",
            ">       return decode_jwt(token)\n",
            "E       NameError: name 'decode_jwt' is not defined\n",
            "\n",
            "src/auth.py:28: NameError\n",
            "_______________________________ test_value_err _________________________________\n",
            "tests/test_auth.py:30: in test_value_err\n",
            "    parse_token('')\n",
            "E   ValueError: empty token\n",
            "=========================== short test summary info ============================\n",
            "FAILED tests/test_auth.py::test_login_expired - NameError: name 'decode_jwt' is not defined\n",
            "FAILED tests/test_auth.py::test_login_malformed - NameError: name 'decode_jwt' is not defined\n",
            "FAILED tests/test_auth.py::test_value_err - ValueError: empty token\n",
            "============================== 3 failed in 0.14s ===============================\n",
            "unexpected service failure\n",
        );
        let out = group_failure_lines(log.lines().map(ToString::to_string).collect()).join("\n");
        assert_eq!(
            out.matches("(+1 cascaded/similar errors omitted)").count(),
            2,
            "{out}"
        );
        assert!(out.contains("test_login_expired"), "{out}");
        assert!(!out.contains("test_login_malformed"), "{out}");
        assert!(out.contains("test_value_err"), "{out}");
        assert!(out.contains("3 failed in 0.14s"), "{out}");
        assert!(out.contains("unexpected service failure"), "{out}");
    }

    #[test]
    fn rust_panic_diagnostic_includes_assertion_left_and_right_lines() {
        let lines = [
            "---- auth::status stdout ----",
            "thread 'auth::status' panicked at src/auth.rs:42:9:",
            "assertion `left == right` failed: status mismatch",
            "  left: 200",
            " right: 401",
            "note: run with `RUST_BACKTRACE=1`",
            "stack backtrace:",
            "   0: std::panicking::begin_panic",
            "---- plain::boom stdout ----",
            "thread 'plain::boom' panicked at src/plain.rs:10:5:",
            "plain custom message",
        ];
        let blocks = diagnostics(&lines);
        assert_eq!(blocks.len(), 2, "{blocks:?}");
        assert_eq!(blocks[0].kind, DiagnosticKind::Compiler);
        assert_eq!(blocks[0].start, 1);
        assert_eq!(blocks[0].end, 6);
        assert_eq!(blocks[1].kind, DiagnosticKind::Compiler);
        assert_eq!(blocks[1].start, 9);
        assert_eq!(blocks[1].end, 11);
    }

    #[test]
    fn rust_173_non_assertion_panic_captures_payload_and_stops_at_boundaries() {
        let lines = [
            "---- unwrap::boom stdout ----",
            "thread 'unwrap::boom' panicked at src/unwrap.rs:14:9:",
            "called `Option::unwrap()` on a `None` value",
            "note: run with `RUST_BACKTRACE=1`",
            "stack backtrace:",
            "   0: std::panicking::begin_panic",
            "---- multi::boom stdout ----",
            "thread 'multi::boom' panicked at src/multi.rs:22:5:",
            "custom state error:",
            "  expected Connected",
            "",
            "unrelated stdout line after blank line",
            "---- capped::boom stdout ----",
            "thread 'capped::boom' panicked at src/capped.rs:30:5:",
            "payload line 1",
            "payload line 2",
            "payload line 3",
            "payload line 4",
            "payload line 5 should be excluded",
        ];
        let blocks = diagnostics(&lines);
        assert_eq!(blocks.len(), 3, "{blocks:?}");
        assert_eq!((blocks[0].start, blocks[0].end), (1, 4));
        assert_eq!((blocks[1].start, blocks[1].end), (7, 10));
        assert_eq!((blocks[2].start, blocks[2].end), (13, 18));
    }
}
