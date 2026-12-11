//! Terminal output normalization, failure-line classification, and green build/pass folding.

use agyrs_core::budget::{slice_safe_chars, slice_utf8_bytes_tail};
use regex::{Captures, Regex, bytes::Regex as BytesRegex};
use std::borrow::Cow;
use std::collections::VecDeque;
use std::sync::OnceLock;

const MIN_FOLD_RUN_LINES: usize = 4;
pub const PROTECTED_TAIL_LINES: usize = 15;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureLineSignal {
    RootCause,
    Error,
    None,
}

use agyrs_core::terminal_norm::for_each_normalized_line;
pub use agyrs_core::terminal_norm::normalize_terminal_output;

macro_rules! static_re {
    ($pat:expr) => {{
        static RE: OnceLock<Regex> = OnceLock::new();
        RE.get_or_init(|| Regex::new($pat).expect("valid regex"))
    }};
}

macro_rules! static_bytes_re {
    ($pat:expr) => {{
        static RE: OnceLock<BytesRegex> = OnceLock::new();
        RE.get_or_init(|| BytesRegex::new($pat).expect("valid bytes regex"))
    }};
}

fn char_count_fast(s: &str) -> usize {
    if s.is_ascii() {
        s.len()
    } else {
        s.chars().count()
    }
}

fn contains_ascii_no_word(line: &str) -> bool {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i + 2 < bytes.len() {
        if bytes[i].eq_ignore_ascii_case(&b'n')
            && bytes[i + 1].eq_ignore_ascii_case(&b'o')
            && bytes[i + 2].is_ascii_whitespace()
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'_')
        {
            return true;
        }
        i += 1;
    }
    false
}

fn strip_matches<'a>(
    re: &Regex,
    text: &'a str,
    pred: impl Fn(usize, usize, &str) -> bool,
) -> Cow<'a, str> {
    re.replace_all(text, |caps: &Captures<'_>| match caps.get(0) {
        Some(m) if pred(m.start(), m.end(), m.as_str()) => " ",
        Some(m) => &text[m.start()..m.end()],
        None => "",
    })
}

pub(crate) fn strip_benign_zero_counts(line: &str) -> Cow<'_, str> {
    let has_zero = line.as_bytes().contains(&b'0');
    if !has_zero && !contains_ascii_no_word(line) {
        return Cow::Borrowed(line);
    }
    let zero_entity_re = static_re!(
        r"(?i)\b(?:worker|task|step|job|shard|rank|stage|attempt|node|process|test|check|thread|agent|container|pod|case|suite|phase|index|slot|cpu|gpu|core|port|channel|client|server|host|peer)(?:\s+#?|-)\s*$"
    );
    let after_leading =
        strip_matches(
            static_re!(r"(?i)\b(?:0|no)\s+(?:errors?|warnings?|fail(?:ed|ures?|ing)?)(?:\(s\))?"),
            line,
            |start, end, _| {
                line[end..].chars().next().is_none_or(|c| {
                    c.is_whitespace() || matches!(c, ',' | ';' | '.' | ')' | ']' | '|')
                }) && !zero_entity_re.is_match(slice_utf8_bytes_tail(&line[..start], 32))
            },
        );
    if !has_zero {
        return after_leading;
    }
    let second_re = static_re!(
        r"(?i)\b(?:errors|error\(s\)|warnings|warning\(s\)|failures|failure\(s\)|failed|failing)\s*(?:(?::|=)\s*0|\(\s*0\s*\))"
    );
    let pred = |s: &str, end: usize, matched: &str| {
        let rest = s[end..].trim_start();
        matched.ends_with(')')
            || rest.is_empty()
            || rest.starts_with([',', ';', ')', ']', '|'])
            || (rest.starts_with('.') && !rest[1..].starts_with(|c: char| c.is_ascii_digit()))
            || [
                "skipped", "warning", "error", "failure", "total", "ignored", "pending",
            ]
            .iter()
            .any(|kw| {
                rest.as_bytes()
                    .get(..kw.len())
                    .is_some_and(|head| head.eq_ignore_ascii_case(kw.as_bytes()))
            })
    };
    match after_leading {
        Cow::Borrowed(s) => strip_matches(second_re, s, |_, end, m| pred(s, end, m)),
        Cow::Owned(s) => match strip_matches(second_re, &s, |_, end, m| pred(&s, end, m)) {
            Cow::Borrowed(_) => Cow::Owned(s),
            Cow::Owned(out) => Cow::Owned(out),
        },
    }
}

