//! Complete, executed test totals. Discovery, package counts and test-file counts
//! are useful for status but cannot be added to case totals.
use super::{
    OnceLock, Regex, node_tests, parse_cargo_test_result_line, parse_go_test_summary_count,
};

use crate::root_cause::{NextestOutputSection, parse_nextest_output_header};

/// Both summary counts and named outcomes must ignore the same captured text.
/// A new filter is created for each stream so one cannot mask the other.
#[derive(Default)]
pub(crate) struct CapturedOutput {
    nextest: NextestOutputMode,
    nextest_numbered: bool,
    libtest: LibtestOutput,
    success_payload: bool,
}

#[derive(Default)]
enum NextestOutputMode {
    #[default]
    None,
    Indented,
    Labeled,
}

#[derive(Default)]
enum LibtestOutput {
    #[default]
    None,
    Running,
    Captured,
    Recap(u64),
}

pub(crate) fn libtest_start(line: &str) -> Option<u64> {
    let (size, "test" | "tests") = line.strip_prefix("running ")?.split_once(' ')? else {
        return None;
    };
    size.parse().ok()
}

impl CapturedOutput {
    pub(crate) fn is_payload(&mut self, raw: &str, trimmed: &str) -> bool {
        if trimmed.is_empty() {
            return true;
        }
        let line = raw.trim_end();
        // --show-output prints two "successes:" headings. Only the second
        // introduces the list of successful names followed by the real footer
        // (or by the failures section in a mixed run).
        if matches!(
            self.libtest,
            LibtestOutput::Captured | LibtestOutput::Recap(_)
        ) {
            if line == "successes:" {
                self.libtest = LibtestOutput::Recap(0);
                return true;
            }
            self.success_payload |= line.starts_with("---- ") && line.ends_with(" stdout ----");
            if let LibtestOutput::Recap(count) = &mut self.libtest {
                if line.starts_with("    ") {
                    *count += 1;
                    return true;
                }
                // Even an all-failing run prints two empty headings. When a
                // successful case emitted output the real list cannot be empty.
                if (*count > 0 || !self.success_payload)
                    && (line == "failures:"
                        || (line.starts_with("test result:")
                            && super::parse_cargo_target_result(line)
                                .is_some_and(|r| r.passed == *count)))
                {
                    self.libtest = LibtestOutput::None;
                    return false;
                }
                self.libtest = LibtestOutput::Captured;
            }
            return true;
        }

        let inside = match self.nextest {
            NextestOutputMode::None => false,
            NextestOutputMode::Indented => raw.starts_with("    ") || raw.starts_with('\t'),
            NextestOutputMode::Labeled => true,
        };
        if !inside && trimmed.starts_with("Nextest run ID ") {
            self.nextest_numbered = false;
        }
        let boundary =
            crate::root_cause::is_nextest_output_boundary(raw, trimmed, &mut self.nextest_numbered);
        if inside && !boundary {
            return true;
        }
        if let Some(section) = parse_nextest_output_header(trimmed) {
            self.nextest = match section {
                // --no-output-indent wraps the stream name in dividers.
                NextestOutputSection::Anonymous if !trimmed.starts_with(['─', '-']) => {
                    NextestOutputMode::Indented
                }
                _ => NextestOutputMode::Labeled,
            };
            return true;
        }
        self.nextest = NextestOutputMode::None;
        if libtest_start(line).is_some() {
            self.libtest = LibtestOutput::Running;
            self.success_payload = false;
        } else if matches!(self.libtest, LibtestOutput::Running) {
            if line == "successes:" {
                self.libtest = LibtestOutput::Captured;
                return true;
            }
            // A failure's captured stdout can itself quote "successes:".
            // Libtest never opens a successes block after failures begin.
            if line == "failures:" || line.starts_with("test result:") {
                self.libtest = LibtestOutput::None;
            }
        }
        false
    }
}

