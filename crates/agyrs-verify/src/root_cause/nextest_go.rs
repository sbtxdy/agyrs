//! Structured diagnostic parsing, dedup keys, and diff extraction for `cargo nextest` and `go test`.

use super::compiler::{is_rust_panic_header, is_rust_panic_payload_line};
use super::{is_dedup_summary_line, is_runner_boundary_header, normalize_error_key};
use regex::Regex;
use std::collections::BTreeSet;
use std::sync::LazyLock;

static GO_FRAME_LOC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|[\s\t(])(?:[A-Za-z]:[\\/])?[^\s()<>]+?\.go:\d+(?::\d+)?(?:$|\s|:|\+)")
        .expect("go frame loc pattern")
});
static RUST_FRAME_LOC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:-->|:::|at)\s+(?:[A-Za-z]:[\\/])?[^\r\n:]+:\d+(?::\d+)?|(?:^|[\s(])(?:[A-Za-z]:[\\/])?[^\s()<>]+\.rs:\d+(?::\d+)?")
        .expect("rust frame loc pattern")
});

const MAX_PANIC_PAYLOAD_LINES: usize = 4;

// --- cargo nextest ---

fn strip_nextest_try_prefix(trimmed: &str) -> &str {
    let Some(rest) = trimmed.strip_prefix("TRY ") else {
        return trimmed;
    };
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits > 0 && rest[digits..].starts_with(char::is_whitespace) {
        rest[digits..].trim_start()
    } else {
        trimmed
    }
}

fn parse_nextest_fail_target(trimmed: &str) -> Option<&str> {
    let head = strip_nextest_try_prefix(trimmed);
    let after_open = [
        "FAIL [",
        "TIMEOUT [",
        "ABORT [",
        "EXECFAIL [",
        "LEAK-FAIL [",
    ]
    .iter()
    .find_map(|prefix| head.strip_prefix(prefix))?;
    let (dur, after_close) = after_open.split_once(']')?;
    let dur = dur.trim();
    let target = after_close.trim();
    if dur.is_empty() || !dur.bytes().any(|b| b.is_ascii_digit()) || target.is_empty() {
        return None;
    }
    Some(target)
}

pub(super) fn is_nextest_fail_header(trimmed: &str) -> bool {
    parse_nextest_fail_target(trimmed).is_some()
}

fn is_nextest_counter(counter: &str) -> bool {
    if let Some((num, den)) = counter.split_once('/') {
        return [num.trim(), den.trim()]
            .into_iter()
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()));
    }
    // SKIP pads the entire counter with box-drawing dashes, e.g. (─────) for 13 tests.
    !counter.is_empty() && counter.chars().all(|c| c == '─')
}

