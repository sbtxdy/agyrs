//! Passing build/test output summarization, warning extraction, and nextest filtering.

use crate::log_rules::{
    CargoTestResult, is_summary_line, is_unambiguous_test_pass_line, node_summary_reports_run,
    other_runner_test_count, parse_cargo_test_result_line, strip_benign_zero_counts,
};
use crate::root_cause::{NextestOutputSection, parse_nextest_output_header};
use agyrs_core::budget::{enforce_char_and_byte_budget, slice_safe_chars, slice_utf8_bytes};
use std::fmt::Write;

pub(crate) const PASS_VERBATIM_MAX_LINES: usize = 20;
pub(crate) const PASS_VERBATIM_MAX_CHARS: usize = 2_000;
pub(crate) const PASS_SUMMARY_MAX_CHARS: usize = 1_200;
const MAX_PASS_SUMMARY_LINES: usize = 8;
const MAX_CARGO_EXTRA_SUMMARY_LINES: usize = 4;

pub(crate) struct PassingPrepared {
    pub(crate) empty: bool,
    pub(crate) verbatim: bool,
    pub(crate) body_text: String,
    pub(crate) banner_bytes: usize,
    pub(crate) tests_ran: Option<bool>,
}

fn is_actionable_passing_warning(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    let cleaned = strip_benign_zero_counts(trimmed);
    let lower = cleaned.to_ascii_lowercase();
    if lower.contains("generated ") && lower.contains("warning") {
        return false;
    }
    if lower.contains("experimentalwarning:") || lower.starts_with("(use `node --trace-warnings") {
        return false;
    }
    lower.starts_with("warning:")
        || lower.starts_with("warning[")
        || lower.starts_with("warn:")
        || lower.starts_with("[warn]")
        || lower.starts_with("[warning]")
        || lower.contains(": warning:")
        || lower.contains(": warning[")
        || lower.contains("deprecationwarning:")
}

fn format_passing_warning_banner(count: usize, first: &str) -> String {
    let preview = if first.chars().count() <= 140 {
        first.to_string()
    } else {
        format!("{}...", slice_safe_chars(first, 137))
    };
    if count == 1 {
        format!("Warning (1): {preview}")
    } else {
        format!("Warnings ({count}, first): {preview}")
    }
}

fn is_truncation_gap_line(trimmed: &str) -> bool {
    trimmed
        .strip_prefix("...[truncated ")
        .and_then(|rest| rest.strip_suffix(" bytes]..."))
        .is_some_and(|count| count.parse::<u64>().is_ok_and(|n| n > 0))
}

fn is_nextest_starting_line(trimmed: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix("Starting ") else {
        return false;
    };
    let digit_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    digit_len > 0 && rest[digit_len..].starts_with(" test")
}

fn is_nextest_runner_line(trimmed: &str) -> bool {
    (trimmed.chars().count() >= 8 && trimmed.chars().all(|c| c == '─'))
        || is_nextest_starting_line(trimmed)
        || [
            "Summary [",
            "Nextest run ID ",
            "PASS [",
            "FAIL [",
            "SLOW [",
            "LEAK [",
            "SKIP [",
            "RETRY ",
            "TRY ",
            "TIMEOUT [",
            "ABORT [",
            "EXECFAIL [",
            "Cancelling ",
        ]
        .iter()
        .any(|prefix| trimmed.starts_with(prefix))
}

