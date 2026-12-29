//! Closed Node TAP receipts. General log compaction accepts partial transcripts,
//! but a candidate needs every item, including skipped cases and whole suites.
use std::{fmt::Write, path::Path, str::Lines};

use agyrs_core::{budget::slice_utf8_bytes, rev::sha256_hex};
use serde::Serialize;

#[derive(Debug, Serialize)]
pub(super) struct Report {
    pub(super) tests: usize,
    pub(super) failed: usize,
    pub(super) skipped: usize,
    pub(super) tests_sha256: String,
    pub(super) summary: String,
}

pub(super) fn output_sha256(stdout: &[u8], stderr: &[u8]) -> String {
    sha256_hex(format!("{}:{}", sha256_hex(stdout), sha256_hex(stderr)).as_bytes())
}

type Checked<T> = Result<T, &'static str>;
pub(super) const ZERO_TESTS: &str = "No confirmed executed Node tests.";
const BAD_FRAME: &str = "Missing, duplicate or incomplete Node TAP frame.";
const BAD_PLAN: &str = "Node TAP subtest, numbering or plan mismatch.";
const BAD_YAML: &str = "Incomplete Node TAP result metadata.";

pub(super) fn parse(
    stderr: &[u8],
    exit_code: i32,
    test_file: &str,
    root: &Path,
    skipped_if_empty: &mut usize,
) -> Checked<Report> {
    if stderr.len() > 2 * 1024 * 1024 {
        return Err("Node TAP exceeds 2 MiB.");
    }
    let mut lines = str::from_utf8(stderr)
        .map_err(|_| "Invalid UTF-8 Node TAP.")?
        .lines();
    if lines.find(|line| marker(line)) != Some("TAP version 13") {
        return Err(BAD_FRAME);
    }
    // A child plan closes before its parent's result. Track levels iteratively
    // so malformed deep nesting cannot recurse through the process stack.
    let mut levels = vec![Level::default()];
    let mut evidence = Evidence::default();
    loop {
        let raw = lines.next().ok_or(BAD_FRAME)?;
        let line = raw.trim_start_matches(' ');
        let indent = raw.len() - line.len();
        let depth = (levels.len() - 1) * 4;
        let current = levels.last_mut().ok_or(BAD_PLAN)?;
        if let Some(title) = line.strip_prefix("# Subtest: ") {
            if current.closed || indent != depth || title.is_empty() || title.contains(" # ") {
                return Err(BAD_PLAN);
            }
            levels.push(Level {
                title,
                ..Level::default()
            });
        } else if let Some(count) = line.strip_prefix("1..") {
            if current.closed || indent != depth || count != current.children.to_string() {
                return Err(BAD_PLAN);
            }
            if depth == 0 {
                break;
            }
            current.closed = true;
        } else if line.starts_with("ok ") || line.starts_with("not ok ") {
            if indent + 4 != depth || current.closed != (current.children != 0) {
                return Err(BAD_PLAN);
            }
            let title = levels.pop().ok_or(BAD_PLAN)?.title;
            let parent = levels.last_mut().ok_or(BAD_PLAN)?;
            parent.children += 1;
            let (number, name) = line
                .strip_prefix("not ok ")
                .or_else(|| line.strip_prefix("ok "))
                .and_then(|s| s.split_once(" - "))
                .ok_or(BAD_PLAN)?;
            if number != parent.children.to_string() {
                return Err(BAD_PLAN);
            }
            let directive = name.strip_prefix(title).ok_or(BAD_PLAN)?;
            let details = metadata(&mut lines, indent + 2, line.starts_with("not ok "))?;
            evidence.record(line, name, directive, indent, details, root)?;
        } else if marker(line) {
            return Err(BAD_FRAME);
        }
    }
    let skipped = evidence.skipped + evidence.todo;
    evidence
        .finish(lines, exit_code, test_file, stderr.ends_with(b"\n"))
        .inspect_err(|reason| {
            if *reason == ZERO_TESTS {
                *skipped_if_empty = skipped;
            }
        })
}

#[derive(Default)]
struct Level<'a> {
    title: &'a str,
    children: usize,
    closed: bool,
}

