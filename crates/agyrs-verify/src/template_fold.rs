//! Linear repetitive log template folding for noisy command failures.
//!
//! Normalizes volatile tokens (`<TS>`, `<UUID>`, `<HEX>`, `<DUR>`, `<NUM>`) and folds:
//! 1. Repeating multi-line blocks (`2..=6` lines repeating `>= 3` consecutive times).
//! 2. Repeating single-line runs (`>= 4` consecutive lines sharing the same template).
//!
//! Strictly preserves root-cause headers, source-path diagnostics (`file:line`), summary lines,
//! protected tail lines, and never expands output length (anti-bloat guard).

use crate::log_rules::{
    PROTECTED_TAIL_LINES, is_error_path_line, is_root_cause_header_line, is_summary_line,
};
use agyrs_core::budget::slice_safe_chars;
use regex::Regex;
use std::sync::OnceLock;

const MIN_BLOCK_PERIOD: usize = 2;
const MAX_BLOCK_PERIOD: usize = 6;
const MIN_BLOCK_REPS: usize = 3;
const MIN_SINGLE_RUN: usize = 4;
const MAX_TEMPLATE_SCAN_LINES: usize = 20_000;

fn timestamp_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"\b\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:?\d{2})?\b|\b\d{2}:\d{2}:\d{2}(?:\.\d+)?\b",
        )
        .expect("valid timestamp regex")
    })
}

fn uuid_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b")
            .expect("valid uuid regex")
    })
}

fn hex_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\b0x[0-9a-f]+\b|\b[0-9a-f]{8,}\b").expect("valid hex regex"))
}

fn duration_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\b\d+(?:\.\d+)?(?:ns|us|µs|ms|s|m)\b").expect("valid duration regex")
    })
}

fn number_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b\d+(?:\.\d+)*\b").expect("valid number regex"))
}

/// Diagnostic identities retain ordinary numbers (including assertion values).
pub(crate) fn normalize_volatile_tokens(line: &str) -> String {
    let trimmed = line.trim();
    let s1 = timestamp_re().replace_all(trimmed, "<TS>");
    let s2 = uuid_re().replace_all(&s1, "<UUID>");
    let s3 = hex_re().replace_all(&s2, |caps: &regex::Captures<'_>| {
        if caps[0].bytes().all(|byte| byte.is_ascii_digit()) {
            caps[0].to_owned()
        } else {
            "<HEX>".to_owned()
        }
    });
    duration_re().replace_all(&s3, "<DUR>").into_owned()
}

pub(crate) fn normalize_log_template(line: &str) -> String {
    let stable = normalize_volatile_tokens(line);
    number_re().replace_all(&stable, "<NUM>").into_owned()
}

fn is_protected_from_template_fold(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.starts_with("... (collapsed ")
        || trimmed.starts_with("... (folded ")
        || trimmed.starts_with("... [truncated")
    {
        return true;
    }
    static ASSERTION: OnceLock<Regex> = OnceLock::new();
    let assertion = ASSERTION.get_or_init(|| {
        Regex::new(r"(?i)\b(?:assert(?:ion(?:error|exception| failed)?|_\w+|[A-Z]\w*)?|expect(?:ed)?|actual|received|left|right|want|got)\b|^[-+]\s+\S|^E\s{2,}")
            .expect("assertion or diff")
    });
    is_root_cause_header_line(trimmed)
        || is_error_path_line(trimmed)
        || is_summary_line(trimmed)
        || assertion.is_match(trimmed)
}

fn format_preview(line: &str) -> String {
    let trimmed = line.trim();
    if trimmed.chars().count() <= 110 {
        trimmed.to_string()
    } else {
        format!("{}...", slice_safe_chars(trimmed, 107))
    }
}

fn total_chars(lines: &[String]) -> usize {
    lines.iter().map(|l| l.chars().count()).sum::<usize>() + lines.len().saturating_sub(1)
}