pub(crate) fn is_root_cause_header_line(line: &str) -> bool {
    if line.is_ascii() {
        let re1 = static_bytes_re!(
            r"(?i-u)(?:^\s*(?:description|action):|caused by:|application failed to start|compilation error|^\s*thread '[^']*' panicked at)"
        );
        if re1.is_match(line.as_bytes()) {
            return true;
        }
        let trimmed = line.trim();
        let first = trimmed.as_bytes().first().copied().unwrap_or(0);
        return matches!(first, b'=' | b'E' | b'-' | b'F' | b'T' | b'A' | b'L')
            && static_bytes_re!(
                r"(?-u)^(?:={3,}[ \t]+(?:FAILURES|ERRORS)[ \t]+={3,}$|E\s{2,}(?:assert\b|(?:[A-Za-z_][\w.]*)?(?:Error|Exception)(?:Group)?\b)|---\s+FAIL:\s+\S|FAIL\t\S|(?:TRY\s+\d+\s+)?(?:FAIL|TIMEOUT|ABORT|EXECFAIL|LEAK)\s+\[[^\]]*\d[^\]]*\]\s+\S)"
            )
            .is_match(trimmed.as_bytes());
    }
    static_re!(
        r"(?i)(?:^\s*(?:description|action):|caused by:|application failed to start|⎯\s*failed tests|compilation error|^\s*thread '[^']*' panicked at)"
    )
    .is_match(line)
        || static_re!(
            r"^(?:={3,}[ \t]+(?:FAILURES|ERRORS)[ \t]+={3,}$|E\s{2,}(?:assert\b|(?:[A-Za-z_][\w.]*)?(?:Error|Exception)(?:Group)?\b)|---\s+FAIL:\s+\S|FAIL\t\S|(?:TRY\s+\d+\s+)?(?:FAIL|TIMEOUT|ABORT|EXECFAIL|LEAK)\s+\[[^\]]*\d[^\]]*\]\s+\S)"
        )
        .is_match(line.trim())
}

fn has_error_path_hint(bytes: &[u8]) -> bool {
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b':' | b'(' => {
                if bytes.get(i + 1).is_some_and(u8::is_ascii_digit) {
                    return true;
                }
            }
            b'"' => return true,
            _ => {}
        }
        i += 1;
    }
    false
}

pub(crate) fn is_error_path_line(raw_line: &str) -> bool {
    let bytes = raw_line.as_bytes();
    if !has_error_path_hint(bytes) {
        return false;
    }
    if raw_line.is_ascii() {
        return static_bytes_re!(
            r#"(?-u)(?:(?:-->|:::)\s+(?:[A-Za-z]:[\\/])?[^\r\n:]+:\d+:\d+|File\s+"[^"]+",\s+line\s+\d+|(?:^|[\s(\[])(?:file:///)?(?:[A-Za-z]:[\\/])?[^\s()\[\]:"<>|]+\.(?:rs|ts|tsx|js|jsx|mjs|cjs|py|go|java|kt|c|cc|cpp|h|hpp|cs|rb|php|swift|dart|vue|svelte|astro|json|toml|yaml|yml):\d+(?::\d+)?(?::|\s|\)|\]|$)|(?:[\(\[])(?:file:///)?(?:[A-Za-z]:[\\/])[^\r\n()\[\]:"<>|]+\.(?:rs|ts|tsx|js|jsx|mjs|cjs|py|go|java|kt|c|cc|cpp|h|hpp|cs|rb|php|swift|dart|vue|svelte|astro|json|toml|yaml|yml):\d+(?::\d+)?(?:[\)\]])|(?:^|\s)(?:[A-Za-z]:[\\/])?[^\s()\[\]:"<>|]+\.(?:ts|tsx|js|jsx|cs)\(\d+,\d+\):)"#
        )
        .is_match(bytes);
    }
    static_re!(
        r#"(?:(?:-->|:::)\s+(?:[A-Za-z]:[\\/])?[^\r\n:]+:\d+:\d+|File\s+"[^"]+",\s+line\s+\d+|(?:^|[\s(\[])(?:file:///)?(?:[A-Za-z]:[\\/])?[^\s()\[\]:"<>|]+\.(?:rs|ts|tsx|js|jsx|mjs|cjs|py|go|java|kt|c|cc|cpp|h|hpp|cs|rb|php|swift|dart|vue|svelte|astro|json|toml|yaml|yml):\d+(?::\d+)?(?::|\s|\)|\]|$)|(?:[\(\[])(?:file:///)?(?:[A-Za-z]:[\\/])[^\r\n()\[\]:"<>|]+\.(?:rs|ts|tsx|js|jsx|mjs|cjs|py|go|java|kt|c|cc|cpp|h|hpp|cs|rb|php|swift|dart|vue|svelte|astro|json|toml|yaml|yml):\d+(?::\d+)?(?:[\)\]])|(?:^|\s)(?:[A-Za-z]:[\\/])?[^\s()\[\]:"<>|]+\.(?:ts|tsx|js|jsx|cs)\(\d+,\d+\):)"#
    )
    .is_match(raw_line)
}

fn has_compiler_error_keyword(line: &str) -> bool {
    static_re!(
        r"(?i)(?:\berr!|\b(?:errors?|fatal|panic(?:ked)?|exception|traceback)\b|compilation error|caused by:)"
    )
    .is_match(line)
}

fn matches_warning_header_shape(trimmed: &str) -> bool {
    static_re!(
        r"(?i)^(?:warning(?:\[[^\]]+\])?:|.+?\S:\d+(?::\d+)?:\s*warning(?::|\[[^\]]+\]:|\s|$)|.+?\S\(\d+(?:,\d+)?\):\s*warning(?::|\[[^\]]+\]:|\s|$))"
    )
    .is_match(trimmed)
}

pub(crate) fn is_compiler_warning_header(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty()
        || !trimmed
            .as_bytes()
            .windows(7)
            .any(|w| w.eq_ignore_ascii_case(b"warning"))
        || has_compiler_error_keyword(trimmed)
    {
        return false;
    }
    matches_warning_header_shape(trimmed)
        || strip_monorepo_prefix(trimmed)
            .is_some_and(|(_, inner)| matches_warning_header_shape(inner))
}