const COUNTERS: [&str; 7] = [
    "tests",
    "suites",
    "pass",
    "fail",
    "cancelled",
    "skipped",
    "todo",
];

fn marker(line: &str) -> bool {
    let line = line.trim_start();
    [
        "TAP version",
        "# Subtest:",
        "1..",
        "ok ",
        "not ok ",
        "Bail out!",
    ]
    .iter()
    .any(|prefix| line.starts_with(prefix))
        || line
            .strip_prefix("# ")
            .or_else(|| line.strip_prefix("ℹ "))
            .and_then(|s| s.split_ascii_whitespace().next())
            .is_some_and(|key| key == "duration_ms" || COUNTERS.contains(&key))
}

fn valid_duration(s: &str) -> bool {
    s.as_bytes().first().is_some_and(u8::is_ascii_digit)
        && s.parse::<f64>().is_ok_and(f64::is_finite)
}

#[derive(Default)]
struct Details<'a> {
    suite: bool,
    error: Option<&'a str>,
    code: Option<&'a str>,
}

fn metadata<'a>(lines: &mut Lines<'a>, indent: usize, failed: bool) -> Checked<Details<'a>> {
    let mut field = || {
        let raw = lines.next().ok_or(BAD_YAML)?;
        let text = raw.trim_start_matches(' ');
        (raw.len() - text.len() == indent)
            .then_some(text)
            .ok_or(BAD_YAML)
    };
    if field()? != "---"
        || !field()?
            .strip_prefix("duration_ms: ")
            .is_some_and(valid_duration)
    {
        return Err(BAD_YAML);
    }
    let suite = match field()? {
        "type: 'test'" => false,
        "type: 'suite'" => true,
        _ => return Err(BAD_YAML),
    };
    let mut details = Details {
        suite,
        ..Details::default()
    };
    let mut multiline = false;
    for raw in lines {
        let text = raw.trim_start_matches(' ');
        let depth = raw.len() - text.len();
        if text.is_empty() {
            continue;
        }
        // A quoted multiline error can contain literal "...", plans or
        // footer-like lines. Only the aligned terminator ends the metadata.
        if depth > indent {
            if multiline {
                details.error = Some(text);
                multiline = false;
            }
            continue;
        }
        if depth < indent
            || marker(text)
            || (!failed
                && (text.starts_with("failureType:")
                    || text.starts_with("error:")
                    || text.starts_with("code:")))
        {
            return Err(BAD_YAML);
        }
        multiline = false;
        if text == "..." {
            return Ok(details);
        } else if text == "error: |-" {
            multiline = true;
        } else if text.starts_with("error: ") {
            details.error = Some(text);
        } else if text.starts_with("code: ") {
            details.code = Some(text);
        } else if text.starts_with("type:")
            || text.starts_with("duration_ms:")
            || !text.contains(':')
        {
            return Err(BAD_YAML);
        }
    }
    Err(BAD_YAML)
}

#[derive(Default)]
struct Evidence {
    passed: usize,
    failed: usize,
    suites: usize,
    failed_suite: bool,
    skipped: usize,
    todo: usize,
    identities: String,
    first_name: String,
    examples: String,
    errors: String,
}

impl Evidence {
    fn record(
        &mut self,
        line: &str,
        name: &str,
        directive: &str,
        indent: usize,
        details: Details<'_>,
        root: &Path,
    ) -> Checked<()> {
        let suite = details.suite;
        if self.identities.is_empty() {
            self.first_name = name.replace("\\\\", "/").replace('\\', "/");
        }
        // Preserve order, UTF-8 length, trailing spaces, depth, kind and
        // directives. A failure repaired in the candidate keeps its identity.
        writeln!(self.identities, "{indent}:{suite}:{}:{name}", name.len())
            .expect("write to String");
        self.suites += usize::from(suite);
        let test = usize::from(!suite);
        if directive.is_empty() {
            if line.starts_with("not ok ") {
                self.failed += test;
                self.failed_suite |= suite;
                for text in [Some(line), details.code, details.error]
                    .into_iter()
                    .flatten()
                {
                    detail(&mut self.errors, root, text);
                }
            } else {
                self.passed += test;
                detail(&mut self.examples, root, line);
            }
        } else if directive == " # SKIP" || directive.starts_with(" # SKIP ") {
            self.skipped += test;
        } else if directive == " # TODO" || directive.starts_with(" # TODO ") {
            self.todo += test;
        } else {
            return Err(BAD_PLAN);
        }
        Ok(())
    }