pub(crate) fn failed_test_evidence(streams: &[&str]) -> TestEvidence {
    let mut lines = Vec::new();
    for stream in streams {
        let mut captured = CapturedOutput::default();
        for raw in stream.lines() {
            let line = raw.trim();
            if !captured.is_payload(raw, line) {
                lines.push(line);
            }
        }
    }
    let mut tests = test_evidence(&lines, false);
    // Failed runs may have stopped before the remaining suites started.
    tests.ran = tests.ran.filter(|&ran| ran);
    tests
}

#[derive(Default, Debug, Clone, Copy)]
pub(crate) struct TestEvidence {
    pub ran: Option<bool>,
    pub count: Option<u64>,
    pub ambiguous: bool,
    pub reported_failure: bool,
    pub nextest_failures: Option<u64>,
    pub empty_go_packages: usize,
    pub check_skips: bool,
    pub node: super::node::NodeTests,
}

/// Completed cases reported by nextest, excluding retry details.
#[derive(Default)]
pub(crate) struct NextestCounts {
    pub passed: u64,
    pub failed: u64,
    pub skipped: u64,
}

pub(crate) fn nextest_counts(line: &str) -> Option<NextestCounts> {
    let (_, totals) = line.strip_prefix("Summary [")?.split_once(" run:")?;
    let mut counts = NextestCounts::default();
    for part in totals.split(',') {
        let mut words = part.split_whitespace();
        let Some(count) = words.next().and_then(|n| n.parse().ok()) else {
            continue;
        };
        match words.next() {
            Some("passed") => counts.passed = count,
            Some("failed") => counts.failed = count,
            Some("skipped") => counts.skipped = count,
            _ => {}
        }
    }
    Some(counts)
}

/// go test -json interleaves packages. Each event carries a package and
/// case. Only terminal events identify a completed case.
pub(crate) enum GoTestEvent {
    Pass {
        package: String,
        name: String,
    },
    Fail {
        package: String,
        name: String,
    },
    PackageFail {
        package: String,
    },
    Skip {
        package: String,
        name: Option<String>,
    },
    Output,
}

pub(crate) fn go_test_event(line: &str) -> Option<GoTestEvent> {
    if !line.starts_with('{') || !line.contains("\"Action\"") || !line.contains("\"Package\"") {
        return None;
    }
    let event: serde_json::Value = serde_json::from_str(line).ok()?;
    let package = event["Package"].as_str().filter(|pkg| !pkg.is_empty())?;
    let name = event["Test"].as_str().filter(|name| !name.is_empty());
    Some(match event["Action"].as_str()? {
        "pass" => GoTestEvent::Pass {
            package: package.to_owned(),
            name: name?.to_owned(),
        },
        "fail" => match name {
            Some(name) => GoTestEvent::Fail {
                package: package.to_owned(),
                name: name.to_owned(),
            },
            None => GoTestEvent::PackageFail {
                package: package.to_owned(),
            },
        },
        "skip" => GoTestEvent::Skip {
            package: package.to_owned(),
            name: name.map(str::to_owned),
        },
        "output" if name.is_some() => GoTestEvent::Output,
        // A filter matching no cases can end in a package-level pass.
        "output" if parse_go_test_summary_count(event["Output"].as_str()?.trim()) == Some(0) => {
            GoTestEvent::Skip {
                package: package.to_owned(),
                name: None,
            }
        }
        _ => return None,
    })
}

#[derive(Default)]
struct Totals {
    executed: u64,
    failed: bool,
}

impl Totals {
    fn from_counts(passed: u64, failed: u64) -> Option<Self> {
        Some(Self {
            executed: passed.checked_add(failed)?,
            failed: failed > 0,
        })
    }
}