fn matches_explicit_error_shape(trimmed: &str) -> bool {
    static_re!(
        r#"(?i)^(?:(?:fatal\s+)?error(?:\[[^\]]+\])?:|\[error\]|FAIL\b|.+?\S:\d+(?::\d+)?(?:\s*-\s*|\s*:\s*)(?:fatal\s+)?error(?::|\[[^\]]+\]:|\s|$)|.+?\S\(\d+(?:,\d+)?\):\s*(?:fatal\s+)?error(?::|\[[^\]]+\]:|\s|$)|.+\.go:\d+(?::\d+)?:\s+\S|File\s+"[^"]+",\s+line\s+\d+|(?:[A-Za-z_][A-Za-z0-9_$.]*Error(?:\b|:)|AssertionError\b|Matcher error:|Cannot find module\b|Failed to resolve import\b))"#
    )
    .is_match(trimmed)
}

fn is_explicit_compiler_error_start(trimmed: &str) -> bool {
    matches_explicit_error_shape(trimmed)
        || strip_monorepo_prefix(trimmed)
            .is_some_and(|(_, inner)| matches_explicit_error_shape(inner))
}

fn is_warning_continuation_line(raw_line: &str) -> bool {
    let trimmed = raw_line.trim_start();
    if trimmed.is_empty()
        || is_root_cause_header_line(trimmed)
        || is_compiler_warning_header(trimmed)
        || is_explicit_compiler_error_start(trimmed)
    {
        return false;
    }
    let is_structured_frame = trimmed.starts_with("-->")
        || trimmed.starts_with(":::")
        || trimmed.starts_with('|')
        || trimmed.starts_with('=')
        || trimmed.starts_with("note:")
        || trimmed.starts_with("help:")
        || trimmed.starts_with('^')
        || trimmed.starts_with('~')
        || trimmed
            .trim_start_matches(|c: char| c.is_ascii_digit())
            .trim_start()
            .starts_with('|');
    is_structured_frame
        || (raw_line.starts_with(char::is_whitespace)
            && !crate::root_cause::is_js_test_error_line(trimmed)
            && !crate::root_cause::is_pytest_error_line(trimmed))
}

pub(crate) fn mark_warning_section_lines(lines: &[String]) -> Vec<bool> {
    let mut marks = vec![false; lines.len()];
    let mut in_warning = false;
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || is_root_cause_header_line(trimmed) {
            in_warning = false;
            continue;
        }
        if is_compiler_warning_header(trimmed) {
            in_warning = true;
            continue;
        }
        if in_warning {
            if is_warning_continuation_line(line) {
                marks[idx] = true;
            } else {
                in_warning = false;
            }
        }
    }
    marks
}

fn is_error_line_cleaned(raw_line: &str, cleaned: &str) -> bool {
    if cleaned.is_ascii() {
        if static_bytes_re!(
            r"(?i-u)(?:\berr!|\b(?:errors?|fail(?:ed|ing|ure|ures)?|exception|traceback|panic(?:ked)?|fatal|assertion|syntaxerror|typeerror|referenceerror|zoderror|validationerror|ts\d{4}|e\d{4}|cannot find|not found|unexpected|undefined)\b|^\s*not ok\b|caused by:|application failed to start|compilation error|<<<\s*(?:failure|error))"
        )
        .is_match(cleaned.as_bytes())
        {
            return true;
        }
    } else if static_re!(
        r"(?i)(?:\berr!|\b(?:errors?|fail(?:ed|ing|ure|ures)?|exception|traceback|panic(?:ked)?|fatal|assertion|syntaxerror|typeerror|referenceerror|zoderror|validationerror|ts\d{4}|e\d{4}|cannot find|not found|unexpected|undefined)\b|^\s*(?:not ok\b|[✖✕✘✗×]\s+\S)|caused by:|application failed to start|compilation error|<<<\s*(?:failure|error)|找不到符号|符号:|位置:)"
    )
    .is_match(cleaned)
    {
        return true;
    }
    if !raw_line.is_ascii()
        && raw_line.trim().strip_prefix("● ").is_some_and(|rest| {
            !rest.is_empty()
                && rest != "Console"
                && !["(SSG)", "(Static)", "(Dynamic)", "(ISR)"]
                    .iter()
                    .any(|p| rest.starts_with(p))
        })
    {
        return true;
    }
    if is_compiler_warning_header(cleaned) {
        return false;
    }
    is_error_path_line(raw_line)
}

fn is_error_line(line: &str) -> bool {
    let cleaned = strip_benign_zero_counts(line);
    is_error_line_cleaned(line, cleaned.as_ref())
}

fn has_fold_danger_token(line: &str) -> bool {
    let cleaned = strip_benign_zero_counts(line);
    if is_error_line_cleaned(line, cleaned.as_ref()) {
        return true;
    }
    if cleaned.is_ascii() {
        static_bytes_re!(
            r"(?i-u)(?:\b(?:warns?|warnings?|exceptions|tracebacks|panics|fatals|assertions|killed|sigkill|sigsegv|sigabrt|oom|out of memory|timed out|timeout|refused|denied|permission|unhandled|mismatched|mismatch)\b|\bexit\s+(?:status|code)\s+[1-9]\d*\b)"
        )
        .is_match(cleaned.as_bytes())
    } else {
        static_re!(
            r"(?i)(?:\b(?:warns?|warnings?|exceptions|tracebacks|panics|fatals|assertions|killed|sigkill|sigsegv|sigabrt|oom|out of memory|timed out|timeout|refused|denied|permission|unhandled|mismatched|mismatch)\b|\bexit\s+(?:status|code)\s+[1-9]\d*\b|[✖✕✘✗×]\s+|错误|失败|异常|警告)"
        )
        .is_match(cleaned.as_ref())
    }
}

