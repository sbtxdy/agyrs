//! Complete, executed test totals. Discovery, package counts and test-file counts
//! are useful for status but cannot be added to case totals.
use super::{
    OnceLock, Regex, node_tests, parse_cargo_test_result_line, parse_go_test_summary_count,
};

#[derive(Default, Debug, Clone, Copy)]
pub(crate) struct TestEvidence {
    pub ran: Option<bool>,
    pub count: Option<u64>,
    pub ambiguous: bool,
    pub empty_go_packages: usize,
}

fn count(line: &str) -> Option<u64> {
    let line = line.trim();
    if let Some(result) = parse_cargo_test_result_line(line) {
        return result.passed.checked_add(result.failed);
    }
    if let Some(summary) = line.strip_prefix("Summary ") {
        let captures = static_re!(r"^\s*\[[^\]]+\]\s+(\d+)\s+tests?\s+run\b").captures(summary)?;
        return captures[1].parse().ok();
    }
    if line.starts_with("Tests Passed:") {
        let captures =
            static_re!(r"^Tests Passed:\s*(\d+)\s*,?\s*Failed:\s*(\d+)\b").captures(line)?;
        return captures[1]
            .parse::<u64>()
            .ok()?
            .checked_add(captures[2].parse().ok()?);
    }
    if line.starts_with("Passed!") || line.starts_with("Failed!") {
        let captures = static_re!(r"^(?:Passed|Failed)!\s*-\s*Failed:\s*(\d+),\s*Passed:\s*(\d+),\s*Skipped:\s*(\d+),\s*Total:\s*(\d+)\b").captures(line)?;
        let executed = captures[1]
            .parse::<u64>()
            .ok()?
            .checked_add(captures[2].parse().ok()?)?;
        let total = executed.checked_add(captures[3].parse().ok()?)?;
        return (total == captures[4].parse::<u64>().ok()?).then_some(executed);
    }
    if line.starts_with("Tests:") || line.starts_with("Tests ") {
        // Jest: Tests: 1 skipped, 2 passed, 3 total. Vitest: Tests 2 passed | 1 skipped (3).
        let captures = static_re!(r"^Tests:?\s+((?:\d+\s+(?:passed|failed|skipped|pending|todo|disabled|flaky|expected failures)(?:\s*[,|]\s*|\s+))+)(?:\((\d+)\)|(\d+) total)$").captures(line)?;
        let total = captures
            .get(2)
            .or_else(|| captures.get(3))?
            .as_str()
            .parse::<u64>()
            .ok()?;
        let mut seen = 0u64;
        let mut executed = 0u64;
        for part in static_re!(r"(\d+)\s+([a-z]+)").captures_iter(&captures[1]) {
            let n = part[1].parse::<u64>().ok()?;
            seen = seen.checked_add(n)?;
            if matches!(&part[2], "passed" | "failed" | "flaky" | "expected") {
                executed = executed.checked_add(n)?;
            }
        }
        return (seen == total).then_some(executed);
    }
    // Playwright prints skip counts separately, followed by the timed pass total.
    if let Some(captures) =
        static_re!(r"^(\d+) passed \(\d+(?:\.\d+)?(?:ms|s|m|h)\)$").captures(line)
    {
        return captures[1].parse().ok();
    }
    pytest_count(line)
}

// pytest (including quiet output). Never count a collection line as execution.
pub(super) fn pytest_count(line: &str) -> Option<u64> {
    let summary = line.trim_matches('=').trim();
    if !summary.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    let body = summary.split_once(" in ").map_or(summary, |(body, _)| body);
    let mut executed = 0u64;
    let mut saw_cases = false;
    for part in body.split(',') {
        let (n, outcome) = part.trim().split_once(' ')?;
        let n = n.parse::<u64>().ok()?;
        match outcome {
            "passed" | "failed" | "xfailed" | "xpassed" => {
                executed = executed.checked_add(n)?;
                saw_cases = true;
            }
            // A bare skip count can be one line of an unfinished runner summary.
            "skipped" => saw_cases |= body != line || body.contains(','),
            "deselected" => saw_cases = true,
            "warning" | "warnings" | "rerun" | "reruns" => {}
            _ => return None,
        }
    }
    saw_cases.then_some(executed)
}

pub(crate) fn other_runner_test_count(line: &str) -> Option<u64> {
    let trimmed = line.trim();
    if let Some(rest) = trimmed.strip_prefix("collected ") {
        let (count, rest) = rest.split_once(' ')?;
        if matches!(rest.split_whitespace().next(), Some("item" | "items")) {
            return count.parse().ok();
        }
    }
    count(trimmed).or_else(|| parse_go_test_summary_count(trimmed))
}