fn normalize_nextest_target(raw_target: &str) -> String {
    let mut s = raw_target.trim();
    if let Some(after_lparen) = s.strip_prefix('(')
        && let Some((counter, rest)) = after_lparen.split_once(')')
        && is_nextest_counter(counter)
    {
        s = rest.trim_start();
    }
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(crate) fn extract_nextest_normalized_target(raw: &str) -> Option<String> {
    parse_nextest_fail_target(raw.trim()).map(normalize_nextest_target)
}

fn nextest_duration(field: &str) -> bool {
    field
        .trim()
        .strip_suffix('s')
        .and_then(|elapsed| elapsed.parse::<f64>().ok())
        .is_some_and(|seconds| seconds.is_finite() && seconds >= 0.0)
}

/// Only aligned reporter rows can end captured output. The counter is
/// optional (--show-progress=none/bar), but consistent within a run.
pub(crate) fn is_nextest_output_boundary(raw: &str, trimmed: &str, saw_counter: &mut bool) -> bool {
    let Some((status, rest)) = trimmed.split_once(" [") else {
        return false;
    };
    if raw.len() - raw.trim_start().len() != 12usize.saturating_sub(status.len()) {
        return false;
    }
    if status == "Summary" {
        return is_nextest_summary_line(trimmed);
    }
    let status = strip_nextest_try_prefix(status);
    if !matches!(
        status,
        "PASS" | "FAIL" | "SLOW" | "LEAK" | "LEAK-FAIL" | "SKIP" | "TIMEOUT" | "ABORT" | "EXECFAIL"
    ) {
        return false;
    }
    let Some((duration, target)) = rest.split_once("] ") else {
        return false;
    };
    if target.trim().is_empty() || (status != "SKIP" && !nextest_duration(duration)) {
        return false;
    }
    let numbered = target
        .strip_prefix('(')
        .and_then(|suffix| suffix.split_once(')'))
        .is_some_and(|(counter, _)| is_nextest_counter(counter));
    *saw_counter |= numbered;
    numbered || !*saw_counter
}

pub(crate) fn extract_nextest_case(line: &str, prefix: &str) -> Option<String> {
    let line = strip_nextest_try_prefix(line);
    let (elapsed, target) = line.strip_prefix(prefix)?.split_once(']')?;
    // SKIP intentionally pads the time field with spaces.
    if prefix != "SKIP [" && !nextest_duration(elapsed) {
        return None;
    }
    let target = normalize_nextest_target(target);
    (!target.is_empty()).then_some(target)
}

pub(super) fn extract_nextest_test_name(raw: &str) -> Option<String> {
    let norm = extract_nextest_normalized_target(raw)?;
    norm.split_whitespace().last().map(ToOwned::to_owned)
}

pub(super) fn is_nextest_summary_line(trimmed: &str) -> bool {
    let Some(after_open) = trimmed.strip_prefix("Summary [") else {
        return false;
    };
    let Some((dur, rest)) = after_open.split_once(']') else {
        return false;
    };
    !dur.trim().is_empty() && rest.contains(" run:")
}

pub(super) fn is_nextest_run_reset_line(trimmed: &str) -> bool {
    trimmed.starts_with("Nextest run ID ") || is_nextest_starting_line(trimmed)
}

fn is_nextest_starting_line(trimmed: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix("Starting ") else {
        return false;
    };
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    digits > 0 && rest[digits..].starts_with(" test")
}

fn is_nextest_divider_line(trimmed: &str) -> bool {
    trimmed.chars().count() >= 8 && trimmed.chars().all(|c| c == '─')
}

fn is_nextest_status_boundary(trimmed: &str) -> bool {
    is_nextest_fail_header(trimmed)
        || is_nextest_divider_line(trimmed)
        || is_nextest_starting_line(trimmed)
        || [
            "PASS [",
            "LEAK [",
            "SLOW [",
            "SKIP [",
            "Summary [",
            "Cancelling ",
            "Nextest run ID ",
            "RETRY ",
            "TRY ",
        ]
        .iter()
        .any(|prefix| trimmed.starts_with(prefix))
}

pub(crate) enum NextestOutputSection {
    Anonymous,
    Labeled(String),
}

pub(crate) fn parse_nextest_output_header(trimmed: &str) -> Option<NextestOutputSection> {
    if !trimmed.ends_with("──") && !trimmed.ends_with("--") {
        return None;
    }
    let stripped = trimmed
        .trim_start_matches(['─', '-'])
        .trim_end_matches(['─', '-'])
        .trim();
    if stripped.len() == trimmed.len() {
        return None;
    }
    let lower = stripped.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "stdout" | "stderr" | "combined" | "combined output"
    ) {
        return Some(NextestOutputSection::Anonymous);
    }
    if !trimmed.starts_with("──") && !trimmed.starts_with("--") {
        return None;
    }
    for prefix in ["stdout:", "stderr:", "combined:", "combined output:"] {
        if lower.starts_with(prefix) {
            let label = stripped[prefix.len()..]
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            return Some(NextestOutputSection::Labeled(label));
        }
    }
    None
}

fn nextest_label_matches_target(label: &str, target: &str) -> bool {
    label.is_empty()
        || label == target
        || target
            .strip_suffix(label)
            .is_some_and(|pre| pre.ends_with(' ') || pre.ends_with("::"))
        || label
            .strip_suffix(target)
            .is_some_and(|pre| pre.ends_with(' ') || pre.ends_with("::"))
}