/// Zero-false-negative single-pass ASCII word-stem prefilter covering every token in
/// `is_root_cause_header_line`, `is_error_line_cleaned`, and `has_fold_danger_token`.
fn ascii_might_have_fold_blocker(bytes: &[u8]) -> bool {
    let len = bytes.len();
    let mut in_word = false;
    let mut i = 0usize;
    while i < len {
        let b = bytes[i];
        let is_word = b.is_ascii_alphanumeric() || b == b'_';
        if !is_word {
            in_word = false;
            match b {
                b':' => {
                    if bytes
                        .get(i + 1)
                        .is_some_and(|n| n.is_ascii_digit() || n.is_ascii_whitespace())
                    {
                        return true;
                    }
                }
                b'(' => {
                    if bytes.get(i + 1).is_some_and(u8::is_ascii_digit) {
                        return true;
                    }
                }
                b'"' => return true,
                b'<' if bytes.get(i + 1) == Some(&b'<') && bytes.get(i + 2) == Some(&b'<') => {
                    return true;
                }
                b'=' if bytes.get(i + 1) == Some(&b'=') && bytes.get(i + 2) == Some(&b'=') => {
                    return true;
                }
                _ => {}
            }
            i += 1;
            continue;
        }
        if !in_word {
            in_word = true;
            let b0 = b.to_ascii_lowercase();
            let b1 = bytes.get(i + 1).map_or(0, u8::to_ascii_lowercase);
            let b2 = bytes.get(i + 2).map_or(0, u8::to_ascii_lowercase);
            let hit = match [b0, b1, b2] {
                [b'e', b'r', b'r']
                | [b'f', b'a', b'i' | b't']
                | [b'w', b'a', b'r']
                | [b'p', b'a', b'n']
                | [b'e', b'x', b'c' | b'i' | b'e']
                | [b't', b'r', b'a']
                | [b'a', b's', b's']
                | [b'a', b'b', b'o']
                | [b'l', b'e', b'a']
                | [b's', b'y', b'n']
                | [b't', b'y', b'p']
                | [b'r', b'e', b'f']
                | [b'z', b'o', b'd']
                | [b'v', b'a', b'l']
                | [b'c', b'a', b'n' | b'u']
                | [b'n', b'o', b't']
                | [b'u', b'n', b'e' | b'd' | b'h']
                | [b'k', b'i', b'l']
                | [b's', b'i', b'g']
                | [b'o', b'o', b'm']
                | [b'o', b'u', b't']
                | [b't', b'i', b'm']
                | [b'd', b'e', b'n' | b's']
                | [b'p', b'e', b'r']
                | [b'm', b'i', b's']
                | [b'a', b'c', b't']
                | [b'a', b'p', b'p']
                | [b't', b'h', b'r'] => true,
                [b't', b's', d] if d.is_ascii_digit() => true,
                [b'e', d, _] if d.is_ascii_digit() => true,
                [b'e', w0, w1]
                    if b == b'E' && w0.is_ascii_whitespace() && w1.is_ascii_whitespace() =>
                {
                    true
                }
                [b'c', b'o', b'm'] => bytes
                    .get(i..i + 11)
                    .is_some_and(|w| w.eq_ignore_ascii_case(b"compilation")),
                _ => false,
            };
            if hit {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// Fast single-pass ASCII pre-screen for green-line folding: every benign zero-count pattern
/// contains `error`/`warn`/`fail`, so a non-match guarantees `!is_root_cause && !has_fold_danger`.
fn has_any_fold_blocker(trimmed: &str) -> bool {
    if !trimmed.is_ascii() {
        return is_root_cause_header_line(trimmed) || has_fold_danger_token(trimmed);
    }
    if !ascii_might_have_fold_blocker(trimmed.as_bytes()) {
        return false;
    }
    is_root_cause_header_line(trimmed) || has_fold_danger_token(trimmed)
}

pub fn is_failure_noise_line(line: &str) -> bool {
    let first = line.as_bytes().first().copied().unwrap_or(0);
    if matches!(first, b'[' | b'(')
        && static_re!(
            r"(?i)^(?:\[ERROR\]\s*(?:To see the full stack trace|Re-run Maven using the -X|For more information about the errors|\[Help \d+\]|->\s*\[Help \d+\])|\(node:\d+\)\s*ExperimentalWarning:|\(Use `node --trace-warnings)"
        )
        .is_match(line)
    {
        return true;
    }
    if line.trim_start().as_bytes().first() != Some(&b'{') {
        return false;
    }
    static_re!(
        r#"(?i)^\s*\{(?:"level"\s*:\s*(?:10|20|30)\b|[^}]*"level"\s*:\s*"(?:trace|debug|info)")"#
    )
    .is_match(line)
        && !static_re!(r#"(?i)"statusCode"\s*:\s*5\d\d|\b(?:error|exception|failed|fatal)\b"#)
            .is_match(strip_benign_zero_counts(line).as_ref())
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CargoTestResult {
    pub passed: u64,
    pub failed: u64,
    pub ignored: u64,
    pub measured: u64,
    pub filtered: u64,
}

pub fn parse_cargo_test_result_line(line: &str) -> Option<CargoTestResult> {
    let trimmed = line.trim();
    if !trimmed.starts_with("test result:") {
        return None;
    }
    let caps = static_re!(
        r"^test result:\s+ok\.\s+(\d+)\s+passed;\s+(\d+)\s+failed(?:;\s+(\d+)\s+ignored)?(?:;\s+(\d+)\s+measured)?(?:;\s+(\d+)\s+filtered out)?"
    )
    .captures(trimmed)?;
    let parse_u64 = |idx: usize| caps.get(idx)?.as_str().parse::<u64>().ok();
    Some(CargoTestResult {
        passed: parse_u64(1)?,
        failed: parse_u64(2)?,
        ignored: parse_u64(3).unwrap_or(0),
        measured: parse_u64(4).unwrap_or(0),
        filtered: parse_u64(5).unwrap_or(0),
    })
}

fn parse_go_test_summary_count(trimmed: &str) -> Option<u64> {
    if trimmed == "testing: warning: no tests to run" {
        return Some(0);
    }
    if let Some(rest) = trimmed
        .strip_prefix('?')
        .and_then(|r| r.trim_start_matches(' ').strip_prefix('\t'))
        && rest.ends_with("[no test files]")
    {
        return Some(0);
    }
    let rest = trimmed
        .strip_prefix("ok")
        .and_then(|r| r.trim_start_matches(' ').strip_prefix('\t'))?;
    if rest.contains("[no tests to run]") {
        return Some(0);
    }
    let (pkg, tail) = rest.split_once('\t')?;
    let tail = tail.trim();
    (!pkg.trim().is_empty()
        && (tail.starts_with(|c: char| c.is_ascii_digit()) || tail.starts_with("(cached)")))
    .then_some(1)
}

/// Explicit runner totals supplement cargo's per-target result lines in mixed logs.
pub(crate) fn other_runner_test_count(line: &str) -> Option<u64> {
    let trimmed = line.trim();
    if let Some(count) = parse_go_test_summary_count(trimmed) {
        return Some(count);
    }
    if let Some(count) = trimmed
        .strip_prefix("# tests ")
        .or_else(|| trimmed.strip_prefix("ℹ tests "))
    {
        return count.parse().ok();
    }
    if trimmed.starts_with("Summary ")
        && let Some(caps) =
            static_re!(r"^Summary\s+\[[^\]]+\]\s+(\d+)\s+tests?\s+run\b").captures(trimmed)
    {
        return caps[1].parse().ok();
    }
    if let Some(rest) = trimmed.strip_prefix("collected ") {
        let (count, rest) = rest.split_once(' ')?;
        if matches!(rest.split_whitespace().next(), Some("item" | "items")) {
            return count.parse().ok();
        }
    }
    // Quiet pytest runs omit the collection line and report only a result summary.
    let summary = trimmed.trim_matches('=').trim();
    if !summary.starts_with(|ch: char| ch.is_ascii_digit()) {
        return None;
    }
    let captures = static_re!(r"^([1-9][0-9]*) passed(?:,| in |$)").captures(summary)?;
    captures[1].parse().ok()
}
fn has_ws_then_non_ws(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_whitespace() && chars.any(|c| !c.is_whitespace())
}

fn is_test_pass_item_line(trimmed: &str) -> bool {
    if let Some(rest) = trimmed
        .strip_prefix("✓ ")
        .or_else(|| trimmed.strip_prefix("✔ "))
    {
        let r = rest.trim_start();
        let lower = r.to_ascii_lowercase();
        if !r.is_empty()
            && !lower.starts_with("built ")
            && !lower.starts_with("done ")
            && !lower.contains("modules transformed")
        {
            return true;
        }
    }
    let first = trimmed.as_bytes().first().copied().unwrap_or(0);
    let first_token = trimmed
        .split_once(|c: char| c.is_whitespace())
        .map_or(trimmed, |(tok, _)| tok);
    let maybe_item = matches!(first, b'-' | b'o' | b't' | b'P')
        || trimmed.ends_with("ok")
        || first_token.contains(".py");
    if !maybe_item {
        return false;
    }
    static_re!(
        r"^(?:---\s+PASS:\s+\S|ok\s+\d+\s+-\s+\S|test\s+\S+\s+\.\.\.\s+ok\b|PASS\s+\S+\.(?:[cm]?[jt]sx?|py|go|rs|rb|java|kt|cs|php|vue|svelte)\b|PASS[ \t]+\[[ \t]{0,8}\d+(?:\.\d+)?(?:ms|s|m)\][ \t]+\S|(?:[A-Za-z]:[\\/])?[^\s:]+\.py::[^\s\[\]]+(?:\[(?:[^\[\]\r\n]|\[[^\[\]\r\n]*\])+\])?[ \t]+PASSED(?:[ \t]+\[[ \t]*\d+%\])?$|(?:[A-Za-z]:[\\/])?[^\s:]+\.py[ \t]+\.+(?:[ \t]+\[[ \t]*\d+%\])?$|[A-Za-z_]\w*[ \t]+\([A-Za-z_][\w.<>]*\)[ \t]+\.\.\.[ \t]+ok$)"
    )
    .is_match(trimmed)
}

/// Progress lines shared between non-summary filtering and green build-phase folding.
fn is_shared_build_progress_line(trimmed: &str) -> bool {
    let bytes = trimmed.as_bytes();
    let Some(&first) = bytes.first() else {
        return false;
    };
    match first {
        b'C' => trimmed
            .strip_prefix("Compiling")
            .or_else(|| trimmed.strip_prefix("Checking"))
            .is_some_and(has_ws_then_non_ws),
        b'D' => trimmed
            .strip_prefix("Downloading")
            .or_else(|| trimmed.strip_prefix("Downloaded"))
            .or_else(|| trimmed.strip_prefix("Documenting"))
            .is_some_and(has_ws_then_non_ws),
        b'U' => trimmed
            .strip_prefix("Updating")
            .is_some_and(has_ws_then_non_ws),
        b'F' => trimmed
            .strip_prefix("Fresh")
            .is_some_and(has_ws_then_non_ws),
        b'L' => trimmed
            .strip_prefix("Locking")
            .is_some_and(has_ws_then_non_ws),
        b'P' => trimmed
            .strip_prefix("Packaging")
            .is_some_and(has_ws_then_non_ws),
        b'=' => {
            if let Some(rest) = trimmed.strip_prefix("===") {
                let mut chars = rest.chars();
                if chars.next().is_some_and(char::is_whitespace) {
                    let after_ws = rest.trim_start();
                    return after_ws
                        .strip_prefix("RUN")
                        .or_else(|| after_ws.strip_prefix("PAUSE"))
                        .or_else(|| after_ws.strip_prefix("CONT"))
                        .is_some_and(has_ws_then_non_ws);
                }
            }
            false
        }
        b'r' | b'R' => {
            bytes.len() >= 14
                && bytes[..7].eq_ignore_ascii_case(b"running")
                && static_bytes_re!(r"(?i-u)^running\s+\d+\s+tests?$").is_match(bytes)
        }
        _ => false,
    }
}

fn is_non_summary_progress_or_item_line(trimmed: &str) -> bool {
    is_shared_build_progress_line(trimmed)
        || is_test_pass_item_line(trimmed)
        || (matches!(
            trimmed.as_bytes().first().copied().unwrap_or(0),
            b'd' | b'D' | b'R' | b't'
        ) && static_re!(
            r"^(?:(?i:doc-tests)(?:\s|$)|Running\s+\S|test\s+\S+\s+\.\.\.\s+ignored\b)"
        )
        .is_match(trimmed))
}

fn has_colon_then_ws(bytes: &[u8]) -> bool {
    let mut i = 0usize;
    while i + 1 < bytes.len() {
        if bytes[i] == b':' && bytes[i + 1].is_ascii_whitespace() {
            return true;
        }
        i += 1;
    }
    false
}

fn strip_monorepo_prefix(trimmed: &str) -> Option<(&str, &str)> {
    if !has_colon_then_ws(trimmed.as_bytes()) {
        return None;
    }
    let m = static_re!(r"^(?:@[\w.-]+/)?[\w./-]+(?::[A-Za-z][\w.-]*|\s+[A-Za-z][\w.-]*):\s+")
        .find(trimmed)?;
    let inner = trimmed[m.end()..].trim();
    (!inner.is_empty()).then_some((m.as_str(), inner))
}

pub(crate) fn is_unambiguous_test_pass_line(trimmed: &str) -> bool {
    !trimmed.is_empty()
        && (trimmed.is_ascii() || !trimmed.contains(['✖', '✕', '✘', '✗', '×']))
        && (is_test_pass_item_line(trimmed)
            || trimmed
                .strip_prefix("ok")
                .and_then(|rest| rest.trim_start_matches(' ').strip_prefix('\t'))
                .is_some_and(|rest| {
                    rest.chars().next().is_some_and(|c| !c.is_whitespace())
                        && !rest.contains("[no tests to run]")
                }))
}

fn is_green_phase_line(trimmed: &str) -> bool {
    if is_shared_build_progress_line(trimmed) {
        return true;
    }
    let first = trimmed.as_bytes().first().copied().unwrap_or(0);
    let maybe_green = matches!(
        first,
        b'F' | b'R'
            | b'D'
            | b't'
            | b'T'
            | b'g'
            | b'P'
            | b'p'
            | b'v'
            | b'V'
            | b'r'
            | b'e'
            | b'E'
            | b'w'
            | b'W'
            | b'b'
            | b'B'
            | b'm'
            | b'M'
            | b'>'
            | b'['
            | 0xE2
    );
    if !maybe_green {
        return false;
    }
    static_re!(
        r"^(?:Finished\s+\S|Running\s+(?:unittests|tests/|benches/)\S*|Doc-tests\s+\S|test result:\s+ok\.|go:\s+downloading\s+\S|PASS\s+\S|[✓✔]\s+\S|(?i:(?:vite|rollup|esbuild|webpack|rspack|parcel|tsup|rolldown)\s+v?\d)|(?i:(?:transforming|rendering chunks|bundling|minifying))|>\s+(?:@[\w.-]+/)?[\w.-]+@|(?i:\[INFO\]\s*(?:Building|Compiling|Downloading|Downloaded|Tests run:\s*\d+,\s*Failures:\s*0,\s*Errors:\s*0|BUILD SUCCESS)))"
    )
    .is_match(trimmed)
}

const MAX_SUMMARY_LINE_CHARS: usize = 600;

fn looks_like_json_payload(trimmed: &str) -> bool {
    match trimmed.as_bytes().first() {
        Some(b'{') => trimmed[1..].trim_start().starts_with('"'),
        Some(b'[') => trimmed[1..].trim_start().starts_with(['{', '"']),
        _ => false,
    }
}

pub fn is_summary_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty()
        || char_count_fast(trimmed) > MAX_SUMMARY_LINE_CHARS
        || looks_like_json_payload(trimmed)
        || is_non_summary_progress_or_item_line(trimmed)
        || strip_monorepo_prefix(trimmed)
            .is_some_and(|(_, inner)| is_non_summary_progress_or_item_line(inner))
    {
        return false;
    }
    if trimmed.is_ascii() {
        static_bytes_re!(
            r"(?i-u)(?:\b(?:passed|passing|tests?|specs?|suites?|ok|warnings?|errors?|built in|compiled|done in|finished|build success(?:ful)?)\b|^(?:duration|time:?)\s+\d)"
        )
        .is_match(trimmed.as_bytes())
    } else {
        static_re!(
            r"(?i)(?:\b(?:passed|passing|tests?|specs?|suites?|ok|warnings?|errors?|built in|compiled|done in|finished|build success(?:ful)?)\b|^(?:duration|time:?)\s+\d|^ℹ\s+(?:pass|fail|cancelled|skipped|todo|duration_ms)\s+\d)"
        )
        .is_match(trimmed)
    }
}

/// High-signal test-runner aggregate summary lines preserved across diagnostic packing stages.
pub(crate) fn is_test_runner_summary_line(line: &str) -> bool {
    let trimmed = line.trim();
    (trimmed.starts_with("Summary [") && trimmed.contains(" run:"))
        || trimmed.starts_with("test result:")
        || trimmed.starts_with("Test Files ")
        || trimmed.starts_with("Test Suites:")
        || trimmed.starts_with("Tests ")
        || trimmed.starts_with("Tests:")
        || trimmed.starts_with("ℹ fail ")
        || trimmed.starts_with("ℹ tests ")
        || trimmed.starts_with("# fail ")
        || trimmed.starts_with("# tests ")
        || (trimmed.starts_with("===") && trimmed.ends_with("===") && trimmed.contains(" failed"))
        || static_re!(r"^\d+\s+failed\b").is_match(trimmed)
}

fn is_green_build_or_pass_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    if is_unambiguous_test_pass_line(trimmed) {
        return true;
    }
    let mono_inner = strip_monorepo_prefix(trimmed).map(|(_, inner)| inner);
    if mono_inner.is_some_and(is_unambiguous_test_pass_line) {
        return true;
    }
    let direct_green = is_green_phase_line(trimmed);
    let mono_green = !direct_green
        && mono_inner.is_some_and(|inner| inner == "Done" || is_green_phase_line(inner));
    if !direct_green && !mono_green {
        return false;
    }
    if has_any_fold_blocker(trimmed) {
        return false;
    }
    direct_green || mono_inner.is_some_and(|inner| !is_root_cause_header_line(inner))
}

pub fn classify_failure_line(line: &str) -> FailureLineSignal {
    let trimmed = line.trim();
    if is_unambiguous_test_pass_line(trimmed) {
        return FailureLineSignal::None;
    }
    let mono = strip_monorepo_prefix(trimmed);
    if mono.is_some_and(|(_, inner)| is_unambiguous_test_pass_line(inner)) {
        return FailureLineSignal::None;
    }
    let colon_inner = mono
        .filter(|(pref, _)| !pref.trim_end().contains(char::is_whitespace))
        .map(|(_, inner)| inner);
    if is_root_cause_header_line(line) || colon_inner.is_some_and(is_root_cause_header_line) {
        FailureLineSignal::RootCause
    } else if is_error_line(line) || colon_inner.is_some_and(is_error_line) {
        FailureLineSignal::Error
    } else {
        FailureLineSignal::None
    }
}

fn format_last_collapsed_preview(line: &str) -> String {
    let trimmed = line.trim();
    if trimmed.chars().count() <= 120 {
        trimmed.to_string()
    } else {
        format!("{}...", slice_safe_chars(trimmed, 117))
    }
}

/// Guaranteed upper bound on the char length of a `... (collapsed N build/pass lines; last: ...)`
/// placeholder (`41 + 20 + 120 = 181`), allowing streaming folding to drop buffered lines early.
const MAX_COLLAPSE_PLACEHOLDER_CHARS: usize = 220;

struct StreamGreenFolder {
    out: Vec<String>,
    tail_window: VecDeque<String>,
    in_run: bool,
    run_len: usize,
    green_count: usize,
    orig_chars: usize,
    last_green: String,
    saved_run: Option<Vec<String>>,
    pending_blanks: Vec<String>,
    pending_blank_chars: usize,
}

impl StreamGreenFolder {
    fn new() -> Self {
        Self {
            out: Vec::new(),
            tail_window: VecDeque::with_capacity(PROTECTED_TAIL_LINES),
            in_run: false,
            run_len: 0,
            green_count: 0,
            orig_chars: 0,
            last_green: String::new(),
            saved_run: None,
            pending_blanks: Vec::new(),
            pending_blank_chars: 0,
        }
    }

    fn push_line(&mut self, line: &str) {
        if self.tail_window.len() < PROTECTED_TAIL_LINES {
            self.tail_window.push_back(line.to_owned());
            return;
        }
        if let Some(mut evicted) = self.tail_window.pop_front() {
            self.process_foldable(&evicted);
            evicted.clear();
            evicted.push_str(line);
            self.tail_window.push_back(evicted);
        }
    }

    fn process_foldable(&mut self, line: &str) {
        if !self.in_run {
            if is_green_build_or_pass_line(line) {
                self.in_run = true;
                self.run_len = 1;
                self.green_count = 1;
                self.orig_chars = char_count_fast(line);
                self.last_green.clear();
                self.last_green.push_str(line);
                self.saved_run = Some(vec![line.to_owned()]);
                self.pending_blanks.clear();
                self.pending_blank_chars = 0;
            } else {
                self.out.push(line.to_owned());
            }
            return;
        }

        if is_green_build_or_pass_line(line) {
            if !self.pending_blanks.is_empty() {
                let nb = self.pending_blanks.len();
                self.run_len += nb;
                self.orig_chars += self.pending_blank_chars + nb;
                if let Some(saved) = self.saved_run.as_mut() {
                    saved.append(&mut self.pending_blanks);
                } else {
                    self.pending_blanks.clear();
                }
                self.pending_blank_chars = 0;
            }
            self.run_len += 1;
            self.green_count += 1;
            if self.orig_chars <= MAX_COLLAPSE_PLACEHOLDER_CHARS {
                self.orig_chars += 1 + char_count_fast(line);
            }
            self.last_green.clear();
            self.last_green.push_str(line);
            if self.green_count >= MIN_FOLD_RUN_LINES
                && self.orig_chars > MAX_COLLAPSE_PLACEHOLDER_CHARS
            {
                self.saved_run = None;
            } else if let Some(saved) = self.saved_run.as_mut() {
                saved.push(line.to_owned());
            }
        } else if line.trim().is_empty() {
            if self.orig_chars <= MAX_COLLAPSE_PLACEHOLDER_CHARS {
                self.pending_blank_chars += char_count_fast(line);
            }
            self.pending_blanks.push(line.to_owned());
        } else {
            self.flush_run();
            self.out.push(line.to_owned());
        }
    }

    fn flush_run(&mut self) {
        if !self.in_run {
            return;
        }
        self.in_run = false;
        if self.green_count >= MIN_FOLD_RUN_LINES {
            let placeholder = format!(
                "... (collapsed {} build/pass lines; last: {})",
                self.run_len,
                format_last_collapsed_preview(&self.last_green)
            );
            if placeholder.chars().count() < self.orig_chars {
                self.out.push(placeholder);
                self.saved_run = None;
            } else if let Some(mut saved) = self.saved_run.take() {
                self.out.append(&mut saved);
            }
        } else if let Some(mut saved) = self.saved_run.take() {
            self.out.append(&mut saved);
        }
        self.out.append(&mut self.pending_blanks);
        self.pending_blank_chars = 0;
    }

    fn finish(mut self) -> Vec<String> {
        self.flush_run();
        self.out.extend(self.tail_window);
        self.out
    }
}

/// Single-pass normalization, failure-noise filtering, and green build-phase folding for
/// failing command output without materializing intermediate multi-megabyte line vectors.
pub(crate) fn normalize_and_fold_failure_lines(stdout: &str, stderr: &str) -> Vec<String> {
    let mut folder = StreamGreenFolder::new();
    let mut had_any_line = false;
    let mut kept_non_noise = false;
    let mut feed_filtered = |line: &str| {
        had_any_line = true;
        if !is_failure_noise_line(line) {
            kept_non_noise = true;
            folder.push_line(line);
        }
    };
    for_each_normalized_line(stdout, &mut feed_filtered);
    for_each_normalized_line(stderr, &mut feed_filtered);

    if had_any_line && !kept_non_noise {
        let mut fallback = StreamGreenFolder::new();
        for_each_normalized_line(stdout, |line| fallback.push_line(line));
        for_each_normalized_line(stderr, |line| fallback.push_line(line));
        return fallback.finish();
    }
    folder.finish()
}

#[cfg(test)]
pub fn fold_green_build_phase_lines(lines: &[String]) -> Vec<String> {
    let foldable_end = lines.len().saturating_sub(PROTECTED_TAIL_LINES);
    if foldable_end < MIN_FOLD_RUN_LINES {
        return lines.to_vec();
    }
    let mut out = Vec::with_capacity(lines.len());
    let mut i = 0usize;
    while i < foldable_end {
        if !is_green_build_or_pass_line(&lines[i]) {
            out.push(lines[i].clone());
            i += 1;
            continue;
        }
        let start = i;
        let mut last_green = i;
        let mut green_count = 1usize;
        i += 1;
        while i < foldable_end {
            if is_green_build_or_pass_line(&lines[i]) {
                last_green = i;
                green_count += 1;
            } else if !lines[i].trim().is_empty() {
                break;
            }
            i += 1;
        }
        let run = &lines[start..=last_green];
        if green_count >= MIN_FOLD_RUN_LINES {
            let placeholder = format!(
                "... (collapsed {} build/pass lines; last: {})",
                run.len(),
                format_last_collapsed_preview(&lines[last_green])
            );
            let orig_chars: usize =
                run.iter().map(|l| l.chars().count()).sum::<usize>() + (run.len() - 1);
            if placeholder.chars().count() < orig_chars {
                out.push(placeholder);
                i = last_green + 1;
                continue;
            }
        }
        out.extend_from_slice(run);
        i = last_green + 1;
    }
    out.extend_from_slice(&lines[foldable_end..]);
    out
}

#[cfg(test)]
#[path = "log_rules_tests.rs"]
mod tests;