fn totals(line: &str) -> Option<Totals> {
    let line = line.trim();
    if let Some(result) = parse_cargo_test_result_line(line) {
        return Totals::from_counts(result.passed, result.failed);
    }
    if let Some(summary) = line.strip_prefix("Summary ") {
        let captures = static_re!(r"^\s*\[[^\]]+\]\s+(\d+)\s+tests?\s+run\b").captures(summary)?;
        return Totals::from_counts(captures[1].parse().ok()?, 0);
    }
    if line.starts_with("Tests Passed:") {
        let captures =
            static_re!(r"^Tests Passed:\s*(\d+)\s*,?\s*Failed:\s*(\d+)\b").captures(line)?;
        return Totals::from_counts(captures[1].parse().ok()?, captures[2].parse().ok()?);
    }
    if line.starts_with("Passed!") || line.starts_with("Failed!") {
        let captures = static_re!(r"^(?:Passed|Failed)!\s*-\s*Failed:\s*(\d+),\s*Passed:\s*(\d+),\s*Skipped:\s*(\d+),\s*Total:\s*(\d+)\b").captures(line)?;
        let result = Totals::from_counts(captures[2].parse().ok()?, captures[1].parse().ok()?)?;
        let total = result.executed.checked_add(captures[3].parse().ok()?)?;
        return (total == captures[4].parse::<u64>().ok()?).then_some(result);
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
        let mut result = Totals::default();
        for part in static_re!(r"(\d+)\s+([a-z]+)").captures_iter(&captures[1]) {
            let n = part[1].parse::<u64>().ok()?;
            seen = seen.checked_add(n)?;
            if matches!(&part[2], "passed" | "failed" | "flaky" | "expected") {
                result.executed = result.executed.checked_add(n)?;
                result.failed |= &part[2] == "failed" && n > 0;
            }
        }
        return (seen == total).then_some(result);
    }
    // Playwright prints skip counts separately, followed by the timed pass total.
    if let Some(captures) =
        static_re!(r"^(\d+) passed \(\d+(?:\.\d+)?(?:ms|s|m|h)\)$").captures(line)
    {
        return Totals::from_counts(captures[1].parse().ok()?, 0);
    }
    pytest_totals(line)
}

// pytest (including quiet output). Never count a collection line as execution.
fn pytest_totals(line: &str) -> Option<Totals> {
    let summary = line.trim_matches('=').trim();
    if !summary.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    let body = match summary.split_once(" in ") {
        Some((body, time))
            if static_re!(r"^\d+(?:\.\d+)?s(?: \(\d+:\d+:\d+\))?$").is_match(time) =>
        {
            body
        }
        Some(_) => return None,
        None => summary,
    };
    let mut result = Totals::default();
    let mut saw_cases = false;
    for part in body.split(',') {
        let (n, outcome) = part.trim().split_once(' ')?;
        let n = n.parse::<u64>().ok()?;
        match outcome {
            "passed" | "failed" | "xfailed" | "xpassed" => {
                result.executed = result.executed.checked_add(n)?;
                result.failed |= outcome == "failed" && n > 0;
                saw_cases = true;
            }
            // A bare skip count can be one line of an unfinished runner summary.
            "skipped" => saw_cases |= body != line || body.contains(','),
            "deselected" => saw_cases = true,
            "error" | "errors" if body != summary => {
                result.failed |= n > 0;
            }
            "warning" | "warnings" | "rerun" | "reruns" => {}
            _ => return None,
        }
    }
    // A bare "1 failed" could be arbitrary command output.
    result.failed &= body != summary;
    (saw_cases || result.failed).then_some(result)
}

pub(super) fn pytest_count(line: &str) -> Option<u64> {
    pytest_totals(line).map(|result| result.executed)
}

fn other_runner_totals(line: &str) -> Option<Totals> {
    let trimmed = line.trim();
    if let Some(rest) = trimmed.strip_prefix("collected ") {
        let (count, rest) = rest.split_once(' ')?;
        if matches!(rest.split_whitespace().next(), Some("item" | "items")) {
            return Totals::from_counts(count.parse().ok()?, 0);
        }
    }
    totals(trimmed).or_else(|| Totals::from_counts(parse_go_test_summary_count(trimmed)?, 0))
}