// Record only the spans replaced by a protected marker. Every remaining span
// still has a one-to-one correspondence with the original window templates.
fn fold_repeating_blocks(
    lines: &[String],
    templates: &[Option<String>],
) -> Vec<(std::ops::Range<usize>, String)> {
    let n = lines.len();
    let mut replacements = Vec::new();
    let mut i = 0usize;

    while i < n {
        let mut matched: Option<(usize, usize)> = None;
        if templates[i].is_some() {
            for period in MIN_BLOCK_PERIOD..=MAX_BLOCK_PERIOD {
                if i + period * MIN_BLOCK_REPS > n {
                    break;
                }
                let block_valid = (0..period).all(|off| templates[i + off].is_some());
                if !block_valid {
                    continue;
                }
                // Skip degenerate periods where every line in the block has the same template;
                // Pass 2 handles single-line runs with a richer `last:` preview.
                if (1..period).all(|off| templates[i + off] == templates[i]) {
                    continue;
                }
                let mut reps = 1usize;
                while i + (reps + 1) * period <= n {
                    let same = (0..period)
                        .all(|off| templates[i + reps * period + off] == templates[i + off]);
                    if !same {
                        break;
                    }
                    reps += 1;
                }
                if reps >= MIN_BLOCK_REPS {
                    matched = Some((period, reps));
                    break;
                }
            }
        }

        if let Some((period, reps)) = matched {
            let extra_blocks = reps - 1;
            let extra_lines = extra_blocks * period;
            let placeholder = format!(
                "... (folded {extra_lines} repeated lines across {extra_blocks} similar blocks)"
            );
            let skipped_chars = total_chars(&lines[i + period..i + reps * period]);
            if placeholder.chars().count() < skipped_chars {
                replacements.push((i + period..i + reps * period, placeholder));
            }
            i += reps * period;
        } else {
            i += 1;
        }
    }

    replacements
}

fn fold_repeating_single_lines(
    lines: &[String],
    templates: &[Option<String>],
    out: &mut Vec<String>,
) {
    let n = lines.len();
    let mut i = 0usize;
    while i < n {
        let Some(ref tpl) = templates[i] else {
            out.push(lines[i].clone());
            i += 1;
            continue;
        };
        let mut j = i + 1;
        while j < n && templates[j].as_deref() == Some(tpl.as_str()) {
            j += 1;
        }
        let run = j - i;
        if run >= MIN_SINGLE_RUN {
            let folded_count = run - 1;
            let placeholder = format!(
                "... (folded {folded_count} similar lines; last: {})",
                format_preview(&lines[j - 1])
            );
            let skipped_chars = total_chars(&lines[i + 1..j]);
            if placeholder.chars().count() < skipped_chars {
                out.push(lines[i].clone());
                out.push(placeholder);
            } else {
                out.extend_from_slice(&lines[i..j]);
            }
        } else {
            out.extend_from_slice(&lines[i..j]);
        }
        i = j;
    }
}

fn fold_window(lines: &[String]) -> Vec<String> {
    let templates: Vec<Option<String>> = lines
        .iter()
        .map(|line| {
            if is_protected_from_template_fold(line) {
                None
            } else {
                let tpl = normalize_log_template(line);
                (!tpl.is_empty()).then_some(tpl)
            }
        })
        .collect();

    let mut out = Vec::with_capacity(lines.len());
    let mut start = 0;
    for (skipped, marker) in fold_repeating_blocks(lines, &templates) {
        let keep = start..skipped.start;
        fold_repeating_single_lines(&lines[keep.clone()], &templates[keep], &mut out);
        // A generated marker is protected and always breaks a single-line run.
        out.push(marker);
        start = skipped.end;
    }
    fold_repeating_single_lines(&lines[start..], &templates[start..], &mut out);
    out
}

