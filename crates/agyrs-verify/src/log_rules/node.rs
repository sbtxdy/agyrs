//! Count actual Node.js test outcomes across TAP and spec output.
use super::{OnceLock, Regex};

#[derive(Default, Debug, Clone, Copy)]
pub(crate) struct NodeTests {
    pub ran: bool,
    pub failed: bool,
    pub zero: bool,
    pub empty_spec_suites: u64,
    pub empty_tap_suites: u64,
    pub incomplete: bool,
    pub total: u64,
    pub suites: u64,
    pub spec_tests_only: bool,
    pub executed_count: u64,
    pub passed_count: Option<u64>,
    pub skipped: u64,
    pub cancelled: u64,
    pub empty_files: u64,
    pub possible_files: u64,
}

// Node wraps a file with no matching tests in a successful TAP item.
// Only discount the item paired with the empty plan and matching label.
pub(super) fn is_empty_file_result(lines: &[&str]) -> bool {
    let [.., "1..0", subtest, item] = lines else {
        return false;
    };
    tap_item(item, "ok ").is_some_and(|name| subtest.strip_prefix("# Subtest: ") == Some(name))
}

pub(crate) fn tap_item<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    let (number, name) = line.strip_prefix(prefix)?.split_once(" - ")?;
    number.parse::<u64>().ok()?;
    Some(name)
}

pub(super) fn is_spec_suite_pass(line: &str) -> bool {
    line.starts_with("✔ ") && static_re!(r"^✔ .+ \([0-9.]+m?s\)$").is_match(line)
}

fn is_tap_plan(line: &str) -> bool {
    line.strip_prefix("1..")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

fn is_tap_frame(line: &str) -> bool {
    line.starts_with("TAP version ") || line.starts_with("# Subtest:") || is_tap_plan(line)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome<'a> {
    Failed(&'a str),
    Skipped(&'a str),
}

fn tap_outcome(line: &str) -> Option<Outcome<'_>> {
    let name = tap_item(line, "ok ").or_else(|| tap_item(line, "not ok "))?;
    for (idx, _) in name.match_indices(" # ") {
        let directive = &name[idx + " # ".len()..];
        if directive.split_whitespace().next().is_some_and(|word| {
            word.eq_ignore_ascii_case("SKIP") || word.eq_ignore_ascii_case("TODO")
        }) {
            return Some(Outcome::Skipped(&name[..idx]));
        }
    }
    line.starts_with("not ok ").then_some(Outcome::Failed(name))
}

fn spec_outcome(line: &str) -> Option<Outcome<'_>> {
    let (symbol, body) = line.split_once(' ')?;
    if !matches!(symbol, "✖" | "﹣" | "✔" | "⚠") || (symbol == "✔" && !body.contains(" # "))
    {
        return None;
    }
    let captures = static_re!(r"^(.+?) \([0-9.]+m?s\)(?: # (.*))?$").captures(body)?;
    let name = captures.get(1)?.as_str();
    match symbol {
        "﹣" | "⚠" => Some(Outcome::Skipped(name)),
        _ if captures.get(2).is_some() => Some(Outcome::Skipped(name)),
        "✖" => Some(Outcome::Failed(name)),
        _ => None,
    }
}

// TAP sequence numbers and spec durations change between runs. A skipped case
// must match its earlier failure even when other cases were added or reordered.
pub(crate) fn outcome(line: &str) -> Option<Outcome<'_>> {
    tap_outcome(line).or_else(|| spec_outcome(line))
}

fn parse_summary_count<'a>(line: &'a str, prefix: &str) -> Option<(&'a str, u64)> {
    let (key, count) = line.strip_prefix(prefix)?.split_once(' ')?;
    let count = count.parse().ok()?;
    matches!(
        key,
        "tests" | "suites" | "pass" | "fail" | "cancelled" | "skipped" | "todo"
    )
    .then_some((key, count))
}

pub(crate) fn spec_summary_count(line: &str) -> Option<(&str, u64)> {
    parse_summary_count(line, "ℹ ")
}

fn tap_summary_count(line: &str) -> Option<(&str, u64)> {
    parse_summary_count(line, "# ")
}

pub(crate) fn summary_count(line: &str) -> Option<(&str, u64)> {
    tap_summary_count(line).or_else(|| spec_summary_count(line))
}