pub(super) fn consume_nextest_details<S: AsRef<str>>(
    lines: &[S],
    start: usize,
    mut i: usize,
) -> usize {
    let target = parse_nextest_fail_target(lines[start].as_ref().trim())
        .map(normalize_nextest_target)
        .unwrap_or_default();
    let header_raw = lines[start].as_ref();
    let block_indent = header_raw.len() - header_raw.trim_start().len();
    let mut next = i;
    let mut in_output = false;
    while next < lines.len() {
        let raw = lines[next].as_ref();
        let trimmed = raw.trim();
        next += 1;
        if trimmed.is_empty() {
            continue;
        }
        if is_nextest_status_boundary(trimmed) || is_dedup_summary_line(trimmed) {
            break;
        }
        if let Some(section) = parse_nextest_output_header(trimmed) {
            match section {
                NextestOutputSection::Anonymous => {
                    in_output = true;
                    i = next;
                    continue;
                }
                NextestOutputSection::Labeled(label) => {
                    if nextest_label_matches_target(&label, &target) {
                        in_output = true;
                        i = next;
                        continue;
                    }
                    break;
                }
            }
        }
        let unindented = !raw.starts_with("    ") && !raw.starts_with('\t');
        if unindented
            && (raw.starts_with("error: test run failed")
                || raw.starts_with("error: command ")
                || is_runner_boundary_header(trimmed)
                || trimmed.starts_with("FAIL\t")
                || (trimmed.starts_with("===") && trimmed.ends_with("===")))
        {
            break;
        }
        if in_output {
            i = next;
            continue;
        }
        let indent = raw.len() - raw.trim_start().len();
        if indent > block_indent || is_rust_panic_header(trimmed) || trimmed.starts_with("Error:") {
            i = next;
            continue;
        }
        break;
    }
    i
}

pub(crate) fn is_nextest_error_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty()
        || trimmed == "failures:"
        || (trimmed.starts_with("test ") && trimmed.ends_with(" ... FAILED"))
        || trimmed.starts_with("test result:")
        || trimmed.starts_with("running ")
    {
        return false;
    }
    is_rust_panic_header(trimmed)
        || trimmed.starts_with("Error:")
        || trimmed.starts_with("Caused by:")
        || trimmed.starts_with("assertion ")
        || trimmed.starts_with("fatal:")
        || trimmed.starts_with("thread '")
        || trimmed.contains("aborted with signal")
        || trimmed.contains("timed out")
        || trimmed.contains("failed to execute")
}

pub(crate) fn is_nextest_frame_line(line: &str) -> bool {
    RUST_FRAME_LOC.is_match(line.trim())
}

fn is_generic_panic_payload(payload: &str) -> bool {
    matches!(
        payload,
        "explicit panic"
            | "not yet implemented"
            | "not implemented"
            | "assertion failed"
            | "internal error: entered unreachable code"
            | "called `Option::unwrap()` on a `None` value"
    )
}

pub(super) fn extract_nextest_key<S: AsRef<str>>(
    lines: &[S],
    start: usize,
    end: usize,
) -> Option<(String, String)> {
    if end <= start + 1 {
        return None;
    }
    for idx in start + 1..end {
        let trimmed = lines[idx].as_ref().trim();
        if is_rust_panic_header(trimmed) {
            let after_at = trimmed
                .split_once(" panicked at ")
                .map_or("", |(_, rest)| rest)
                .trim();
            let (loc, inline_msg) = if let Some(loc_only) = after_at.strip_suffix(':') {
                (loc_only.trim(), None)
            } else if let Some((msg, loc)) = after_at.rsplit_once(", ") {
                (loc.trim(), Some(msg.trim()))
            } else {
                ("", Some(after_at))
            };
            let payload = match inline_msg {
                Some(m) if !m.is_empty() => normalize_error_key(m),
                _ => lines
                    .get(idx + 1)
                    .filter(|_| idx + 1 < end)
                    .map(|s| s.as_ref())
                    .filter(|line| is_rust_panic_payload_line(line))
                    .map(normalize_error_key)?,
            };
            let mut key = if is_generic_panic_payload(&payload) && !loc.is_empty() {
                format!("{payload} @ {loc}")
            } else {
                payload
            };
            let mut left = None;
            let mut right = None;
            for item in &lines[idx + 1..end] {
                let t = item.as_ref().trim();
                if left.is_none() && t.starts_with("left:") {
                    left = Some(normalize_error_key(t));
                } else if right.is_none() && t.starts_with("right:") {
                    right = Some(normalize_error_key(t));
                }
            }
            if let Some(l) = left {
                key.push_str(" | ");
                key.push_str(&l);
            }
            if let Some(r) = right {
                key.push_str(" | ");
                key.push_str(&r);
            }
            return Some(("Nextest".to_string(), key));
        }
    }
    for idx in start + 1..end {
        let trimmed = lines[idx].as_ref().trim();
        if trimmed.starts_with("Error:") {
            let mut key = normalize_error_key(trimmed);
            if let Some(cause) = lines[idx + 1..end]
                .iter()
                .map(|s| s.as_ref().trim())
                .find(|s| s.starts_with("Caused by:"))
            {
                key.push_str(" | ");
                key.push_str(&normalize_error_key(cause));
            }
            return Some(("Nextest".to_string(), key));
        }
    }
    None
}