pub(crate) fn test_evidence(lines: &[&str], has_gap: bool) -> TestEvidence {
    let node = node_tests(lines);
    let mut total = node.passed_count;
    let mut ran = node.ran;
    let mut zero = node.zero || node.file_only;
    let mut incomplete_count = has_gap || node.ambiguous;
    let mut collection = false;
    let mut go_outcomes = 0u64;
    let mut empty_go_packages = 0;
    for &line in lines {
        if let Some(value) = parse_go_test_summary_count(line) {
            if value == 0 {
                // Count package rows, not their optional "testing: warning" preambles.
                empty_go_packages += usize::from(line.contains('\t'));
                zero = true;
                continue;
            }
            // A Go package summary proves no exact total on its own. Verbose output
            // supplies individual completed cases, including named subtests.
            ran = true;
            incomplete_count |= go_outcomes == 0;
            total = Some(total.unwrap_or_default().saturating_add(go_outcomes));
            go_outcomes = 0;
            continue;
        }
        if line.starts_with("--- PASS: ") {
            go_outcomes += 1;
            continue;
        }
        if let Some(n) = other_runner_test_count(line) {
            if line.starts_with("collected ") {
                collection = n != 0;
                zero |= n == 0;
                continue;
            }
            if collection && pytest_count(line).is_some() {
                collection = false;
            }
            ran |= n > 0;
            zero |= n == 0;
            total = Some(total.unwrap_or_default().saturating_add(n));
        }
        if line.starts_with("test result:")
            && line.contains(" measured")
            && let Some(cargo) = parse_cargo_test_result_line(line)
            && cargo.measured > 0
        {
            ran = true;
            incomplete_count = true;
        }
    }
    incomplete_count |= collection || go_outcomes > 0;
    let ran = if ran {
        Some(true)
    } else if zero && !node.discovered && !collection && !has_gap {
        Some(lines.iter().enumerate().any(|(index, line)| {
            super::is_unambiguous_test_pass_line(line)
                && !super::node::is_empty_file_result(&lines[..=index])
        }))
    } else {
        None
    };
    let count = total.filter(|&n| !incomplete_count && ran == Some(n > 0));
    TestEvidence {
        ran,
        count,
        ambiguous: node.ambiguous && ran.is_none(),
        empty_go_packages,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standalone_skips_do_not_turn_playwright_runs_into_zero_tests() {
        let partial = test_evidence(&["1 skipped"], false);
        assert_eq!(partial.ran, None);
        assert_eq!(partial.count, None);
        let complete = test_evidence(&["1 skipped", "2 passed (1.2s)"], false);
        assert_eq!(complete.ran, Some(true));
        assert_eq!(complete.count, Some(2));
        let mixed = test_evidence(
            &["collected 3 items", "1 skipped", "2 passed (1.2s)"],
            false,
        );
        assert_eq!(mixed.ran, Some(true));
        assert_eq!(mixed.count, None);
        let pytest = test_evidence(&["1 skipped in 0.04s"], false);
        assert_eq!(pytest.ran, Some(false));
        assert_eq!(pytest.count, Some(0));
    }

    #[test]
    fn totals_exclude_skips_discovery_packages_and_test_files() {
        for (line, expected) in [
            ("Tests: 1 skipped, 2 passed, 3 total", Some(2)),
            ("Tests  2 passed | 1 skipped (3)", Some(2)),
            ("Tests  22 passed (22)", Some(22)),
            ("Test Files  7 passed (7)", None),
            ("Tests: 1 passed, 7 total", None),
            (
                "==== 2 passed, 3 skipped, 1 xfailed, 4 warnings in 1.52s ====",
                Some(3),
            ),
            (
                "Passed!  - Failed: 0, Passed: 2, Skipped: 8, Total: 10, Duration: 2 s - demo.dll",
                Some(2),
            ),
            (
                "Tests Passed: 2, Failed: 0, Skipped: 3, Inconclusive: 0, NotRun: 4",
                Some(2),
            ),
            ("Summary [ 0.1s] 5 tests run: 5 passed, 3 skipped", Some(5)),
            ("collected 5 items", None),
            ("ok  \texample.org/demo\t0.2s", None),
        ] {
            assert_eq!(test_evidence(&[line], false).count, expected, "{line}");
        }
        let mixed = [
            "collected 6 items",
            "4 passed, 2 skipped in 0.5s",
            "Tests: 3 passed, 3 total",
            "# tests 2",
            "# pass 2",
            "# fail 0",
            "test result: ok. 2 passed; 0 failed",
        ];
        assert_eq!(test_evidence(&mixed, false).count, Some(11));
        assert_eq!(test_evidence(&mixed, true).count, None);
    }
}