pub(crate) fn prepare_passing_output(
    streams: &[&str],
    combined: &str,
    verbatim: bool,
) -> PassingPrepared {
    let mut lines: Vec<&str> = Vec::new();
    let mut fallback_lines: Vec<&str> = Vec::new();
    let mut has_gap = false;

    enum NextestOutputMode {
        None,
        Indented,
        Labeled,
    }

    for &stream in streams {
        let mut nextest_output = NextestOutputMode::None;
        for raw_line in stream.split('\n') {
            let trimmed = raw_line.trim();
            if trimmed.is_empty() {
                continue;
            }
            has_gap |= is_truncation_gap_line(trimmed);
            fallback_lines.push(trimmed);
            if let Some(section) = parse_nextest_output_header(trimmed) {
                nextest_output = match section {
                    NextestOutputSection::Anonymous => NextestOutputMode::Indented,
                    NextestOutputSection::Labeled(_) => NextestOutputMode::Labeled,
                };
                continue;
            }
            match nextest_output {
                NextestOutputMode::None => {}
                NextestOutputMode::Indented => {
                    if is_nextest_runner_line(trimmed)
                        || (!raw_line.starts_with("    ") && !raw_line.starts_with('\t'))
                    {
                        nextest_output = NextestOutputMode::None;
                    } else {
                        continue;
                    }
                }
                NextestOutputMode::Labeled => {
                    if is_nextest_runner_line(trimmed) {
                        nextest_output = NextestOutputMode::None;
                    } else {
                        continue;
                    }
                }
            }
            lines.push(trimmed);
        }
    }

    if fallback_lines.is_empty() {
        return PassingPrepared {
            empty: true,
            verbatim: false,
            body_text: String::new(),
            banner_bytes: 0,
            tests_ran: None,
        };
    }

    let mut cargo_targets = 0usize;
    let mut totals = CargoTestResult::default();
    let mut saw_zero = false;
    let mut saw_tests = false;
    let mut reported_run = false;
    let mut other_summaries: Vec<&str> = Vec::new();
    let mut warning_count = 0usize;
    let mut first_warning: Option<String> = None;

    for (idx, &line) in lines.iter().enumerate() {
        if !verbatim && is_actionable_passing_warning(line) {
            warning_count = warning_count.saturating_add(1);
            if first_warning.is_none() {
                let loc = lines
                    .get(idx + 1)
                    .and_then(|next| next.strip_prefix("--> "))
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                first_warning = Some(match loc {
                    Some(pos) => format!("{line} (at {pos})"),
                    None => line.to_string(),
                });
            }
        }
        if let Some(res) = parse_cargo_test_result_line(line) {
            cargo_targets += 1;
            totals.passed = totals.passed.saturating_add(res.passed);
            totals.failed = totals.failed.saturating_add(res.failed);
            totals.ignored = totals.ignored.saturating_add(res.ignored);
            totals.measured = totals.measured.saturating_add(res.measured);
            totals.filtered = totals.filtered.saturating_add(res.filtered);
        } else {
            if let Some(count) = other_runner_test_count(line) {
                saw_zero |= count == 0;
                saw_tests |= count != 0;
                reported_run |= count > 0
                    && !line.starts_with("collected ")
                    && !line.starts_with("# tests ")
                    && !line.starts_with("ℹ tests ");
            }
            if !verbatim && is_summary_line(line) {
                other_summaries.push(line);
            }
        }
    }

    let out = if verbatim {
        combined.to_owned()
    } else if cargo_targets > 0 {
        let unit = if cargo_targets == 1 {
            "target"
        } else {
            "targets"
        };
        let mut s = format!(
            "{cargo_targets} {unit}: {} passed, {} failed, {} ignored",
            totals.passed, totals.failed, totals.ignored
        );
        if totals.measured > 0 {
            let _ = write!(s, ", {} measured", totals.measured);
        }
        if totals.filtered > 0 {
            let _ = write!(s, ", {} filtered out", totals.filtered);
        }
        let tail_start = other_summaries
            .len()
            .saturating_sub(MAX_CARGO_EXTRA_SUMMARY_LINES);
        for line in &other_summaries[tail_start..] {
            s.push('\n');
            s.push_str(line);
        }
        s
    } else {
        let fallback_slice = if lines.is_empty() {
            fallback_lines.as_slice()
        } else {
            lines.as_slice()
        };
        let (label, source) = if !other_summaries.is_empty() {
            ("earlier summary lines omitted", other_summaries.as_slice())
        } else {
            ("earlier lines omitted", fallback_slice)
        };
        if source.len() <= MAX_PASS_SUMMARY_LINES {
            source.join("\n")
        } else {
            let omitted = source.len() - MAX_PASS_SUMMARY_LINES;
            format!("... [{omitted} {label}]\n{}", source[omitted..].join("\n"))
        }
    };

    let mut banner = String::new();
    let tests_ran = if reported_run
        || totals.passed > 0
        || totals.failed > 0
        || totals.measured > 0
        || (saw_tests && node_summary_reports_run(lines.iter().copied()))
    {
        Some(true)
    } else if (saw_zero || cargo_targets > 0) && !saw_tests && !has_gap {
        Some(lines.iter().any(|line| is_unambiguous_test_pass_line(line)))
    } else {
        None
    };
    if tests_ran == Some(false) {
        banner.push_str("Warning: test summaries report zero tests run.\n");
    }
    if !verbatim && let Some(first) = first_warning {
        banner.push_str(&format_passing_warning_banner(warning_count, &first));
        banner.push('\n');
    }
    let banner_bytes = banner.len();
    let body_text = if banner.is_empty() {
        out
    } else {
        banner.push_str(&out);
        banner
    };
    PassingPrepared {
        empty: false,
        verbatim,
        body_text,
        banner_bytes,
        tests_ran,
    }
}

pub(crate) fn render_passing_summary(
    body_text: &str,
    banner_bytes: usize,
    chars: usize,
    bytes: usize,
) -> String {
    let (banner, body) = body_text.split_at(banner_bytes);
    let mut text = slice_utf8_bytes(slice_safe_chars(banner, chars), bytes).to_owned();
    let remaining_chars = chars.saturating_sub(text.chars().count());
    let remaining_bytes = bytes.saturating_sub(text.len());
    text.push_str(&enforce_char_and_byte_budget(
        body,
        remaining_chars,
        remaining_bytes,
    ));
    if text.ends_with('\n') {
        text.pop();
    }
    text
}
