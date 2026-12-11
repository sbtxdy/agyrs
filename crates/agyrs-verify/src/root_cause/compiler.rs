//! Compiler and Rust panic diagnostic matching, detail consumption, and cascading dedup keys.

use super::{is_dedup_summary_line, normalize_error_key};
use regex::Regex;
use std::collections::BTreeSet;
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
static DENY_LINT_NOTE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"`(?:-D\s+|#\[deny\()([A-Za-z0-9_:-]+)(?:\)\])?`")
        .expect("rustc deny lint note pattern")
});

const MAX_PANIC_PAYLOAD_LINES: usize = 4;

const CASCADING_CODES: &[&str] = &[
    "E0308", "E0061", "E0277", "E0063", "E0560", "E0382", "E0502", "E0596", "TS2322", "TS2345",
    "TS2554", "TS2353", "TS2741", "TS2769",
];

pub(super) struct CompilerHeaderMatch<'a> {
    pub(super) code: Option<&'a str>,
    pub(super) message: &'a str,
    pub(super) is_ts: bool,
    pub(super) is_rustc_error_arrow: bool,
    pub(super) missing_key: Option<(String, String)>,
}

pub(crate) fn is_hint(line: &str) -> bool {
    let line = line.trim().trim_start_matches("= ").trim();
    line.starts_with("help:")
        || line.starts_with("suggestion:")
        || line
            .get(..12)
            .is_some_and(|head| head.eq_ignore_ascii_case("did you mean"))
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

pub(crate) fn is_bare_rust_eq_assertion(line: &str) -> bool {
    matches!(
        line.trim(),
        "assertion `left == right` failed"
            | "assertion `left != right` failed"
            | "assertion failed: `(left == right)`"
            | "assertion failed: `(left != right)`"
    )
}

pub(super) fn is_coded_compiler_line(trimmed: &str) -> bool {
    trimmed.contains("error") && CODED.is_match(trimmed)
}

pub(super) fn rewrite_abort_count_line(line: &mut String) {
    if line.contains("aborting due to")
        && let Some(cap) = ABORT_COUNT.captures(line.trim())
    {
        let count = cap.get(1).map_or("1", |v| v.as_str());
        *line = format!("Compiler errors reported: {count}");
    }
}

pub(super) fn compiler_detail(line: &str) -> bool {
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

fn is_rust_assertion_line(line: &str) -> bool {
    let line = line.trim_start();
    line.starts_with("assertion ") || line.starts_with("left:") || line.starts_with("right:")
}

pub(super) fn missing_key(code: &str, message: &str) -> Option<(String, String)> {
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

fn normalize_compiler_subject(message: &str) -> String {
    let subject = message
        .split(". Did you mean")
        .next()
        .unwrap_or(message)
        .trim()
        .trim_end_matches('.');
    normalize_error_key(subject)
}

fn extract_e0308_type_detail<S: AsRef<str>>(
    message: &str,
    lines: &[S],
    block_start: usize,
    block_end: usize,
) -> Option<String> {
    if let Some(pos) = message.find("expected ")
        && message[pos..].contains("found ")
    {
        return Some(normalize_compiler_subject(&message[pos..]));
    }
    let body = &lines[block_start + 1..block_end];
    for item in body {
        let trimmed = item.as_ref().trim();
        if let Some(pos) = trimmed.find("expected ")
            && trimmed[pos..].contains("found ")
        {
            return Some(normalize_compiler_subject(&trimmed[pos..]));
        }
    }
    for (idx, item) in body.iter().enumerate() {
        let trimmed = item.as_ref().trim();
        let after_note = trimmed
            .strip_prefix("= note:")
            .or_else(|| trimmed.strip_prefix("note:"))
            .map(str::trim);
        if let Some(exp_line) = after_note.filter(|s| s.starts_with("expected ")) {
            for next in body.iter().skip(idx + 1).take(3) {
                let next_trimmed = next.as_ref().trim().trim_start_matches('|').trim();
                if let Some(pos) = next_trimmed.find("found ") {
                    return Some(format!(
                        "{} | {}",
                        normalize_compiler_subject(exp_line),
                        normalize_compiler_subject(&next_trimmed[pos..])
                    ));
                }
            }
        }
    }
    None
}

fn rustc_numbered_code_after_pipe(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let after_digits = trimmed[digits..].trim_start();
    after_digits.strip_prefix('|')
}

fn extract_caret_callee_and_arg<S: AsRef<str>>(
    lines: &[S],
    block_start: usize,
    block_end: usize,
) -> (Option<String>, Option<String>) {
    let mut callee = None;
    let mut arg_detail = None;
    for idx in block_start + 1..block_end {
        let trimmed = lines[idx].as_ref().trim_start();
        let Some(after_pipe) = trimmed.strip_prefix('|') else {
            continue;
        };
        if !after_pipe.contains('^') {
            continue;
        }
        let mut caret_start = None;
        let mut caret_len = 0usize;
        for (col, ch) in after_pipe.chars().enumerate() {
            if ch == '^' {
                if caret_start.is_none() {
                    caret_start = Some(col);
                }
                caret_len += 1;
            } else if caret_start.is_some() {
                break;
            }
        }
        if callee.is_none()
            && let Some(start_col) = caret_start
            && idx > block_start + 1
            && let Some(code_after_pipe) = rustc_numbered_code_after_pipe(lines[idx - 1].as_ref())
        {
            let slice: String = code_after_pipe
                .chars()
                .skip(start_col)
                .take(caret_len)
                .collect();
            let candidate = slice.trim();
            if !candidate.is_empty() && candidate.chars().any(char::is_alphanumeric) {
                callee = Some(candidate.to_string());
            }
        }
        if arg_detail.is_none() {
            let tail = after_pipe
                .trim_start_matches([' ', '^', '-', '~', '+'])
                .trim();
            if tail.contains("argument") {
                arg_detail = Some(normalize_compiler_subject(tail));
            }
        }
    }
    (callee, arg_detail)
}

fn extract_e0061_detail<S: AsRef<str>>(
    lines: &[S],
    block_start: usize,
    block_end: usize,
) -> Option<String> {
    for idx in block_start + 1..block_end {
        let trimmed = lines[idx].as_ref().trim();
        if trimmed.starts_with("note:") && trimmed.contains("defined here") {
            for next in &lines[idx + 1..block_end] {
                let n = next.as_ref().trim();
                if n.is_empty() {
                    continue;
                }
                if let Some(loc) = n.strip_prefix("-->") {
                    let loc = loc.trim();
                    if !loc.is_empty() {
                        return Some(format!("def:{loc}"));
                    }
                }
                break;
            }
        }
    }
    let (callee, arg_detail) = extract_caret_callee_and_arg(lines, block_start, block_end);
    match (callee, arg_detail) {
        (Some(c), Some(a)) => Some(format!("callee:{c} | {a}")),
        (Some(c), None) => Some(format!("callee:{c}")),
        (None, _) => None,
    }
}

fn extract_clippy_deny_lint<S: AsRef<str>>(
    lines: &[S],
    block_start: usize,
    block_end: usize,
) -> Option<String> {
    for item in &lines[block_start + 1..block_end] {
        let trimmed = item.as_ref().trim();
        if !(trimmed.starts_with("= note:") || trimmed.starts_with("note:")) {
            continue;
        }
        if let Some(cap) = DENY_LINT_NOTE.captures(trimmed) {
            let lint = cap[1].replace('-', "_");
            if !lint.is_empty() && lint != "warnings" {
                return Some(lint);
            }
        }
    }
    None
}

fn extract_e0382_type_note<S: AsRef<str>>(
    lines: &[S],
    block_start: usize,
    block_end: usize,
) -> Option<String> {
    for item in &lines[block_start + 1..block_end] {
        let trimmed = item.as_ref().trim();
        if let Some(pos) = trimmed.find("has type `") {
            let rest = &trimmed[pos + "has type `".len()..];
            if let Some(end_tick) = rest.find('`') {
                let ty = rest[..end_tick].trim();
                if !ty.is_empty() {
                    return Some(ty.to_string());
                }
            }
        }
    }
    None
}

fn extract_ts_detail<S: AsRef<str>>(
    code: &str,
    lines: &[S],
    block_start: usize,
    block_end: usize,
) -> Option<String> {
    for item in &lines[block_start + 1..block_end] {
        let trimmed = item.as_ref().trim();
        if trimmed.is_empty() {
            continue;
        }
        if code == "TS2554"
            && let Some(pos) = trimmed.find("An argument for ")
        {
            return Some(normalize_compiler_subject(&trimmed[pos..]));
        }
        if code == "TS2769"
            && (trimmed.starts_with("Argument of type ")
                || trimmed.starts_with("Type ")
                || trimmed.starts_with("No overload"))
        {
            return Some(normalize_compiler_subject(trimmed));
        }
    }
    if code == "TS2769" {
        for item in &lines[block_start + 1..block_end] {
            let trimmed = item.as_ref().trim();
            if trimmed.starts_with("Overload ") {
                return Some(normalize_compiler_subject(trimmed));
            }
        }
    }
    None
}

pub(super) fn cascading_compiler_key<S: AsRef<str>>(
    header: &CompilerHeaderMatch<'_>,
    lines: &[S],
    block_start: usize,
    block_end: usize,
) -> Option<(String, String)> {
    let Some(code) = header.code else {
        if header.is_rustc_error_arrow {
            let lint = extract_clippy_deny_lint(lines, block_start, block_end)?;
            let subject = normalize_compiler_subject(header.message);
            if !subject.is_empty() {
                return Some((format!("Lint:{lint}"), subject));
            }
        }
        return None;
    };
    if !CASCADING_CODES.contains(&code) {
        return None;
    }
    let subject = normalize_compiler_subject(header.message);
    if subject.is_empty() {
        return None;
    }
    match code {
        "E0308" => {
            let detail = extract_e0308_type_detail(header.message, lines, block_start, block_end)?;
            Some((code.to_string(), format!("{subject} | {detail}")))
        }
        "E0061" => {
            let detail = extract_e0061_detail(lines, block_start, block_end)?;
            Some((code.to_string(), format!("{subject} | {detail}")))
        }
        "E0382" => {
            let key = match extract_e0382_type_note(lines, block_start, block_end) {
                Some(ty) => format!("{subject} | type:{ty}"),
                None => subject,
            };
            Some((code.to_string(), key))
        }
        "TS2554" | "TS2769" => {
            let detail = extract_ts_detail(code, lines, block_start, block_end)?;
            Some((code.to_string(), format!("{subject} | {detail}")))
        }
        _ => Some((code.to_string(), subject)),
    }
}

pub(super) fn match_compiler_header<'a, S: AsRef<str>>(
    lines: &[S],
    line: &'a str,
    next_idx: usize,
) -> Option<CompilerHeaderMatch<'a>> {
    if line.contains("error")
        && let Some(cap) = CODED.captures(line)
    {
        let code = cap
            .get(1)
            .or_else(|| cap.get(2))
            .expect("diagnostic code capture")
            .as_str();
        let message = cap.get(3).map_or("", |m| m.as_str());
        Some(CompilerHeaderMatch {
            code: Some(code),
            message,
            is_ts: code.starts_with("TS"),
            is_rustc_error_arrow: false,
            missing_key: missing_key(code, message),
        })
    } else if line.contains(".go:")
        && let Some(cap) = GO.captures(line)
    {
        let message = cap.get(1).map_or("", |m| m.as_str());
        Some(CompilerHeaderMatch {
            code: None,
            message,
            is_ts: false,
            is_rustc_error_arrow: false,
            missing_key: missing_key("Go", message),
        })
    } else if line.contains("error:")
        && let Some(cap) = GCC.captures(line)
    {
        let message = cap.get(1).map_or("", |m| m.as_str());
        Some(CompilerHeaderMatch {
            code: None,
            message,
            is_ts: false,
            is_rustc_error_arrow: false,
            missing_key: missing_key("GCC", message),
        })
    } else if let Some(msg) = line.strip_prefix("error:")
        && lines[next_idx..]
            .iter()
            .map(|s| s.as_ref().trim_start())
            .find(|s| !s.is_empty())
            .is_some_and(|s| s.starts_with("-->"))
    {
        let message = msg.trim();
        Some(CompilerHeaderMatch {
            code: None,
            message,
            is_ts: false,
            is_rustc_error_arrow: true,
            missing_key: missing_key("Rust", message),
        })
    } else if (line.starts_with("test ") && line.ends_with(" ... FAILED"))
        || (line.starts_with("thread '") && line.contains(" panicked at "))
    {
        Some(CompilerHeaderMatch {
            code: None,
            message: "",
            is_ts: false,
            is_rustc_error_arrow: false,
            missing_key: None,
        })
    } else {
        None
    }
}

pub(super) struct CompilerConsumeCtx {
    pub(super) block_indent: usize,
    pub(super) is_panic: bool,
    pub(super) expect_panic_payload: bool,
    pub(super) is_ts: bool,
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
        || is_dedup_summary_line(trimmed)
        || super::is_runner_boundary_header(trimmed)
        || match_compiler_header(lines, trimmed, next_idx).is_some()
        || compiler_detail(raw)
}

pub(super) fn consume_compiler_details<S: AsRef<str>>(
    lines: &[S],
    mut i: usize,
    ctx: CompilerConsumeCtx,
) -> usize {
    let mut next = i;
    if ctx.is_panic && ctx.expect_panic_payload {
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
        let trimmed = detail.trim();
        next += 1;
        if trimmed.is_empty() {
            if ctx.is_ts {
                break;
            }
            continue;
        }
        if is_dedup_summary_line(trimmed) {
            break;
        }
        if compiler_detail(detail) || (ctx.is_panic && is_rust_assertion_line(detail)) {
            i = next;
            continue;
        }
        if ctx.is_ts {
            let indent = detail.len() - detail.trim_start().len();
            if indent > ctx.block_indent
                && !is_coded_compiler_line(trimmed)
                && !super::is_runner_boundary_header(trimmed)
                && match_compiler_header(lines, trimmed, next).is_none()
            {
                i = next;
                continue;
            }
        }
        break;
    }
    i
}

pub(super) fn collect_rust_panic_diff_lines(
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
    } else if let Some(offset) = lines[start..end].iter().position(|line| {
        let trimmed = line.trim();
        trimmed.contains("expected ") && trimmed.contains("found ")
    }) {
        let idx = start + offset;
        if !existing.contains(&idx) {
            out.push(idx);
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