/// Tracks Node spec's trailing `✖ failing tests:` recap section so repeated
/// `⚠` / `✖` items after `test at <file>:<line>:<col>` are not double-counted.
#[derive(Default, Debug, Clone, Copy)]
pub(crate) struct SpecRecap {
    in_recap: bool,
    expect_item: bool,
    saw_test_at: bool,
}

impl SpecRecap {
    pub(crate) fn is_duplicate_outcome(&mut self, line: &str) -> bool {
        if line.eq_ignore_ascii_case("✖ failing tests:") {
            self.in_recap = true;
            self.expect_item = true;
            self.saw_test_at = false;
            return false;
        }
        if !self.in_recap || line.is_empty() {
            return false;
        }
        if line.starts_with("test at ") {
            self.expect_item = true;
            self.saw_test_at = true;
            return false;
        }
        if summary_count(line).is_some()
            || line.starts_with("ℹ duration_ms ")
            || is_spec_suite_pass(line)
            || line.starts_with("▶ ")
            || is_tap_frame(line)
        {
            self.in_recap = false;
            self.expect_item = false;
            return false;
        }
        if let Some(out) = spec_outcome(line) {
            if line.starts_with("﹣ ") || line.starts_with("✔ ") {
                self.in_recap = false;
                self.expect_item = false;
                return false;
            }
            if self.expect_item || !self.saw_test_at {
                self.expect_item = false;
                return matches!(out, Outcome::Skipped(_) | Outcome::Failed(_));
            }
            self.in_recap = false;
        }
        false
    }
}

/// Isolates TAP items and `#` summaries from unescaped `console.log` stdout in
/// pure `spec` runs, while preserving standalone TAP snippets and `tap && spec`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TapGate {
    has_spec_summary: bool,
    tap_active: bool,
    in_tap_summary: bool,
    in_tap_yaml: bool,
    tap_item_pending: bool,
}

impl TapGate {
    pub(crate) fn new(has_spec_summary: bool) -> Self {
        Self {
            has_spec_summary,
            tap_active: false,
            in_tap_summary: false,
            in_tap_yaml: false,
            tap_item_pending: false,
        }
    }

    pub(crate) fn observe(&mut self, line: &str) {
        if self.in_tap_yaml {
            if line == "..." {
                self.in_tap_yaml = false;
            }
            return;
        }
        if self.tap_item_pending {
            self.tap_item_pending = false;
            if line == "---" {
                self.in_tap_yaml = true;
                return;
            }
        }
        self.tap_item_pending = self.allows_tap()
            && (tap_item(line, "ok ").is_some() || tap_item(line, "not ok ").is_some());
        if !self.has_spec_summary {
            return;
        }
        if is_tap_frame(line) {
            self.tap_active = true;
            self.in_tap_summary = false;
            return;
        }
        if !self.tap_active {
            return;
        }
        if line.starts_with("# duration_ms ") {
            self.tap_active = false;
            self.in_tap_summary = false;
        } else if let Some((key, _)) = tap_summary_count(line) {
            if self.in_tap_summary && key == "tests" {
                self.tap_active = false;
                self.in_tap_summary = false;
            } else if key == "tests" {
                self.in_tap_summary = true;
            }
        } else if self.in_tap_summary
            || spec_summary_count(line).is_some()
            || line.starts_with("ℹ duration_ms ")
            || is_spec_suite_pass(line)
            || spec_outcome(line).is_some()
            || line.starts_with("▶ ")
            || line.eq_ignore_ascii_case("✖ failing tests:")
        {
            self.tap_active = false;
            self.in_tap_summary = false;
        }
    }

    pub(crate) fn allows_tap(&self) -> bool {
        !self.has_spec_summary || self.tap_active
    }

    pub(crate) fn in_tap_yaml(&self) -> bool {
        self.in_tap_yaml
    }

    /// Call after handling SKIP/TODO, which can also be printed as successes.
    pub(crate) fn passed_case<'a>(&self, line: &'a str) -> Option<&'a str> {
        if self.in_tap_yaml {
            return None;
        }
        if self.allows_tap()
            && let Some(name) = tap_item(line, "ok ")
        {
            return Some(name);
        }
        let body = line.strip_prefix("✔ ")?;
        static_re!(r"^(.+) \([0-9.]+m?s\)$")
            .captures(body)?
            .get(1)
            .map(|m| m.as_str())
    }

    pub(crate) fn outcome<'a>(&self, line: &'a str) -> Option<Outcome<'a>> {
        if self.allows_tap() {
            outcome(line)
        } else {
            spec_outcome(line)
        }
    }
}