    fn finish(
        self,
        mut lines: Lines<'_>,
        exit_code: i32,
        test_file: &str,
        final_lf: bool,
    ) -> Checked<Report> {
        let tests = self.passed + self.failed;
        let skipped = self.skipped + self.todo;
        let total = tests + skipped;
        // Compare the canonical counts to observed items, never add or
        // allocate based on untrusted numbers from a captured transcript.
        let counts = [
            total,
            self.suites,
            self.passed,
            self.failed,
            0,
            self.skipped,
            self.todo,
        ];
        for (key, count) in COUNTERS.into_iter().zip(counts) {
            if lines.next() != Some(format!("# {key} {count}").as_str()) {
                return Err("Node TAP counts disagree or tests were cancelled.");
            }
        }
        if !lines
            .next()
            .and_then(|s| s.strip_prefix("# duration_ms "))
            .is_some_and(valid_duration)
            || (!final_lf && lines.clone().next().is_none())
            || lines.any(marker)
        {
            return Err(BAD_FRAME);
        }
        // With --test-isolation=none Node may emit a synthetic file pass
        // even when the module registered no actual tests.
        if tests == 0
            || (total + self.suites == 1
                && self
                    .first_name
                    .eq_ignore_ascii_case(&test_file.replace('\\', "/")))
        {
            return Err(ZERO_TESTS);
        }
        if exit_code != i32::from(self.failed != 0) || (self.failed == 0 && self.failed_suite) {
            return Err("Unexpected Node exit code or inconsistent test failures.");
        }
        Ok(Report {
            tests,
            failed: self.failed,
            skipped,
            tests_sha256: sha256_hex(self.identities.as_bytes()),
            summary: if self.errors.is_empty() {
                self.examples
            } else {
                self.errors
            },
        })
    }
}

// Include only a few reporter fields, never console output, stacks or the
// absolute temporary copy path. Keep the full text out of the receipt.
fn detail(summary: &mut String, root: &Path, line: &str) {
    if summary.len() >= 399 {
        return;
    }
    if !summary.is_empty() {
        summary.push('\n');
    }
    let mut clean = if line.len() > 8192 || line.chars().any(char::is_control) || sensitive(line) {
        "[REDACTED]".to_owned()
    } else {
        line.to_owned()
    };
    if let Some(path) = root.to_str().filter(|s| !s.is_empty()) {
        let path = path.strip_prefix(r"\\?\").unwrap_or(path);
        clean = clean
            .replace(&path.replace('\\', "\\\\"), ".")
            .replace(path, ".")
            .replace(&path.replace('\\', "/"), ".");
    }
    summary.push_str(slice_utf8_bytes(&clean, 200.min(400 - summary.len())));
}

fn sensitive(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    let hints = "passw passphrase secret token credential apikey api-key api_key accesskey access-key access_key \
        privatekey private-key private_key connectionstring connection-string connection_string authorization cookie bearer \
        -----begin ghp_ gho_ ghu_ ghs_ ghr_ github_pat_ sk- sk_live_ rk_live_ pypi- sbp_ dckr_pat_ \
        xapp- whsec_ tskey- glpat- npm_ hf_ akia asia aiza ya29. xoxb- xoxa- xoxp- xoxr- xoxs- eyj";
    (lower.contains("://") && lower.contains('@'))
        || hints.split_ascii_whitespace().any(|s| lower.contains(s))
        || lower
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|word| {
                matches!(
                    word,
                    "pwd"
                        | "auth"
                        | "pat"
                        | "pass"
                        | "key"
                        | "signature"
                        | "basic"
                        | "login"
                        | "sshpass"
                        | "securestring"
                )
            })
}

#[cfg(test)]
#[path = "tap_tests.rs"]
mod tests;