pub(super) fn collect_nextest_diff_lines(
    lines: &[String],
    start: usize,
    end: usize,
    existing: &BTreeSet<usize>,
) -> Vec<usize> {
    let mut left = None;
    let mut right = None;
    let mut expected = None;
    let mut actual = None;
    let mut extra_payload = Vec::new();
    let mut panic_idx = None;
    for (offset, line) in lines[start..end].iter().enumerate() {
        let idx = start + offset;
        let trimmed = line.trim();
        if panic_idx.is_none() && is_rust_panic_header(trimmed) {
            panic_idx = Some(idx);
        }
        if left.is_none() && trimmed.starts_with("left:") {
            left = Some(idx);
        } else if right.is_none() && trimmed.starts_with("right:") {
            right = Some(idx);
        } else if expected.is_none() && trimmed.to_ascii_lowercase().starts_with("expected:") {
            expected = Some(idx);
        } else if actual.is_none() && trimmed.to_ascii_lowercase().starts_with("actual:") {
            actual = Some(idx);
        }
    }
    if let Some(p) = panic_idx {
        for (offset, line) in lines[p + 1..end]
            .iter()
            .take(MAX_PANIC_PAYLOAD_LINES)
            .enumerate()
        {
            let idx = p + 1 + offset;
            if !is_rust_panic_payload_line(line) {
                break;
            }
            if !existing.contains(&idx) && extra_payload.len() < 2 {
                extra_payload.push(idx);
            }
        }
    }
    let mut out = Vec::new();
    for idx in [left, right, expected, actual].into_iter().flatten() {
        if out.len() < 4 && !existing.contains(&idx) && !out.contains(&idx) {
            out.push(idx);
        }
    }
    for idx in extra_payload {
        if out.len() < 4 && !existing.contains(&idx) && !out.contains(&idx) {
            out.push(idx);
        }
    }
    out
}

// --- Go `go test` ---

pub(super) fn is_go_test_fail_header(trimmed: &str) -> bool {
    trimmed
        .strip_prefix("--- FAIL:")
        .is_some_and(|rest| !rest.trim().is_empty())
}

fn is_go_test_stop(trimmed: &str) -> bool {
    trimmed == "PASS"
        || trimmed == "FAIL"
        || trimmed.starts_with("=== RUN")
        || trimmed.starts_with("=== PAUSE")
        || trimmed.starts_with("=== CONT")
        || trimmed.starts_with("--- PASS:")
        || trimmed.starts_with("--- FAIL:")
        || trimmed.starts_with("--- SKIP:")
        || trimmed.starts_with("FAIL\t")
        || trimmed.starts_with("ok\t")
        || trimmed.starts_with("ok  \t")
        || trimmed.starts_with("?\t")
        || trimmed.starts_with("?   \t")
        || trimmed.starts_with("exit status ")
        || is_dedup_summary_line(trimmed)
        || is_runner_boundary_header(trimmed)
        || trimmed.starts_with("Traceback (most recent call last):")
}

fn is_go_panic_frame_line(trimmed: &str) -> bool {
    trimmed.starts_with("[signal ")
        || trimmed.starts_with("goroutine ")
        || trimmed.starts_with("created by ")
        || (trimmed.contains('.')
            && trimmed.contains('(')
            && trimmed
                .split_once('(')
                .is_some_and(|(head, _)| !head.is_empty() && !head.contains(' ')))
}

pub(super) fn consume_go_test_details<S: AsRef<str>>(lines: &[S], mut i: usize) -> usize {
    let mut next = i;
    let mut in_panic = false;
    while next < lines.len() {
        let raw = lines[next].as_ref();
        let trimmed = raw.trim();
        next += 1;
        if trimmed.is_empty() {
            continue;
        }
        if is_go_test_stop(trimmed) {
            break;
        }
        if trimmed.starts_with("panic:") {
            in_panic = true;
            i = next;
            continue;
        }
        if raw.starts_with([' ', '\t']) || (in_panic && is_go_panic_frame_line(trimmed)) {
            i = next;
            continue;
        }
        break;
    }
    i
}