#[cfg(test)]
pub(super) fn other_runner_test_count(line: &str) -> Option<u64> {
    other_runner_totals(line).map(|result| result.executed)
}

fn is_go_listed_symbol(line: &str) -> bool {
    static_re!(r"^(?:Test|Benchmark|Fuzz|Example)\w*$").is_match(line)
}

// A failed Cargo target, a partial nextest run or a Go package failure can
// disprove success without supplying a complete executed case count.
fn failure_summary(line: &str) -> bool {
    if line.starts_with("test result:") {
        return line.contains("FAILED.")
            && super::parse_cargo_target_result(line).is_some_and(|target| target.failed > 0);
    }
    if line.starts_with("Summary [") {
        return static_re!(
            r"^Summary \[[^\]]+\]\s+\d+(?:/\d+)? tests? run:(?:[^,]*,)*\s*[1-9]\d* failed\b"
        )
        .is_match(line);
    }
    line.starts_with("FAIL\t")
        && static_re!(r"^FAIL\t\S+(?:\t\d+(?:\.\d+)?s|\s+\[build failed\])$").is_match(line)
}

fn is_go_listed_stream(lines: &[&str]) -> bool {
    let mut saw_listed_pkg = false;
    for (index, &line) in lines.iter().enumerate() {
        if line.starts_with("=== RUN")
            || line.starts_with("--- PASS:")
            || line.starts_with("--- FAIL:")
            || line.starts_with("--- SKIP:")
        {
            return false;
        }
        if !saw_listed_pkg
            && index > 0
            && parse_go_test_summary_count(line) == Some(1)
            && is_go_listed_symbol(lines[index - 1])
        {
            saw_listed_pkg = true;
        }
    }
    saw_listed_pkg
}

#[derive(Default)]
struct GoPackage<'a> {
    started: u64,
    passed: u64,
    failed: u64,
    skipped: u64,
    empty: bool,
    serial: Option<&'a str>,
    malformed: bool,
}

impl<'a> GoPackage<'a> {
    fn observe(&mut self, line: &'a str) -> bool {
        if let Some(name) = line.strip_prefix("=== RUN ").map(str::trim) {
            // A second top-level RUN while the first is still serial can
            // be a test quoting another test's output. t.Parallel emits PAUSE.
            if let Some((parent, _)) = name.split_once('/') {
                self.malformed |= self.serial.is_some_and(|current| parent != current);
            } else {
                self.malformed |= self.serial.replace(name).is_some();
            }
            self.started += 1;
            return true;
        }
        let name = if let Some(name) = line.strip_prefix("--- PASS: ") {
            self.passed += 1;
            name
        } else if let Some(name) = line.strip_prefix("--- FAIL: ") {
            self.failed += 1;
            name
        } else if let Some(name) = line.strip_prefix("--- SKIP: ") {
            self.skipped += 1;
            name
        } else if let Some(name) = line.strip_prefix("=== PAUSE ") {
            name
        } else {
            return false;
        };
        if name.split_whitespace().next() == self.serial {
            self.serial = None;
        }
        true
    }

    fn inconsistent(&self) -> bool {
        self.malformed
            || self.serial.is_some()
            || (self.started > 0 && self.started != self.passed + self.failed + self.skipped)
    }
}