pub(crate) fn fold_repetitive_log_templates(mut lines: Vec<String>) -> Vec<String> {
    let end = lines.len().saturating_sub(PROTECTED_TAIL_LINES);
    if end < MIN_SINGLE_RUN {
        return lines;
    }
    // Keep the normalization budget bounded even for multi-megabyte captures.
    // The unexamined middle and the protected tail move through verbatim.
    let mut folded = if end <= MAX_TEMPLATE_SCAN_LINES {
        fold_window(&lines[..end])
    } else {
        let half = MAX_TEMPLATE_SCAN_LINES / 2;
        let mut head = fold_window(&lines[..half]);
        let tail = fold_window(&lines[end - half..end]);
        head.extend(lines.drain(half..end - half));
        head.extend(tail);
        head
    };
    folded.extend(lines.into_iter().rev().take(PROTECTED_TAIL_LINES).rev());
    folded
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compactor::{PreparedKind, prepare_compact_command_output};

    #[test]
    fn normalizes_timestamps_uuids_hex_durations_and_numbers() {
        let a = "2026-12-04T10:15:01.120Z [req 550e8400-e29b-41d4-a716-446655440000] retry #1 in 120ms hash deadbeef01";
        let b = "2026-12-04T10:15:09.991Z [req 11111111-2222-3333-4444-555555555555] retry #9 in 845ms hash cafebabe99";
        assert_eq!(normalize_log_template(a), normalize_log_template(b));
        assert!(normalize_log_template(a).contains("<TS>"));
        assert!(normalize_log_template(a).contains("<UUID>"));
        assert!(normalize_log_template(a).contains("<DUR>"));
        assert!(normalize_log_template(a).contains("<HEX>"));
        assert!(normalize_log_template(a).contains("<NUM>"));
    }

    #[test]
    fn folds_repetitive_single_lines_and_blocks_while_preserving_errors_and_source_paths() {
        let mut lines = Vec::new();
        for i in 1..=8 {
            lines.push(format!(
                "10:00:0{i} INFO connecting to upstream worker 10.0.0.{i} took {i}2ms"
            ));
        }
        // Source-path compiler diagnostics must NEVER be folded together even if structurally similar.
        for i in 1..=6 {
            lines.push(format!("src/module.rs:{i}0:5: mismatched types"));
        }
        // Repeating 2-line block (4 reps) should fold into first block + placeholder.
        for i in 1..=4 {
            lines.push(format!(
                "10:01:0{i} Polling job 0xdeadbeef{i:02} status=pending"
            ));
            lines.push(format!("10:01:0{i} Waiting {i}00ms before next poll"));
        }
        lines.push("Caused by: ROOT_CAUSE_PRESERVED".to_string());
        for i in 0..PROTECTED_TAIL_LINES {
            lines.push(format!("tail line {i}"));
        }

        let folded = fold_repetitive_log_templates(lines);
        let joined = folded.join("\n");
        assert!(
            joined.contains("... (folded 7 similar lines; last: 10:00:08 INFO"),
            "expected single-line template fold:\n{joined}"
        );
        assert!(
            joined.contains("... (folded 6 repeated lines across 3 similar blocks)"),
            "expected multi-line block fold:\n{joined}"
        );
        for i in 1..=6 {
            assert!(
                joined.contains(&format!("src/module.rs:{i}0:5: mismatched types")),
                "source diagnostic line {i} was wrongly folded:\n{joined}"
            );
        }
        assert!(
            joined.contains("Caused by: ROOT_CAUSE_PRESERVED"),
            "root cause lost:\n{joined}"
        );
    }

    #[test]
    fn protects_assertions_and_folds_noise_near_the_end_of_a_large_capture() {
        let mut lines = vec![String::new(); MAX_TEMPLATE_SCAN_LINES + 2];
        let mut assertions = Vec::new();
        for label in [
            "assert_eq!",
            "AssertionError",
            "Expected",
            "Received",
            "left",
            "right",
            "E   assert",
        ] {
            for i in 0..8 {
                assertions.push(format!("{label}: value {i} for this assertion"));
            }
        }
        lines.extend(assertions.clone());
        lines.extend((0..18).map(|n| format!("retrying upstream connection after {n}ms")));
        let tail: Vec<_> = (0..PROTECTED_TAIL_LINES)
            .map(|n| format!("tail {n}"))
            .collect();
        lines.extend(tail.clone());
        let folded = fold_repetitive_log_templates(lines);
        assert!(folded.ends_with(&tail));
        assert!(
            folded
                .windows(assertions.len())
                .any(|slice| slice == assertions)
        );
        assert!(
            folded
                .iter()
                .any(|line| line.contains("folded 17 similar lines"))
        );
    }

    #[test]
    fn passing_build_summary_retains_first_warning_and_count() {
        let mut out = String::new();
        out.push_str("   Compiling demo v0.1.0\n");
        out.push_str("warning: unused variable: `legacy_flag`\n");
        out.push_str(" --> src/config.rs:42:9\n");
        out.push_str("warning: function `old_helper` is never used\n");
        out.push_str(" --> src/config.rs:88:4\n");
        for i in 0..25 {
            out.push_str(&format!("test suite::case_{i} ... ok\n"));
        }
        out.push_str(
            "test result: ok. 25 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n",
        );

        let prepared = prepare_compact_command_output(&out, "", Some(0), false, None);
        assert_eq!(prepared.kind, PreparedKind::PassSummary);
        assert!(
            prepared.body_text.contains("1 target: 25 passed, 0 failed"),
            "missing cargo summary:\n{}",
            prepared.body_text
        );
        assert!(
            prepared
                .body_text
                .contains("Warnings (2, first): warning: unused variable: `legacy_flag` (at src/config.rs:42:9)"),
            "missing retained first warning:\n{}",
            prepared.body_text
        );

        // Zero-warning green build must not emit any Warning line.
        let mut clean = String::new();
        for i in 0..25 {
            clean.push_str(&format!("test suite::case_{i} ... ok\n"));
        }
        clean.push_str("0 warnings emitted\n");
        clean.push_str("test result: ok. 25 passed; 0 failed; 0 ignored\n");
        let clean_prep = prepare_compact_command_output(&clean, "", Some(0), false, None);
        assert!(
            !clean_prep.body_text.contains("Warning (")
                && !clean_prep.body_text.contains("Warnings ("),
            "benign 0 warnings should not trigger warning banner:\n{}",
            clean_prep.body_text
        );
    }

    use proptest::prelude::*;

    fn template_prop_cfg() -> ProptestConfig {
        ProptestConfig {
            cases: 64,
            failure_persistence: None,
            ..ProptestConfig::default()
        }
    }

    #[derive(Debug, Clone)]
    enum LogTemplateItem {
        Tick(u16),
        Block(u16),
        SourceLoc,
        CausedBy,
        Plain(u16),
    }

    fn log_template_item_strategy() -> impl Strategy<Value = LogTemplateItem> {
        prop_oneof![
            3 => any::<u16>().prop_map(LogTemplateItem::Tick),
            2 => any::<u16>().prop_map(LogTemplateItem::Block),
            1 => Just(LogTemplateItem::SourceLoc),
            1 => Just(LogTemplateItem::CausedBy),
            1 => any::<u16>().prop_map(LogTemplateItem::Plain),
        ]
    }

    proptest! {
        #![proptest_config(template_prop_cfg())]

        #[test]
        fn prop_fold_repetitive_log_templates_non_expanding_preserves_protected_and_idempotent(
            items in prop::collection::vec(log_template_item_strategy(), 0..35),
            tail_seed in 0u32..1000,
        ) {
            let mut lines = Vec::new();
            for item in items {
                match item {
                    LogTemplateItem::Tick(n) => {
                        lines.push(format!(
                            "2026-12-09T10:15:01Z INFO polling worker #{n} hash 0xdeadbeef{n:04x} took {n}ms"
                        ));
                    }
                    LogTemplateItem::Block(n) => {
                        lines.push(format!(
                            "10:01:02 STEP A job 11111111-2222-3333-4444-{n:012x} pending"
                        ));
                        lines.push(format!("10:01:02 STEP B waiting {n}ms before retry"));
                    }
                    LogTemplateItem::SourceLoc => {
                        lines.push("src/foo.rs:12:3: type mismatch".to_string());
                    }
                    LogTemplateItem::CausedBy => {
                        lines.push("Caused by: upstream connection reset".to_string());
                    }
                    LogTemplateItem::Plain(n) => {
                        lines.push(format!("unique plain entry #{n} alpha_beta"));
                    }
                }
            }
            for i in 0..PROTECTED_TAIL_LINES {
                lines.push(format!(
                    "10:02:{i:02} TAIL_PROTECTED_{tail_seed}_{i} took {i}ms"
                ));
            }

            let expected_src_count = lines
                .iter()
                .filter(|l| l.as_str() == "src/foo.rs:12:3: type mismatch")
                .count();
            let expected_caused_count = lines
                .iter()
                .filter(|l| l.as_str() == "Caused by: upstream connection reset")
                .count();
            let expected_tail = lines[lines.len().saturating_sub(PROTECTED_TAIL_LINES)..].to_vec();
            let orig_chars = total_chars(&lines);

            let folded = fold_repetitive_log_templates(lines);
            prop_assert!(
                total_chars(&folded) <= orig_chars,
                "template fold expanded output: {} > {}",
                total_chars(&folded),
                orig_chars
            );
            prop_assert_eq!(
                folded
                    .iter()
                    .filter(|l| l.as_str() == "src/foo.rs:12:3: type mismatch")
                    .count(),
                expected_src_count
            );
            prop_assert_eq!(
                folded
                    .iter()
                    .filter(|l| l.as_str() == "Caused by: upstream connection reset")
                    .count(),
                expected_caused_count
            );
            prop_assert!(folded.len() >= PROTECTED_TAIL_LINES);
            prop_assert_eq!(
                &folded[folded.len() - PROTECTED_TAIL_LINES..],
                expected_tail.as_slice()
            );

            let folded_twice = fold_repetitive_log_templates(folded.clone());
            prop_assert_eq!(folded_twice, folded, "fold_repetitive_log_templates is not idempotent");
        }
    }
}