// A file that never loads node:test does not emit a 1..0 plan. Its
// timed result is indistinguishable from a case named after the file.
// A bare TAP label, without Node's timing record, is not enough.
fn possible_file_result(lines: &[&str], index: usize, allow_tap: bool) -> bool {
    let line = lines[index];
    if line.starts_with("✔ ") {
        return static_re!(r"^✔ .+\.[cm]?[jt]sx? \([0-9.]+m?s\)$").is_match(line);
    }
    if !allow_tap {
        return false;
    }
    let Some(name) = tap_item(line, "ok ") else {
        return false;
    };
    index > 0
        && lines[index - 1].strip_prefix("# Subtest: ") == Some(name)
        && static_re!(r"\.[cm]?[jt]sx?$").is_match(name)
        && matches!(&lines[index + 1..], ["---", duration, ..] if duration.starts_with("duration_ms: "))
}

pub(crate) fn node_tests(lines: &[&str]) -> NodeTests {
    let mut result = NodeTests::default();
    let mut files = 0u64;
    let mut possible_files = 0u64;
    let mut skip_items = 0;
    let mut spec_tests_only = true;
    let has_spec_summary = lines.iter().any(|line| spec_summary_count(line).is_some());
    let mut gate = TapGate::new(has_spec_summary);
    let mut recap = SpecRecap::default();
    let mut before_plan = false;
    for (index, &line) in lines.iter().enumerate() {
        gate.observe(line);
        if gate.in_tap_yaml() || recap.is_duplicate_outcome(line) {
            continue;
        }
        // Before the TAP plan, "# tests" can be stdout from a passing test.
        // Keep accepting standalone footer fragments without a version or plan.
        if line.starts_with("TAP version ") {
            before_plan = lines[index + 1..]
                .iter()
                .take_while(|l| !l.starts_with("TAP version "))
                .any(|l| is_tap_plan(l));
        } else if before_plan && is_tap_plan(line) {
            before_plan = false;
        }
        // describe.skip emits a skipped suite even when the case footer says "skipped 0".
        if (line.starts_with("﹣ ") || line.starts_with("⚠ ") || line.contains(" # "))
            && matches!(gate.outcome(line), Some(Outcome::Skipped(_)))
        {
            skip_items += 1;
        }
        if gate.allows_tap() && is_empty_file_result(&lines[..=index]) {
            files += 1;
        } else if possible_file_result(lines, index, gate.allows_tap()) {
            possible_files += 1;
        }
        let (is_spec, total) = if let Some(("tests", total)) = spec_summary_count(line) {
            (true, total)
        } else if !before_plan
            && gate.allows_tap()
            && let Some(("tests", total)) = tap_summary_count(line)
        {
            (false, total)
        } else {
            continue;
        };
        let next_summary: fn(&str) -> Option<(&str, u64)> = if is_spec {
            spec_summary_count
        } else {
            tap_summary_count
        };
        let mut suites = None;
        let mut pass = None;
        let mut fail = None;
        let mut skipped = None;
        let mut cancelled = None;
        let mut todo = None;
        for (key, count) in lines[index + 1..].iter().map_while(|l| next_summary(l)) {
            match key {
                "tests" => break,
                "suites" => suites = Some(count),
                "pass" if count <= total => pass = Some(count),
                "fail" if count <= total => fail = Some(count),
                "skipped" => skipped = Some(count),
                "cancelled" => cancelled = Some(count),
                "todo" => todo = Some(count),
                _ => {}
            }
        }
        if is_spec {
            // Only explicit zeroes in every spec footer exclude describe().
            spec_tests_only &= suites == Some(0);
            result.spec_tests_only = spec_tests_only;
        }
        let suites = suites.unwrap_or_default();
        let passed = pass.unwrap_or_default();
        let placeholders = std::mem::take(&mut files).min(passed);
        let uncertain = std::mem::take(&mut possible_files).min(passed - placeholders);
        let confirmed = passed - placeholders - uncertain;
        let excluded = skipped
            .unwrap_or_default()
            .saturating_add(todo.unwrap_or_default());
        let ran = confirmed > 0 || fail.is_some_and(|n| n > 0);
        // Only a complete skip/todo footer establishes zero. An interrupted
        // discovery line alone cannot certify either a run or an empty suite.
        let zero = placeholders == total
            || (pass == Some(placeholders)
                && fail == Some(0)
                && skipped.is_some()
                && todo.is_some()
                && excluded == total - placeholders);
        result.ran |= ran;
        result.failed |= fail.is_some_and(|n| n > 0);
        if zero {
            result.zero = true;
            if is_spec {
                result.empty_spec_suites = result.empty_spec_suites.saturating_add(suites);
            } else {
                result.empty_tap_suites = result.empty_tap_suites.saturating_add(suites);
            }
        }
        result.incomplete |= !ran && !zero;
        result.total = result.total.saturating_add(total - placeholders);
        result.suites = result.suites.saturating_add(suites);
        result.executed_count = result
            .executed_count
            .saturating_add(confirmed.saturating_add(fail.unwrap_or_default()));
        result.skipped = result.skipped.saturating_add(excluded);
        result.cancelled = result
            .cancelled
            .saturating_add(cancelled.unwrap_or_default());
        result.empty_files += placeholders;
        result.possible_files += uncertain;
        if passed > 0 || zero {
            result.passed_count = Some(
                result
                    .passed_count
                    .unwrap_or_default()
                    .saturating_add(confirmed),
            );
        }
    }
    result.skipped = result.skipped.max(skip_items);
    result.incomplete |= skip_items > 0 && !result.ran && !result.zero;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spec_failed_todo_warning_and_failing_tests_recap_count_once() {
        assert_eq!(
            outcome("⚠ todofail (0.1035ms) # TODO"),
            Some(Outcome::Skipped("todofail"))
        );
        assert_eq!(
            outcome("⚠ todofail_reason (0.0397ms) # later"),
            Some(Outcome::Skipped("todofail_reason"))
        );

        let lines = [
            "✔ pass1 (0.3921ms)",
            "⚠ todofail (0.1035ms) # TODO",
            "⚠ todofail_reason (0.0397ms) # later",
            "ℹ tests 3",
            "ℹ suites 0",
            "ℹ pass 1",
            "ℹ fail 0",
            "ℹ cancelled 0",
            "ℹ skipped 0",
            "ℹ todo 2",
            "ℹ duration_ms 48.6418",
            "✖ failing tests:",
            "test at C:\\tmp\\probe.mjs:3:1",
            "⚠ todofail (0.1035ms) # TODO",
            "Error: boom",
            "at TestContext.<anonymous> (file:///C:/tmp/probe.mjs:3:48)",
            "test at C:\\tmp\\probe.mjs:4:1",
            "⚠ todofail_reason (0.0397ms) # later",
            "Error: boom2",
        ];
        let stats = node_tests(&lines);
        assert!(stats.ran);
        assert!(!stats.incomplete);
        assert_eq!(stats.passed_count, Some(1));
        assert_eq!(stats.skipped, 2);

        let describe_skip_and_todo = [
            "✔ pass1 (0.3921ms)",
            "﹣ skipped_suite (0.0672ms) # SKIP",
            "⚠ todofail (0.1035ms) # TODO",
            "ℹ tests 2",
            "ℹ suites 1",
            "ℹ pass 1",
            "ℹ fail 0",
            "ℹ cancelled 0",
            "ℹ skipped 0",
            "ℹ todo 1",
            "ℹ duration_ms 40.0",
            "✖ failing tests:",
            "test at C:\\tmp\\probe.mjs:3:1",
            "⚠ todofail (0.1035ms) # TODO",
            "Error: boom",
        ];
        let combined = node_tests(&describe_skip_and_todo);
        assert!(combined.ran);
        assert!(!combined.incomplete);
        assert_eq!(combined.skipped, 2);

        // A second sequential spec run starting directly with `⚠` exits the prior recap.
        let sequential = [
            "⚠ first_todo (0.1ms) # TODO",
            "ℹ tests 1",
            "ℹ suites 0",
            "ℹ pass 0",
            "ℹ fail 0",
            "ℹ skipped 0",
            "ℹ todo 1",
            "✖ failing tests:",
            "test at a.mjs:1:1",
            "⚠ first_todo (0.1ms) # TODO",
            "Error: boom1",
            "⚠ second_todo (0.1ms) # TODO",
            "ℹ tests 1",
            "ℹ suites 0",
            "ℹ pass 0",
            "ℹ fail 0",
            "ℹ skipped 0",
            "ℹ todo 1",
            "✖ failing tests:",
            "test at b.mjs:1:1",
            "⚠ second_todo (0.1ms) # TODO",
            "Error: boom2",
        ];
        let seq_stats = node_tests(&sequential);
        assert!(seq_stats.zero);
        assert!(!seq_stats.ran);
        assert_eq!(seq_stats.skipped, 2);
    }

    #[test]
    fn spec_mode_ignores_unescaped_stdout_tap_injection_while_preserving_tap_and_mixed() {
        let injected_spec = [
            "# tests 99",
            "# pass 99",
            "# fail 0",
            "ok 1 - prev # SKIP",
            "✔ log_inject (0.3768ms)",
            "ℹ tests 1",
            "ℹ suites 0",
            "ℹ pass 1",
            "ℹ fail 0",
            "ℹ cancelled 0",
            "ℹ skipped 0",
            "ℹ todo 0",
            "ℹ duration_ms 42.3",
        ];
        let stats = node_tests(&injected_spec);
        assert!(stats.ran);
        assert!(!stats.incomplete);
        assert_eq!(stats.total, 1);
        assert_eq!(stats.passed_count, Some(1));
        assert_eq!(stats.skipped, 0);

        let minimal_tap = [
            "ok 1 - prev # SKIP",
            "# tests 1",
            "# pass 0",
            "# fail 0",
            "# skipped 1",
            "# todo 0",
        ];
        let tap_stats = node_tests(&minimal_tap);
        assert!(tap_stats.zero);
        assert!(!tap_stats.ran);
        assert_eq!(tap_stats.skipped, 1);

        let tap_then_spec = [
            "TAP version 13",
            "# Subtest: tap_ok",
            "ok 1 - tap_ok",
            "# Subtest: tap_skip",
            "ok 2 - tap_skip # SKIP",
            "1..2",
            "# tests 2",
            "# suites 0",
            "# pass 1",
            "# fail 0",
            "# skipped 1",
            "# todo 0",
            "# duration_ms 20.0",
            "# tests 99",
            "# pass 99",
            "ok 1 - injected # SKIP",
            "✔ spec_ok (0.4ms)",
            "﹣ spec_skip (0.1ms) # SKIP",
            "ℹ tests 2",
            "ℹ suites 0",
            "ℹ pass 1",
            "ℹ fail 0",
            "ℹ skipped 1",
            "ℹ todo 0",
            "ℹ duration_ms 15.0",
        ];
        let mixed = node_tests(&tap_then_spec);
        assert!(mixed.ran);
        assert!(!mixed.incomplete);
        assert_eq!(mixed.total, 4);
        assert_eq!(mixed.passed_count, Some(2));
        assert_eq!(mixed.skipped, 2);
    }

    #[test]
    fn spec_outcome_keeps_durations_in_names_and_discards_them_in_skip_reasons() {
        assert_eq!(
            outcome("﹣ smoke (0.4678ms) # waiting (2ms)"),
            Some(Outcome::Skipped("smoke"))
        );
        assert_eq!(
            outcome("✖ smoke (2ms) (0.4678ms)"),
            Some(Outcome::Failed("smoke (2ms)"))
        );
    }

    #[test]
    fn tap_outcome_handles_case_insensitive_directives_and_hash_in_names() {
        assert_eq!(
            outcome("ok 1 - suite # 1 # SKIP"),
            Some(Outcome::Skipped("suite # 1"))
        );
        assert_eq!(
            outcome("not ok 1 - suite # 1"),
            Some(Outcome::Failed("suite # 1"))
        );
        assert_eq!(outcome("ok 1 - a # skip"), Some(Outcome::Skipped("a")));
        assert_eq!(outcome("not ok 1 - a # todo"), Some(Outcome::Skipped("a")));
        assert_eq!(
            outcome("ok 1 - a # SKIP reason # extra"),
            Some(Outcome::Skipped("a"))
        );
        assert_eq!(outcome("ok 1 - suite # 1"), None);
    }
}