pub(crate) fn test_evidence(lines: &[&str], has_gap: bool) -> TestEvidence {
    let node = node_tests(lines);
    let go_listed_stream = is_go_listed_stream(lines);
    let mut total = (node.ran || node.zero).then_some(node.executed_count);
    let mut ran = node.ran;
    let mut zero = node.zero;
    let mut other_runner = false;
    let mut incomplete_count = has_gap || node.incomplete || node.possible_files > 0;
    let mut collection = false;
    let mut go = GoPackage::default();
    let mut empty_go_packages = 0;
    let mut nextest_summary = false;
    let mut nextest_failures = None::<u64>;
    let mut duplicate_summary = false;
    let mut go_ambiguous = false;
    let mut check_skips = false;
    let mut reported_failure = node.failed;
    let mut gate = super::node::TapGate::new(false);
    for (index, &line) in lines.iter().enumerate() {
        gate.observe(line);
        if gate.in_tap_yaml() {
            continue;
        }
        // A verbose test can print JSON fixtures. Only parse structured
        // events outside plain-text package runs.
        if go.started == 0
            && let Some(event) = go_test_event(line)
        {
            other_runner = true;
            reported_failure |= matches!(
                event,
                GoTestEvent::Fail { .. } | GoTestEvent::PackageFail { .. }
            );
            match event {
                GoTestEvent::Pass { .. } | GoTestEvent::Fail { .. } => {
                    ran = true;
                    total = Some(total.unwrap_or_default().saturating_add(1));
                }
                GoTestEvent::PackageFail { .. } => {}
                GoTestEvent::Skip { .. } => {
                    check_skips = true;
                    zero = true;
                    total.get_or_insert(0);
                }
                GoTestEvent::Output => {}
            }
            continue;
        }
        if line == "testing: warning: no tests to run" {
            other_runner = true;
            zero = true;
            total.get_or_insert(0);
            go.empty = true;
            continue;
        }
        if go.observe(line) {
            check_skips |= go.skipped > 0;
            other_runner = true;
            continue;
        }
        if line.starts_with("FAIL\t") {
            // A non-verbose failure omits all passing cases. Only a complete
            // verbose package can contribute an exact count on failure.
            let package = std::mem::take(&mut go);
            reported_failure |= failure_summary(line);
            other_runner = true;
            if package.started == 0 || package.failed == 0 || package.inconsistent() {
                incomplete_count = true;
            } else {
                ran = true;
                total = Some(
                    total
                        .unwrap_or_default()
                        .saturating_add(package.passed + package.failed),
                );
            }
            continue;
        }
        if let Some(value) = parse_go_test_summary_count(line) {
            other_runner = true;
            // go test -list prints bare identifiers followed by the same "ok" row
            // as an executed package. Wrappers and GOFLAGS can also request a list.
            let direct_listed = index > 0 && is_go_listed_symbol(lines[index - 1]);
            let package = std::mem::take(&mut go);
            let go_outcomes = package.passed;
            let no_outcomes =
                go_outcomes == 0 && (package.empty || package.skipped > 0 || direct_listed);
            incomplete_count |= package.inconsistent() || package.failed > 0;
            check_skips |= go_outcomes == 0;
            if value == 0 || no_outcomes {
                // Count package rows, not their optional "testing: warning" preambles.
                empty_go_packages += usize::from(line.contains('\t'));
                total.get_or_insert(0);
                zero = true;
                continue;
            }
            if go_listed_stream && go_outcomes == 0 {
                // Without verbose markers, an un-preceded `ok\tpkg` alongside a listed
                // package is indistinguishable between an unmatched package in
                // `go test -list ./...` and a chained non-verbose `go test ./pkg2`.
                go_ambiguous = true;
                incomplete_count = true;
                continue;
            }
            // A Go package summary proves no exact total on its own. Verbose output
            // supplies individual completed cases, including named subtests.
            ran = true;
            incomplete_count |= go_outcomes == 0;
            total = Some(total.unwrap_or_default().saturating_add(go_outcomes));
            continue;
        }
        if line.starts_with("Nextest run ID ") {
            nextest_summary = false;
        }
        if let Some(counts) = nextest_counts(line) {
            // A single nextest invocation has exactly one summary. Even an
            // aligned footer can have been printed inside captured output.
            duplicate_summary |= nextest_summary;
            nextest_summary = true;
            nextest_failures = Some(
                nextest_failures
                    .unwrap_or_default()
                    .saturating_add(counts.failed),
            );
            check_skips |= counts.skipped > 0;
        }
        check_skips |= line.starts_with("SKIP [");
        if line.starts_with("test ") && line.contains("ignored") {
            check_skips |= line.contains(" ... ignored")
                || super::parse_cargo_target_result(line).is_some_and(|target| target.ignored > 0);
        }
        reported_failure |= failure_summary(line);
        if let Some(result) = other_runner_totals(line) {
            reported_failure |= result.failed;
            let n = result.executed;
            other_runner = true;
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
            other_runner = true;
            ran = true;
            incomplete_count = true;
        }
    }
    incomplete_count |= collection || go.passed > 0 || go.started > 0 || duplicate_summary;
    let ran = if ran {
        Some(true)
    } else if zero && !node.incomplete && !go_ambiguous && !collection && !has_gap {
        let mut spec_suites = node.empty_spec_suites;
        let mut tap_suites = node.empty_tap_suites;
        Some(lines.iter().enumerate().any(|(index, line)| {
            if !super::is_unambiguous_test_pass_line(line)
                || parse_go_test_summary_count(line).is_some()
                || super::node::is_empty_file_result(&lines[..=index])
                || matches!(
                    super::node::outcome(line),
                    Some(super::node::Outcome::Skipped(_))
                )
            {
                return false;
            }
            // A suite can pass even when every child was skipped. Discount
            // only reported suites, preserving other runners' pass items.
            if spec_suites > 0 && super::node::is_spec_suite_pass(line) {
                spec_suites -= 1;
                return false;
            }
            if tap_suites > 0 && super::node::tap_item(line, "ok ").is_some() {
                tap_suites -= 1;
                return false;
            }
            // Plain untimed `✔ <text>` stdout (e.g. `✔ helper ready`) in a pure
            // Node zero-test run is not a timed Node spec case or another runner.
            !(node.zero
                && !other_runner
                && line.starts_with("✔ ")
                && !super::node::is_spec_suite_pass(line))
        }))
    } else {
        None
    };
    let count = total.filter(|&n| !incomplete_count && ran == Some(n > 0));
    TestEvidence {
        ran,
        count,
        ambiguous: duplicate_summary || ((node.incomplete || go_ambiguous) && ran.is_none()),
        reported_failure,
        nextest_failures,
        node,
        empty_go_packages,
        check_skips,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_pass_before_empty_node_run_preserves_other_runner_evidence() {
        let mixed = test_evidence(&["ok 1 - smoke", "# tests 0", "# pass 0"], false);
        assert_eq!(mixed.ran, Some(true));
        assert_eq!(mixed.count, None);
    }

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

    #[test]
    fn go_package_failures_finalize_their_own_verbose_counts() {
        let lines = [
            "=== RUN   TestPass",
            "--- PASS: TestPass (0.00s)",
            "=== RUN   TestBad",
            "--- FAIL: TestBad (0.00s)",
            "FAIL",
            "FAIL\tdemo/first\t0.01s",
            "=== RUN   TestOther",
            "--- PASS: TestOther (0.00s)",
            "PASS",
            "ok  \tdemo/second\t0.01s",
        ];
        assert_eq!(test_evidence(&lines[..6], false).count, Some(2));
        let all = test_evidence(&lines, false);
        assert!(all.reported_failure && !all.ambiguous);
        assert_eq!(all.count, Some(3));
        // Non-verbose package failures omit all passing cases.
        assert_eq!(test_evidence(&lines[3..], false).count, None);
    }

    #[test]
    fn node_test_counts_include_failed_cases_and_exclude_cancellations() {
        let before = test_evidence(
            &[
                "✖ left (1ms)",
                "✖ right (1ms)",
                "ℹ tests 2",
                "ℹ suites 0",
                "ℹ pass 0",
                "ℹ fail 2",
                "ℹ cancelled 0",
                "ℹ skipped 0",
                "ℹ todo 0",
            ],
            false,
        );
        assert_eq!(before.ran, Some(true));
        assert_eq!(before.count, Some(2));

        let after = test_evidence(
            &[
                "✔ left (1ms)",
                "ℹ tests 2",
                "ℹ suites 0",
                "ℹ pass 1",
                "ℹ fail 0",
                "ℹ cancelled 1",
                "ℹ skipped 0",
                "ℹ todo 0",
            ],
            false,
        );
        assert_eq!(after.ran, Some(true));
        assert_eq!(after.count, Some(1));
        assert_eq!(after.node.cancelled, 1);
    }

    #[test]
    fn go_multi_package_listing_without_exec_markers_marks_unpreceded_packages_ambiguous() {
        let first_unmatched = test_evidence(
            &[
                "ok  \texample.org/pkg1\t0.002s",
                "TestFoo",
                "ok  \texample.org/pkg2\t0.003s",
            ],
            false,
        );
        assert_eq!(first_unmatched.ran, None);
        assert_eq!(first_unmatched.count, None);
        assert!(first_unmatched.ambiguous);
        assert_eq!(first_unmatched.empty_go_packages, 1);

        let second_unmatched = test_evidence(
            &[
                "TestFoo",
                "ok  \texample.org/pkg1\t0.002s",
                "ok  \texample.org/pkg2\t0.003s",
            ],
            false,
        );
        assert_eq!(second_unmatched.ran, None);
        assert_eq!(second_unmatched.count, None);
        assert!(second_unmatched.ambiguous);
        assert_eq!(second_unmatched.empty_go_packages, 1);

        let all_listed = test_evidence(
            &[
                "TestA",
                "ok  \texample.org/pkg1\t0.002s",
                "TestB",
                "ok  \texample.org/pkg2\t0.003s",
            ],
            false,
        );
        assert_eq!(all_listed.ran, Some(false));
        assert_eq!(all_listed.count, Some(0));
        assert!(!all_listed.ambiguous);
        assert_eq!(all_listed.empty_go_packages, 2);

        let listed_then_ran = test_evidence(
            &[
                "TestFoo",
                "ok  \texample.org/pkg1\t0.002s",
                "=== RUN   TestBar",
                "--- PASS: TestBar (0.01s)",
                "ok  \texample.org/pkg2\t0.003s",
            ],
            false,
        );
        assert_eq!(listed_then_ran.ran, Some(true));
        assert_eq!(listed_then_ran.count, Some(1));
        assert!(!listed_then_ran.ambiguous);
        assert_eq!(listed_then_ran.empty_go_packages, 1);
    }

    #[test]
    fn all_skipped_node_spec_suite_ignores_plain_checkmark_stdout_and_discounts_only_timed_suites()
    {
        let skipped_with_helper = test_evidence(
            &[
                "✔ helper ready",
                "▶ suite",
                "﹣ broken (0.2ms) # SKIP",
                "✔ suite (1ms)",
                "ℹ tests 1",
                "ℹ suites 1",
                "ℹ pass 0",
                "ℹ fail 0",
                "ℹ cancelled 0",
                "ℹ skipped 1",
                "ℹ todo 0",
            ],
            false,
        );
        assert_eq!(skipped_with_helper.ran, Some(false));
        assert_eq!(skipped_with_helper.count, Some(0));

        let extra_timed_case = test_evidence(
            &[
                "✔ helper ready",
                "✔ real_case (0.4ms)",
                "﹣ broken (0.2ms) # SKIP",
                "✔ suite (1ms)",
                "ℹ tests 1",
                "ℹ suites 1",
                "ℹ pass 0",
                "ℹ fail 0",
                "ℹ skipped 1",
                "ℹ todo 0",
            ],
            false,
        );
        assert_eq!(extra_timed_case.ran, Some(true));

        let vitest_item_with_empty_node =
            test_evidence(&["✓ src/math.test.ts (2 tests) 10ms", "# tests 0"], false);
        assert_eq!(vitest_item_with_empty_node.ran, Some(true));
    }
}