pub(crate) fn is_go_test_frame_line(line: &str) -> bool {
    GO_FRAME_LOC.is_match(line)
}

fn go_inline_loc_message(trimmed: &str) -> Option<&str> {
    let m = GO_FRAME_LOC.find(trimmed)?;
    let tail = trimmed[m.end()..].trim();
    if tail.is_empty() || tail.starts_with("+0x") {
        return None;
    }
    Some(tail)
}

pub(crate) fn is_go_test_error_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    trimmed.starts_with("panic:")
        || trimmed.starts_with("Error:")
        || trimmed.starts_with("Messages:")
        || trimmed.starts_with("[signal ")
        || (!trimmed.starts_with("Error Trace:") && go_inline_loc_message(trimmed).is_some())
}

fn is_go_expected_line(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("expected:")
        || lower.starts_with("expected ")
        || lower.starts_with("want:")
        || lower.starts_with("want ")
        || lower.starts_with("wanted ")
        || trimmed.starts_with("--- Expected")
}

fn is_go_actual_line(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("actual:")
        || lower.starts_with("actual ")
        || lower.starts_with("got:")
        || lower.starts_with("got ")
        || trimmed.starts_with("+++ Actual")
}

pub(super) fn extract_go_test_key<S: AsRef<str>>(
    lines: &[S],
    start: usize,
    end: usize,
) -> Option<(String, String)> {
    if end <= start + 1 {
        return None;
    }
    let mut primary = None;
    for item in &lines[start + 1..end] {
        let trimmed = item.as_ref().trim();
        if let Some(rest) = trimmed.strip_prefix("panic:") {
            let clean = rest.trim().trim_end_matches("[recovered]").trim();
            primary = Some(format!("panic: {}", normalize_error_key(clean)));
            break;
        }
        if trimmed.starts_with("Error:") {
            primary = Some(normalize_error_key(trimmed));
            break;
        }
        if !trimmed.starts_with("Error Trace:")
            && let Some(msg) = go_inline_loc_message(trimmed)
        {
            primary = Some(normalize_error_key(msg));
            break;
        }
    }
    let mut key = primary?;
    let mut expected = None;
    let mut actual = None;
    let mut messages = None;
    for item in &lines[start + 1..end] {
        let trimmed = item.as_ref().trim();
        if expected.is_none() && is_go_expected_line(trimmed) {
            expected = Some(normalize_error_key(trimmed));
        } else if actual.is_none() && is_go_actual_line(trimmed) {
            actual = Some(normalize_error_key(trimmed));
        } else if messages.is_none() && trimmed.starts_with("Messages:") {
            messages = Some(normalize_error_key(trimmed));
        }
    }
    for detail in [expected, actual, messages].into_iter().flatten() {
        if !key.contains(&detail) {
            key.push_str(" | ");
            key.push_str(&detail);
        }
    }
    Some(("GoTest".to_string(), key))
}

pub(super) fn collect_go_test_diff_lines(
    lines: &[String],
    start: usize,
    end: usize,
    existing: &BTreeSet<usize>,
) -> Vec<usize> {
    let mut expected = None;
    let mut actual = None;
    let mut messages = None;
    let mut diff_minus = None;
    let mut diff_plus = None;
    for (offset, line) in lines[start..end].iter().enumerate() {
        let idx = start + offset;
        let trimmed = line.trim();
        if trimmed.is_empty() || existing.contains(&idx) {
            continue;
        }
        if expected.is_none() && is_go_expected_line(trimmed) {
            expected = Some(idx);
        } else if actual.is_none() && is_go_actual_line(trimmed) {
            actual = Some(idx);
        } else if messages.is_none() && trimmed.starts_with("Messages:") {
            messages = Some(idx);
        } else if diff_minus.is_none() && trimmed.starts_with("- ") && !trimmed.starts_with("--- ")
        {
            diff_minus = Some(idx);
        } else if diff_plus.is_none() && trimmed.starts_with("+ ") && !trimmed.starts_with("+++ ") {
            diff_plus = Some(idx);
        }
    }
    let mut out = Vec::new();
    for idx in [expected, actual, messages, diff_minus, diff_plus]
        .into_iter()
        .flatten()
    {
        if out.len() < 4 && !out.contains(&idx) {
            out.push(idx);
        }
    }
    out
}
