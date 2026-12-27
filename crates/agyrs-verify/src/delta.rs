use crate::ExecutedVerify;
use crate::log_rules::node::{self, Outcome, SpecRecap, TapGate};
use agyrs_core::rev::sha256_hex;
use regex::Regex;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

mod go;
mod labels;
mod node_failures;
mod outcomes;

pub use labels::safe_error_labels;
use labels::stable_text;
pub use outcomes::{TestOutcomes, skipped_state};

/// Bump when diagnostic extraction or normalization changes stored identities.
/// Version zero is reserved for records written before versioning.
pub const FINGERPRINT_VERSION: u32 = 5;

static ANSI: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\x1b\[[0-9;]*[mK]").expect("ANSI"));
static POSITION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(\.[a-z0-9_+-]+)(?::\d+(?::\d+)?|\(\d+(?:,\d+)?\))|, line \d+| \(line \d+\)")
        .expect("position")
});
static DOCTEST_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r" \(line \d+\)( - (?:compile fail|no run|should panic|\S+))?$")
        .expect("doctest line")
});
static DIAGNOSTIC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|:\s+|\)\s*)(?:fatal )?error(?:\[\w+\]| [a-z]+\d+)?:\s*\S|^(?:[\w.]+(?:Error|Exception):|E\s{2,}(?:assert |\w*Error:)|not ok \d+ - )").expect("diagnostic")
});
static TEST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:test (.+?) \.\.\. FAILED|(.+?) --- FAILED|(?:FAILED|FAIL|--- FAIL:)\s+(\S+)|(.+?::\S+) FAILED)\s*",
    )
    .expect("test failure")
});

fn runner_diagnostic(line: &str) -> bool {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(?:^\s*\d+:\d+\s+error\s+.+\s+[a-z0-9-]+$|^.+:\d+:\d+:\s*(?:F|E|W|I|UP|B|RUF|PLC|PLE|PLW|PLR|PYI|ANN|ARG|S)\d{2,5}\b|^.+:\d+:\d+\s*-\s*(?:error|warning):|^Failed\s+.+\.(?:cs|fs|vb|dll)\b|^\[-\]\s+.+)")
            .expect("runner diagnostic")
    });
    RE.is_match(line)
}

#[derive(Debug)]
pub struct Observation {
    pub fingerprints: BTreeSet<String>,
    pub outcomes: TestOutcomes,
    pub status: &'static str,
    pub tests: &'static str,
    pub test_count: Option<u64>,
    pub error_labels: Vec<String>,
}

const MAX_IDENTITIES: usize = 256;
const MAX_ERROR_LABELS: usize = 5;

fn fingerprint(raw: &str) -> String {
    // Already parsed identities contain no timestamps or durations. Crate,
    // package, and case names that happen to resemble hex tokens must remain exact.
    if raw.starts_with("test cargo:")
        || raw.starts_with("test node:")
        || raw.starts_with("test go:")
        || raw.starts_with("nextest ")
    {
        return sha256_hex(raw.as_bytes());
    }
    let stable = stable_text(raw);
    let normalized = POSITION.replace_all(&stable, "$1");
    sha256_hex(normalized.as_bytes())
}

fn normalize_cargo_doctest_name(name: &str) -> Cow<'_, str> {
    DOCTEST_LINE.replace(name, "$1")
}

impl Observation {
    fn has_identity_space(&mut self) -> bool {
        if self.fingerprints.len() + self.outcomes.skipped.len() < MAX_IDENTITIES {
            return true;
        }
        if self.status != "truncated" {
            self.status = "incomplete";
        }
        false
    }

    fn record_skip(&mut self, id: String) -> bool {
        self.outcomes.skipped.contains(&id)
            || (self.has_identity_space() && self.outcomes.skipped.insert(id))
    }

    fn record_diagnostic(
        &mut self,
        samples: &mut Option<&mut Vec<String>>,
        diagnostic: &str,
    ) -> bool {
        let identity = fingerprint(diagnostic);
        if self.fingerprints.contains(&identity) {
            return true;
        }
        if !self.has_identity_space() {
            return false;
        }
        let label = labels::label(diagnostic, &identity);
        if diagnostic.starts_with("test ") {
            self.outcomes.mark_test(&identity);
        } else if label.starts_with("pester:") || label.starts_with("dotnet-test:") {
            self.outcomes.record_runner_test_failure(identity.clone());
        }
        if self.error_labels.len() < MAX_ERROR_LABELS {
            self.error_labels.push(label);
        }
        if let Some(out) = samples.as_deref_mut()
            && out.len() < 8
        {
            out.push(diagnostic.trim().chars().take(320).collect());
        }
        self.fingerprints.insert(identity);
        true
    }
}

/// Use the primary span, not Cargo's (often multiline) rendered ANSI diagnostic.
fn cargo_error(line: &str) -> Option<String> {
    if !line.starts_with('{') || !line.contains("compiler-message") {
        return None;
    }
    let event: serde_json::Value = serde_json::from_str(line).ok()?;
    let message = &event["message"];
    if event["reason"] != "compiler-message" || message["level"] != "error" {
        return None;
    }
    let code = message["code"]["code"]
        .as_str()
        .map(|c| format!("[{c}]"))
        .unwrap_or_default();
    let mut text = format!("error{code}: {}", message["message"].as_str()?);
    if let Some(span) = message["spans"]
        .as_array()?
        .iter()
        .find(|span| span["is_primary"] == true)
    {
        text.push_str(&format!(
            " --> {}:{}:{}",
            span["file_name"].as_str()?,
            span["line_start"].as_u64()?,
            span["column_start"].as_u64()?
        ));
    }
    Some(text)
}

fn visible_line(raw: &str) -> Cow<'_, str> {
    if raw.contains('\r') {
        // Match the frame used by the summary after a progress redraw.
        Cow::Owned(crate::log_rules::normalize_terminal_output(raw))
    } else {
        ANSI.replace_all(raw, "")
    }
}

fn cargo_test_target(raw: &str) -> Option<String> {
    if raw.len() > 4096 || !raw.contains("to rerun pass") {
        return None;
    }
    let clean = visible_line(raw.trim());
    let selector = clean
        .strip_prefix("error: test failed, to rerun pass `")
        .or_else(|| clean.strip_prefix("error: doctest failed, to rerun pass `"))?
        .strip_suffix('`')?;
    selector.starts_with('-').then(|| selector.to_owned())
}

fn cargo_target_recap(line: &str) -> bool {
    line.strip_prefix("error: ")
        .and_then(|text| text.split_once(' '))
        .is_some_and(|(count, suffix)| {
            count.parse::<u64>().is_ok() && matches!(suffix, "target failed:" | "targets failed:")
        })
}

fn cargo_running_target(source: &str) -> Option<String> {
    let source = source.replace('\\', "/");
    if source == "unittests src/lib.rs" {
        return Some("lib".into());
    }
    let relative = source.strip_prefix("tests/")?;
    let file = relative.rsplit('/').next()?;
    let name = file.strip_suffix(".rs")?;
    (!name.is_empty() && !relative.contains('/')).then(|| format!("test:{name}"))
}

fn cargo_run_targets(stderr: &str) -> (Vec<Option<String>>, BTreeSet<String>) {
    let mut targets = Vec::new();
    let mut docs = BTreeMap::new();
    let mut duplicates = BTreeSet::new();
    for raw in stderr.lines() {
        let line = visible_line(raw.trim());
        let line = line.trim();
        if let Some(source) = line.strip_prefix("Running ") {
            // Verbose Cargo emits backtick-quoted compiler, build-script and
            // executable invocations. Only source headers identify test targets.
            let path = source.split_once(" (").map_or(source, |(path, _)| path);
            if !source.starts_with('`') && path.ends_with(".rs") {
                targets.push(cargo_running_target(path));
            }
        } else if let Some(package) = line.strip_prefix("Doc-tests ") {
            // Multiple packages can use the same library name and source path.
            // Keep every slot in order, but trust neither package's pass or skip.
            let name = package.trim().replace('-', "_");
            if let Some(previous) = docs.insert(name.clone(), targets.len()) {
                duplicates.insert(name);
                targets[previous] = None;
                targets.push(None);
            } else {
                targets.push(Some(format!("doctest:{name}")));
            }
        }
    }
    (targets, duplicates)
}

fn build_failure_diagnostic(line: &str) -> bool {
    if line == "error: test run failed"
        || line.starts_with("error: test failed, to rerun pass `")
        || line.starts_with("error: doctest failed, to rerun pass `")
    {
        return false;
    }
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)^(?:error\[[a-z0-9]+\]:\s*\S|.*\.(?:rs|go|c|cc|cpp|cxx|h|hpp|ts|tsx|js|jsx|cs|fs|vb|java|swift):\d+(?::\d+)?(?:\s*-\s*|:\s*)error(?:\[[^\]]+\])?:\s*\S|.*\.(?:ts|tsx|js|cs)\(\d+,\d+\):\s*error(?:\[[^\]]+\])?:|.*\berror TS\d{4}:|.*\berror CS\d{4}:|.*\.go:\d+(?::\d+)?:\s*(?:undefined|cannot use|syntax error|too many arguments)\b|^FAIL\s+\S+\s+\[build failed\])",
        )
        .expect("build failure diagnostic")
    });
    RE.is_match(line)
}

fn node_diagnostic(name: &str) -> String {
    format!("test node:{name}")
}

pub fn observe(executed: &ExecutedVerify, truncated: bool) -> Observation {
    collect(executed, truncated, None)
}

/// Samples are produced from this live capture only. Persisted fingerprints carry no text.
pub fn observe_with_samples(
    executed: &ExecutedVerify,
    truncated: bool,
) -> (Observation, Vec<String>) {
    let mut samples = Vec::new();
    let observation = collect(executed, truncated, Some(&mut samples));
    (observation, samples)
}

fn collect(
    executed: &ExecutedVerify,
    truncated: bool,
    mut samples: Option<&mut Vec<String>>,
) -> Observation {
    let output = &executed.output;
    let streams = [&output.stdout, &output.stderr];
    let truncated = truncated || streams.iter().any(|text| text.contains("...[truncated "));
    let mut result = Observation {
        fingerprints: BTreeSet::new(),
        outcomes: TestOutcomes::default(),
        tests: executed.tests_status(truncated),
        test_count: None,
        error_labels: Vec::new(),
        status: if output.timed_out {
            "timeout"
        } else if output.error.is_some() || matches!(output.exit_code, None | Some(126 | 127)) {
            "run_failed"
        } else if truncated {
            "truncated"
        } else if executed.passed {
            "passed"
        } else {
            "failed"
        },
    };
    if result.status == "run_failed" {
        result.tests = "not_run";
    }
    // A pipeline may return the last command's success even when the runner
    // reports failures. Keep its diagnostics without certifying a comparison.
    let masked_failure = result.status == "passed" && executed.prepared.tests.reported_failure;
    if result.status == "passed" {
        let tests = executed.prepared.tests;
        if tests.ambiguous || masked_failure {
            result.status = "incomplete";
        } else {
            result.test_count = tests.count;
        }
    }
    let collect_errors = result.status == "failed"
        || masked_failure
        || (samples.is_some() && result.status == "truncated");
    let expected_skips = executed.prepared.tests.node.skipped;
    let check_skips = expected_skips > 0 || executed.prepared.tests.check_skips;
    let check_cancellations = executed.prepared.tests.node.cancelled > 0;
    let collect_passes = result.test_count.is_some_and(|n| n > 0);
    if !collect_errors
        && !(result.status == "passed" && result.tests != "zero" && (check_skips || collect_passes))
        && !check_cancellations
    {
        return result;
    }
    // Libtest prints cases to stdout. Cargo's stderr rerun selectors identify
    // the failed targets in the same order, including --quiet and --no-fail-fast.
    const MAX_LINES: usize = 100_000;
    let has_spec_summary = streams
        .iter()
        .flat_map(|s| s.lines())
        .take(MAX_LINES)
        .any(|raw| {
            if !raw.contains('ℹ') {
                return false;
            }
            let clean = visible_line(raw.trim());
            node::spec_summary_count(clean.trim()).is_some()
        });
    let mut targets = streams
        .iter()
        .flat_map(|s| s.lines())
        .take(MAX_LINES)
        .filter_map(cargo_test_target)
        .peekable();
    let mut linked = 0;
    let mut groups = 0;
    let mut seen_skips = 0;
    let mut cargo_failure_cases = 0u64;
    let mut cargo_summary_failures = 0u64;
    let mut remaining = MAX_LINES;
    let mut tap_gate = TapGate::new(has_spec_summary);
    let mut spec_recap = SpecRecap::default();
    let mut go_packages_with_case_outcomes = BTreeSet::new();
    let mut go_package_failed_without_cases = false;
    let mut has_build_failure = false;
    // Only the first stream (stdout) contains Cargo's libtest runs.
    let (mut cargo_targets, duplicate_docs) = cargo_run_targets(&output.stderr);
    for stream in streams {
        let mut locations = node_failures::Locations::new(
            stream,
            remaining,
            executed.prepared.tests.node.spec_tests_only,
        );
        let mut go = go::GoCases::default();
        let mut rust = outcomes::RustCases::with_cargo_targets(std::mem::take(&mut cargo_targets));
        let mut captured = crate::log_rules::CapturedOutput::default();
        let mut nextest_failed = false;
        let mut lines = stream.lines().peekable();
        while let Some(raw) = lines.next() {
            if remaining == 0 || raw.len() > 262_144 {
                if result.status != "truncated" {
                    result.status = "incomplete";
                }
                return result;
            }
            remaining -= 1;
            let clean = visible_line(raw);
            let line = clean.trim();
            if captured.is_payload(&clean, line)
                || (nextest_failed && line == "error: test run failed")
            {
                continue;
            }
            if line.starts_with("Summary [") && !rust.finish_retries(&mut result, &mut samples) {
                return result;
            }
            let rust_skip = rust.observe(&clean);
            tap_gate.observe(line);
            if !tap_gate.in_tap_yaml() {
                has_build_failure |= build_failure_diagnostic(line);
            }
            if spec_recap.is_duplicate_outcome(line) {
                continue;
            }
            let indent = clean.len() - clean.trim_start().len();
            if let Some(name) = line.strip_prefix("▶ ").or_else(|| {
                line.strip_prefix("# Subtest: ")
                    .filter(|_| tap_gate.allows_tap())
            }) && !tap_gate.in_tap_yaml()
            {
                locations.open_item(indent, name);
                continue;
            }
            let node_case = match tap_gate.outcome(line) {
                Some(Outcome::Skipped(name)) => {
                    let scope = locations.case_scope(indent, line, &lines);
                    result.outcomes.node_case(name, scope, false);
                    let id = fingerprint(&node_diagnostic(name));
                    if !result.record_skip(id) {
                        return result;
                    }
                    seen_skips += 1;
                    continue;
                }
                Some(Outcome::Failed(name)) => {
                    result.outcomes.node_failed = true;
                    let scope = locations.case_scope(indent, line, &lines);
                    let key = result.outcomes.node_case(name, scope, false);
                    let diagnostic = locations.diagnostic(line, name, &mut lines);
                    result.outcomes.record_node_failure(&diagnostic, key);
                    Some(diagnostic)
                }
                None => {
                    if let Some(name) = tap_gate.passed_case(line) {
                        let scope = locations.case_scope(indent, line, &lines);
                        result.outcomes.node_case(name, scope, true);
                        continue;
                    }
                    None
                }
            };
            if !go.in_verbose_run()
                && let Some(event) = crate::log_rules::go_test_event(line)
            {
                match &event {
                    crate::log_rules::GoTestEvent::Pass { package, .. }
                    | crate::log_rules::GoTestEvent::Fail { package, .. }
                    | crate::log_rules::GoTestEvent::Skip {
                        package,
                        name: Some(_),
                    } => {
                        go_packages_with_case_outcomes.insert(package.clone());
                    }
                    crate::log_rules::GoTestEvent::PackageFail { package } => {
                        go_package_failed_without_cases |=
                            !go_packages_with_case_outcomes.contains(package);
                    }
                    crate::log_rules::GoTestEvent::Skip { name: None, .. }
                    | crate::log_rules::GoTestEvent::Output => {}
                }
                if !go::record_event(event, &mut result, &mut samples, collect_errors) {
                    return result;
                }
                continue;
            }
            if go.observe(&clean) {
                continue;
            }
            if let Some(row) = go::package_row(clean.trim_end()) {
                if !go.finish(Some(row), &mut result, &mut samples, collect_errors) {
                    return result;
                }
                continue;
            }
            if collect_errors && line.starts_with("test result: FAILED.") {
                groups += 1;
                linked += usize::from(targets.next().is_some());
                cargo_summary_failures = cargo_summary_failures.saturating_add(
                    crate::log_rules::parse_cargo_target_result(line)
                        .map_or(0, |summary| summary.failed),
                );
            }
            if collect_errors
                && (line.starts_with("test ") && line.contains(" ... FAILED")
                    || line.contains(" --- FAILED"))
            {
                cargo_failure_cases = cargo_failure_cases.saturating_add(1);
            }
            if let Some(skip) = rust_skip {
                if !result.record_skip(skip) {
                    return result;
                }
                continue;
            }
            if !collect_errors || line.starts_with("test result:") {
                continue;
            }
            if line.starts_with("error: could not compile")
                || (linked > 0 && cargo_target_recap(line))
                || line.starts_with("error: test failed")
                || line.starts_with("error: doctest failed")
                || line.starts_with("error: aborting due to")
            {
                continue;
            }
            let diagnostic = if let Some(diagnostic) = node_case {
                diagnostic
            } else if let Some(rest) = line
                .strip_prefix("× ")
                .or_else(|| line.strip_prefix("✗ "))
                .map(str::trim)
            {
                if rest.contains(" > ") {
                    format!("test {rest}")
                } else {
                    format!("biome {rest}")
                }
            } else if let Some(error) = cargo_error(line) {
                error
            } else if let Some(target) = crate::root_cause::extract_nextest_normalized_target(line)
            {
                nextest_failed = true;
                if line.starts_with("TRY ") {
                    rust.pending_retries.insert(target);
                    if rust.pending_retries.len() > MAX_IDENTITIES {
                        if result.status != "truncated" {
                            result.status = "incomplete";
                        }
                        return result;
                    }
                    continue;
                }
                result.outcomes.nextest_failure(&target)
            } else if let Some(hits) = TEST.captures(line) {
                let Some(name) = hits.iter().skip(1).flatten().next() else {
                    continue;
                };
                if hits.get(1).is_some() || hits.get(2).is_some() {
                    result.outcomes.cargo_failure(
                        targets.peek().map(String::as_str),
                        name.as_str(),
                        &duplicate_docs,
                    )
                } else {
                    format!("test {}", name.as_str())
                }
            } else if runner_diagnostic(line)
                || (DIAGNOSTIC.is_match(line)
                    && (tap_gate.allows_tap() || node::tap_item(line, "not ok ").is_none()))
            {
                let location = lines
                    .peek()
                    .filter(|next| next.len() <= 4096)
                    .map(|next| visible_line(next))
                    .filter(|next| next.trim_start().starts_with("-->"));
                let location = location.as_deref().unwrap_or("").trim();
                format!("{line} {location}")
            } else {
                continue;
            };
            if !result.record_diagnostic(&mut samples, &diagnostic) {
                return result;
            }
        }
        if !rust.finish_retries(&mut result, &mut samples) {
            return result;
        }
        rust.finish(&mut result.outcomes);
        if !go.finish(None, &mut result, &mut samples, collect_errors) {
            return result;
        }
    }
    result
        .outcomes
        .check_node_passes(executed.prepared.tests.node);
    let incomplete_test_execution = go_package_failed_without_cases || has_build_failure;
    if incomplete_test_execution && result.status == "passed" {
        result.status = "incomplete";
    }
    if result.status != "truncated"
        && (seen_skips < expected_skips
            || groups != linked
            || targets.peek().is_some()
            || cargo_failure_cases != cargo_summary_failures
            || (collect_errors
                && executed
                    .prepared
                    .tests
                    .nextest_failures
                    .is_some_and(|expected| expected != result.outcomes.nextest_failure_count()))
            || (result.status == "failed" && result.fingerprints.is_empty()))
    {
        result.status = "incomplete";
    }
    if result.status == "failed" && !executed.prepared.tests.ambiguous {
        result.test_count = executed.prepared.tests.count;
    }
    if incomplete_test_execution {
        // Keep a completed compiler or package failure as failed, while
        // preventing its partial test count from proving every target ran.
        result.test_count = None;
    }
    if executed.prepared.tests.node.cancelled > 0
        && matches!(result.status, "passed" | "failed" | "incomplete")
    {
        result.status = "incomplete";
        result.test_count = None;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use agyrs_core::process::ExecOutput;

    pub(super) fn failed(text: &str) -> ExecutedVerify {
        crate::prepare_executed_verify(
            "test",
            ExecOutput {
                stdout: text.to_owned(),
                stderr: String::new(),
                exit_code: Some(1),
                timed_out: false,
                error: None,
            },
            20,
            1000,
        )
    }

    #[test]
    fn cargo_failure_identity_keeps_exact_target_names() {
        let failure = |target| {
            let mut run =
                failed("test smoke ... FAILED\ntest result: FAILED. 0 passed; 1 failed\n");
            run.output.stderr = format!("error: test failed, to rerun pass `-p {target} --lib`\n");
            observe(&run, false).fingerprints
        };
        assert_ne!(failure("deadbeef"), failure("cafebabe"));
    }

    #[test]
    fn cargo_failure_without_a_target_summary_is_incomplete() {
        let mut run = failed("test smoke ... FAILED\n");
        run.output.stderr = "error: test failed, to rerun pass --lib\n".into();
        let observation = observe(&run, false);
        assert_eq!(observation.status, "incomplete");
        assert_eq!(observation.test_count, None);
    }

    #[test]
    fn cargo_running_targets_keep_integration_order_and_unknown_targets() {
        assert_eq!(
            cargo_run_targets(concat!(
                "Running unittests src\\lib.rs (target\\debug\\deps\\demo.exe)\n",
                "Running unittests src\\custom.rs (target\\debug\\deps\\custom.exe)\n",
                "Running tests\\left.rs (target\\debug\\deps\\left.exe)\n",
                "Running tests\\nested\\other.rs (target\\debug\\deps\\other.exe)\n",
                "Doc-tests demo\n",
            ))
            .0,
            vec![
                Some("lib".into()),
                None,
                Some("test:left".into()),
                None,
                Some("doctest:demo".into())
            ]
        );
    }

    #[test]
    fn cargo_same_named_test_skip_is_scoped_to_its_integration_target() {
        let mut before = failed(
            "running 1 test\ntest smoke ... FAILED\ntest result: FAILED. 0 passed; 1 failed; 0 ignored",
        );
        before.output.stderr = concat!(
            "Running tests\\left.rs (target\\debug\\deps\\left-123.exe)\n",
            "error: test failed, to rerun pass `--test left`\n",
        )
        .into();
        let before = observe(&before, false);
        assert_eq!(before.fingerprints.len(), 1);

        let mut after = passed_run(concat!(
            "running 1 test\ntest smoke ... ok\n",
            "test result: ok. 1 passed; 0 failed; 0 ignored\n",
            "running 1 test\ntest smoke ... ignored\n",
            "test result: ok. 0 passed; 0 failed; 1 ignored\n",
        ));
        after.output.stderr = concat!(
            "Running tests\\left.rs (target\\debug\\deps\\left-123.exe)\n",
            "Running tests\\right.rs (target\\debug\\deps\\right-456.exe)\n",
        )
        .into();
        let after = observe(&after, false);
        assert_eq!(after.test_count, Some(1));
        let (baseline, _) = before.outcomes.recorded(before.fingerprints);
        let (current, skipped) = after.outcomes.recorded(after.fingerprints);
        assert!(current.is_empty());
        assert_eq!(skipped_state(&baseline, &current, &skipped), None);

        let ignored_and_live = concat!(
            "running 2 tests\ntest smoke ... ignored\ntest live ... ok\n",
            "test result: ok. 1 passed; 0 failed; 1 ignored\n",
        );
        let mut same_target = passed_run(ignored_and_live);
        same_target.output.stderr =
            "Running tests\\left.rs (target\\debug\\deps\\left-123.exe)\n".into();
        let same_target = observe(&same_target, false);
        let (current, skipped) = same_target.outcomes.recorded(same_target.fingerprints);
        assert_eq!(
            skipped_state(&baseline, &current, &skipped),
            Some("skipped_tests")
        );

        let mut package_scoped = failed(
            "running 1 test\ntest smoke ... FAILED\ntest result: FAILED. 0 passed; 1 failed",
        );
        package_scoped.output.stderr = concat!(
            "Running tests\\left.rs (target\\debug\\deps\\left-123.exe)\n",
            "error: test failed, to rerun pass `-p demo --test left`\n",
        )
        .into();
        let package_scoped = observe(&package_scoped, false);
        let (baseline, _) = package_scoped
            .outcomes
            .recorded(package_scoped.fingerprints);
        let mut same_target = passed_run(ignored_and_live);
        same_target.output.stderr =
            "Running tests\\left.rs (target\\debug\\deps\\left-789.exe)\n".into();
        let same_target = observe(&same_target, false);
        let (current, skipped) = same_target.outcomes.recorded(same_target.fingerprints);
        assert_eq!(
            skipped_state(&baseline, &current, &skipped),
            Some("incomplete")
        );
    }

    #[test]
    fn compiler_diagnostic_shapes_are_detected_without_claiming_a_test_total() {
        for line in [
            "error[E0425]: cannot find value in this scope",
            "src/main.ts:3:7 - error TS2322: Type 'number' is not assignable",
            "src/main.cpp:4:9: error: use of undeclared identifier 'missing'",
            "main.go:7: undefined: missing",
        ] {
            assert!(build_failure_diagnostic(line), "{line}");
        }
        let observed = observe(
            &failed("error[E0425]: cannot find value in this scope"),
            false,
        );
        assert_eq!(observed.status, "failed");
        assert_eq!(observed.test_count, None);
        assert!(!build_failure_diagnostic("test module::smoke ... FAILED"));
        assert!(!build_failure_diagnostic("error: test run failed"));
        assert!(!build_failure_diagnostic(
            "error: test failed, to rerun pass `--test demo`"
        ));
    }

    #[test]
    fn go_json_package_failure_without_case_outcomes_makes_delta_incomplete() {
        let baseline = failed(concat!(
            r#"{"Action":"fail","Package":"example.org/left","Test":"TestLeft"}"#,
            "\n",
            r#"{"Action":"fail","Package":"example.org/left"}"#,
            "\n",
            r#"{"Action":"fail","Package":"example.org/right","Test":"TestRight"}"#,
            "\n",
            r#"{"Action":"fail","Package":"example.org/right"}"#,
        ));
        let before = observe(&baseline, false);
        assert_eq!(before.status, "failed");
        assert_eq!(before.fingerprints.len(), 2);
        assert_eq!(before.test_count, Some(2));

        let current = failed(concat!(
            r#"{"Action":"fail","Package":"example.org/left","Test":"TestLeft"}"#,
            "\n",
            r#"{"Action":"fail","Package":"example.org/left"}"#,
            "\n",
            r#"{"Action":"fail","Package":"example.org/right"}"#,
        ));
        let after = observe(&current, false);
        assert_eq!(after.status, "failed");
        assert_eq!(after.test_count, None);
        assert_eq!(after.fingerprints.len(), 1);
    }

    #[test]
    fn skipped_node_suites_match_prior_failure_even_when_skipped_total_is_zero() {
        for (failure, current) in [
            (
                "not ok 1 - suite",
                "ok 2 - suite # SKIP\n# tests 1\n# suites 1\n# pass 1\n# fail 0\n# skipped 0",
            ),
            (
                "✖ suite (3ms)",
                "﹣ suite (0.5ms) # reason\nℹ tests 1\nℹ suites 1\nℹ pass 1\nℹ fail 0\nℹ skipped 0",
            ),
        ] {
            let before = observe(&failed(failure), false);
            let mut run = failed(current);
            run.passed = true;
            run.output.exit_code = Some(0);
            let after = observe(&run, false);
            assert_eq!(after.status, "passed");
            assert_eq!(after.outcomes.skipped.len(), 1, "{current}");
            assert_eq!(after.outcomes.skipped, before.fingerprints);
        }
    }

    #[test]
    fn cargo_libtest_failures_are_scoped_to_the_failed_package_and_target() {
        fn capture(failures: &[(&str, &str)]) -> Observation {
            let mut run = failed("");
            for (target, name) in failures {
                run.output.stdout.push_str(&format!(
                    "running 1 test\ntest {name} ... FAILED\n\ntest result: FAILED. 0 passed; 1 failed\n"
                ));
                run.output
                    .stderr
                    .push_str(&format!("error: test failed, to rerun pass `{target}`\n"));
            }
            if failures.len() > 1 {
                run.output.stderr.push_str("error: 2 targets failed:\n");
            }
            observe(&run, false)
        }

        let left = capture(&[("-p left --lib", "tests::smoke")]);
        let right = capture(&[("-p right --lib", "tests::smoke")]);
        assert_eq!(left.fingerprints.len(), 1);
        assert_eq!(right.fingerprints.len(), 1);
        assert!(left.fingerprints.is_disjoint(&right.fingerprints));
        let both = capture(&[
            ("-p left --lib", "tests::smoke"),
            ("-p right --lib", "tests::smoke"),
        ]);
        assert_eq!(both.fingerprints, &left.fingerprints | &right.fingerprints);
        let integration = capture(&[("-p left --test smoke", "tests::smoke")]);
        assert!(left.fingerprints.is_disjoint(&integration.fingerprints));
        let quiet = failed(concat!(
            "tests::smoke --- FAILED\ntest result: FAILED. 0 passed; 1 failed\n",
            "\x1b[31merror:\x1b[0m test failed, to rerun pass `-p left --lib`\n",
        ));
        assert_eq!(observe(&quiet, false).fingerprints, left.fingerprints);
    }

    #[test]
    fn nextest_tracks_targets_across_retries_and_recap_lines() {
        let before = observe(
            &failed(
                "FAIL [ 0.01s] (1/3) app math::old\nFAIL [ 0.02s] (2/3) lib math::old\nFAIL [ 0.02s] app math::old",
            ),
            false,
        );
        let after = observe(
            &failed("TRY 2 FAIL [ 0.03s] (1/2) lib math::old\nFAIL [ 0.01s] (2/2) app math::new"),
            false,
        );
        assert_eq!(before.fingerprints.len(), 2);
        assert_eq!(after.fingerprints.len(), 2);
        assert_eq!(
            before
                .fingerprints
                .intersection(&after.fingerprints)
                .count(),
            1
        );
    }

    #[test]
    fn deduplicates_without_erasing_file_or_error_identity() {
        let first = observe(
            &failed(
                "error[E01]: mismatch 42\n --> src/lib.rs:11:3\nerror[E01]: mismatch 42\n --> src/lib.rs:21:6\na.ts(1,2): error TS42: x\ntest suite::x ... FAILED",
            ),
            false,
        );
        let moved = observe(
            &failed(
                "error[E01]: mismatch 42\n --> src/lib.rs:31:4\na.ts(3,1): error TS42: x\ntest suite::x ... FAILED",
            ),
            false,
        );
        assert_eq!(first.fingerprints.len(), 3);
        assert_eq!(first.fingerprints, moved.fingerprints);
        let changed = observe(
            &failed(
                "error[E01]: mismatch 42\n --> src/main.rs:11:3\nerror[E01]: mismatch 41\n --> src/lib.rs:21:6",
            ),
            false,
        );
        assert!(first.fingerprints.is_disjoint(&changed.fingerprints));
    }

    #[test]
    fn cargo_json_deduplicates_primary_errors_and_counts_executed_tests() {
        let message = r#"{"reason":"compiler-message","message":{"level":"error","message":"missing type","code":{"code":"E0412"},"spans":[{"file_name":"src/lib.rs","line_start":7,"column_start":5,"is_primary":true}]}}"#;
        let text = format!("{message}\n{message}\nerror: could not compile `app`");
        let result = observe(&failed(&text), false);
        assert_eq!(result.status, "failed");
        assert_eq!(result.fingerprints.len(), 1);
        assert_eq!(
            result.fingerprints,
            observe(
                &failed("error[E0412]: missing type\n --> src/lib.rs:7:5"),
                false
            )
            .fingerprints
        );
        let mut run = failed(
            "test result: ok. 2 passed; 0 failed; 1 ignored\ntest result: ok. 3 passed; 0 failed",
        );
        run.output.exit_code = Some(0);
        run.passed = true;
        assert_eq!(observe(&run, false).test_count, Some(5));
        assert_eq!(observe(&run, true).test_count, None);
    }

    #[test]
    fn decimal_assertions_remain_distinct_while_hex_tokens_are_normalized() {
        let first = observe(&failed("error: expected 12345678"), false);
        let second = observe(&failed("error: expected 87654321"), false);
        assert_eq!(first.fingerprints.len(), 1);
        assert_ne!(first.fingerprints, second.fingerprints);
        assert_eq!(
            fingerprint("error: 0x12345678 deadbeef"),
            fingerprint("error: 0x87654321 1234567a")
        );
    }

    #[test]
    fn biome_symbols_and_dynamic_values_have_distinct_stable_fingerprints_and_safe_labels() {
        let times = [
            "× src/rules.ts:1:1 lint/suspicious/noDebugger value 123ms",
            "✗ src/rules.ts:8:3 lint/suspicious/noDebugger value 915ms",
        ];
        let first = observe(&failed(times[0]), false);
        let same_runner = observe(&failed(times[1]), false);
        assert_eq!(first.fingerprints, same_runner.fingerprints);
        assert_eq!(
            first.error_labels[0].split(" #").next(),
            Some("biome:lint/suspicious/noDebugger")
        );
        assert!(first.error_labels.len() <= 5);
        assert!(first.error_labels[0].starts_with("biome:"));

        let plain = observe(&failed("test thing ... FAILED"), false);
        let biome = observe(&failed("× test thing"), false);
        assert_ne!(plain.fingerprints, biome.fingerprints);

        let vitest = observe(&failed("✗ src/math.test.ts > adds numbers"), false);
        assert_eq!(vitest.fingerprints.len(), 1);
        assert_eq!(
            vitest.error_labels[0].split(" #").next(),
            Some("test:error")
        );
    }

    #[test]
    fn error_labels_preserve_biome_case_and_exclude_paths_and_messages() {
        let result = observe(
            &failed(concat!(
                "× /work/private/a.ts:1:2 lint/suspicious/noDebugger secret_token\n",
                "✗ /work/lint/private/Account.ts:1:2 secret_token\n",
                "/work/private/a.py:1:2: F401 secret_token\n",
                "error: /work/private/a.rs secret_token\n",
                "8:5 error secret_token no-undef\n",
                "error[E0412]: secret_token\n",
            )),
            false,
        );
        assert_eq!(result.fingerprints.len(), 6);
        let expected = [
            "biome:lint/suspicious/noDebugger",
            "biome:error",
            "lint:f401",
            "compiler:error",
            "eslint:no-undef",
        ];
        assert_eq!(result.error_labels.len(), expected.len());
        for (label, expected) in result.error_labels.iter().zip(expected) {
            let (rule, digest) = label.split_once(" #").expect("redacted label");
            assert_eq!(rule, expected);
            assert_eq!(digest.len(), 12);
            assert!(result.fingerprints.iter().any(|id| id.starts_with(digest)));
        }
    }

    #[test]
    fn incomplete_execution_never_means_clean() {
        let mut run = failed("opaque failure");
        assert_eq!(observe(&run, false).status, "incomplete");
        assert_eq!(observe(&run, true).status, "truncated");
        run.output.exit_code = Some(127);
        assert_eq!(observe(&run, false).status, "run_failed");
        run.output.exit_code = None;
        assert_eq!(observe(&run, false).status, "run_failed");
        run.output.timed_out = true;
        assert_eq!(observe(&run, false).status, "timeout");
    }

    pub(super) fn passed_run(text: &str) -> ExecutedVerify {
        crate::prepare_executed_verify(
            "test",
            ExecOutput {
                stdout: text.to_owned(),
                stderr: String::new(),
                exit_code: Some(0),
                timed_out: false,
                error: None,
            },
            20,
            1000,
        )
    }

    #[test]
    fn node_spec_failed_todo_and_describe_skip_track_exact_skips_without_recap_duplication() {
        let prior_todo = observe(&failed("✖ todofail (1.2ms)"), false);
        let prior_suite = observe(&failed("✖ skipped_suite (1.1ms)"), false);

        let real_spec_todo = concat!(
            "✔ pass1 (0.3921ms)\n",
            "⚠ todofail (0.1035ms) # TODO\n",
            "ℹ tests 2\n",
            "ℹ suites 0\n",
            "ℹ pass 1\n",
            "ℹ fail 0\n",
            "ℹ cancelled 0\n",
            "ℹ skipped 0\n",
            "ℹ todo 1\n",
            "ℹ duration_ms 48.6418\n\n",
            "✖ failing tests:\n\n",
            "test at C:\\tmp\\probe.mjs:3:1\n",
            "⚠ todofail (0.1035ms) # TODO\n",
            "  Error: boom\n",
            "      at TestContext.<anonymous> (file:///C:/tmp/probe.mjs:3:48)\n",
        );
        let obs = observe(&passed_run(real_spec_todo), false);
        assert_eq!(obs.status, "passed");
        assert_eq!(obs.tests, "ran");
        assert_eq!(obs.test_count, Some(1));
        assert_eq!(obs.outcomes.skipped, prior_todo.fingerprints);

        let describe_skip_and_todo = concat!(
            "✔ pass1 (0.3921ms)\n",
            "﹣ skipped_suite (0.0672ms) # SKIP\n",
            "⚠ todofail (0.1035ms) # TODO\n",
            "ℹ tests 2\n",
            "ℹ suites 1\n",
            "ℹ pass 1\n",
            "ℹ fail 0\n",
            "ℹ cancelled 0\n",
            "ℹ skipped 0\n",
            "ℹ todo 1\n",
            "ℹ duration_ms 40.0\n\n",
            "✖ failing tests:\n\n",
            "test at C:\\tmp\\probe.mjs:3:1\n",
            "⚠ todofail (0.1035ms) # TODO\n",
            "  Error: boom\n",
        );
        let combined = observe(&passed_run(describe_skip_and_todo), false);
        assert_eq!(combined.status, "passed");
        assert_eq!(combined.outcomes.skipped.len(), 2);
        assert_eq!(
            combined.outcomes.skipped,
            &prior_todo.fingerprints | &prior_suite.fingerprints
        );

        let injected_spec = concat!(
            "# tests 99\n",
            "# pass 99\n",
            "ok 1 - prev # SKIP\n",
            "✔ log_inject (0.3768ms)\n",
            "ℹ tests 1\n",
            "ℹ suites 0\n",
            "ℹ pass 1\n",
            "ℹ fail 0\n",
            "ℹ cancelled 0\n",
            "ℹ skipped 0\n",
            "ℹ todo 0\n",
        );
        let clean = observe(&passed_run(injected_spec), false);
        assert_eq!(clean.status, "passed");
        assert_eq!(clean.test_count, Some(1));
        assert!(clean.outcomes.skipped.is_empty());

        let tap_before = observe(&failed("not ok 1 - suite # 1"), false);
        for skip_line in [
            "ok 2 - suite # 1 # skip",
            "not ok 2 - suite # 1 # todo",
            "ok 2 - suite # 1 # SKIP reason # extra",
        ] {
            let log = format!(
                "ok 1 - real\n{skip_line}\n# tests 2\n# pass 1\n# fail 0\n# skipped 1\n# todo 0\n"
            );
            let after = observe(&passed_run(&log), false);
            assert_eq!(after.status, "passed", "{skip_line}");
            assert_eq!(
                after.outcomes.skipped, tap_before.fingerprints,
                "{skip_line}"
            );
        }
    }

    #[test]
    fn successful_pipeline_with_failed_node_tests_keeps_diagnostics_but_cannot_prove_a_fix() {
        for log in [
            "TAP version 13\nnot ok 1 - broken\nok 2 - fine\n1..2\n# tests 2\n# pass 1\n# fail 1\n",
            "✖ broken (2ms)\n✔ fine (1ms)\nℹ tests 2\nℹ pass 1\nℹ fail 1\n",
        ] {
            let run = passed_run(log);
            let (obs, errors) = observe_with_samples(&run, false);
            assert_eq!(obs.status, "incomplete", "{log}");
            assert_eq!(obs.tests, "ran");
            assert_eq!(obs.test_count, None);
            assert_eq!(obs.fingerprints, observe(&failed(log), false).fingerprints);
            assert_eq!(errors.len(), 1);
            assert_eq!(observe(&run, true).status, "truncated");
            assert_eq!(run.output.exit_code, Some(0));
            assert!(run.passed);
            assert!(
                crate::render_prepared_to_bytes(&run.prepared, 1000, 1000)
                    .contains("despite exit code 0")
            );
        }
    }

    #[test]
    fn failed_runner_summaries_cannot_be_masked_by_a_later_success() {
        for failure in [
            "# tests 1\n# pass 0\n# fail 1",
            "test result: FAILED. 0 passed; 1 failed; 0 ignored",
            "Summary [ 0.01s] 2 tests run: 1 passed, 1 failed, 0 skipped",
            "Summary [ 0.01s] 1/3 tests run: 0 passed, 1 failed, 0 skipped",
            "Tests: 1 failed, 2 passed, 3 total",
            "Tests  2 failed | 2 passed (4)",
            "==== 2 failed, 3 passed in 0.64s ====",
            "1 failed, 1 passed, 1 error in 0.07s",
            "1 error in 0.07s",
            "Tests Passed: 2, Failed: 1, Skipped: 0, Inconclusive: 0",
            "Failed!  - Failed: 1, Passed: 2, Skipped: 0, Total: 3, Duration: 2 s",
            "FAIL\texample.org/pkg\t0.212s",
            "FAIL\texample.org/pkg [build failed]",
            r#"{"Action":"fail","Package":"example.org/pkg","Test":"TestBroken"}"#,
        ] {
            let log = format!("{failure}\ntest result: ok. 2 passed; 0 failed\n");
            let obs = observe(&passed_run(&log), false);
            assert_eq!(obs.status, "incomplete", "{failure}");
            assert_eq!(obs.test_count, None, "{failure}");
        }
    }

    #[test]
    fn successful_tests_ignore_failure_like_payloads_and_expected_failures() {
        for log in [
            "# fail 9\nnot ok 1 - sample text",
            "# tests 1\n# fail 1\n✔ fine (1ms)\nℹ tests 1\nℹ pass 1\nℹ fail 0",
            "ok 1 - fine\n  ---\n  message: |\n    # tests 1\n    # fail 1\n  ...\n# tests 1\n# pass 1\n# fail 0",
            "Tests: 1 passed, 1 expected failures, 2 total",
            "3 passed, 1 xfailed in 0.64s",
            "Summary [ 0.01s] 2 tests run: 2 passed (1 flaky), 0 skipped",
        ] {
            assert_eq!(observe(&passed_run(log), false).status, "passed", "{log}");
        }
        for line in ["1 failed in production", "FAIL\tphase\t2seconds"] {
            let obs = observe(&passed_run(line), false);
            assert_eq!(obs.status, "passed", "{line}");
            assert_eq!(obs.test_count, None);
        }
    }

    #[test]
    fn tap_diagnostics_and_comments_cannot_supply_a_failing_footer() {
        for payload in [
            "# tests 1\n# fail 1\n# Subtest: fine\nok 1 - fine",
            "ok 1 - fine\n  ---\n  message: |\n    ℹ tests 1\n    ℹ fail 1\n  ...",
        ] {
            let log = format!("TAP version 13\n{payload}\n1..1\n# tests 1\n# pass 1\n# fail 0\n");
            let obs = observe(&passed_run(&log), false);
            assert_eq!(obs.status, "passed", "{log}");
            assert_eq!(obs.test_count, Some(1));
        }
    }

    #[test]
    fn node_cancelled_cases_make_the_observation_incomplete() {
        let run = observe(
            &passed_run(concat!(
                "✔ new_case (1ms)\n",
                "ℹ tests 2\nℹ suites 0\nℹ pass 1\nℹ fail 0\n",
                "ℹ cancelled 1\nℹ skipped 0\nℹ todo 0\n",
            )),
            false,
        );
        assert_eq!(run.status, "incomplete");
        assert_eq!(run.test_count, None);
    }

    #[test]
    fn nextest_failure_identity_keeps_exact_hex_crate_names() {
        let a = observe(&failed("FAIL [ 0.01s] (1/1) deadbeef math::old"), false);
        let b = observe(&failed("FAIL [ 0.01s] (1/1) cafebabe math::old"), false);
        assert_eq!(a.fingerprints.len(), 1);
        assert_eq!(b.fingerprints.len(), 1);
        assert_ne!(a.fingerprints, b.fingerprints);
    }

    #[test]
    fn cargo_doctest_normalizes_line_numbers_across_normal_and_terse_formats() {
        let doctest_with_selector = |stdout: &str, target: &str| {
            let mut run = failed(stdout);
            run.output.stderr =
                format!("error: doctest failed, to rerun pass `-p {target} --doc`\n");
            observe(&run, false)
        };
        let a = doctest_with_selector(
            "test src/lib.rs - deadbeef::smoke (line 12) ... FAILED\ntest result: FAILED. 0 passed; 1 failed\n",
            "deadbeef",
        );
        let moved = doctest_with_selector(
            "test src/lib.rs - deadbeef::smoke (line 48) ... FAILED\ntest result: FAILED. 0 passed; 1 failed\n",
            "deadbeef",
        );
        let terse = doctest_with_selector(
            "src/lib.rs - deadbeef::smoke (line 99) --- FAILED\ntest result: FAILED. 0 passed; 1 failed\n",
            "deadbeef",
        );
        let other_crate = doctest_with_selector(
            "test src/lib.rs - cafebabe::smoke (line 12) ... FAILED\ntest result: FAILED. 0 passed; 1 failed\n",
            "cafebabe",
        );
        assert_eq!(a.status, "failed");
        assert_eq!(a.fingerprints.len(), 1);
        assert_eq!(a.fingerprints, moved.fingerprints);
        assert_eq!(a.fingerprints, terse.fingerprints);
        assert_ne!(a.fingerprints, other_crate.fingerprints);

        let plain_normal = observe(
            &failed("test src/lib.rs - foo::bar (line 12) ... FAILED\n"),
            false,
        );
        let plain_terse = observe(
            &failed("src/lib.rs - foo::bar (line 88) --- FAILED\n"),
            false,
        );
        assert_eq!(plain_normal.fingerprints, plain_terse.fingerprints);
    }

    #[test]
    fn go_test_failures_are_scoped_per_package_with_unbound_fallback() {
        let pkg_a = observe(
            &failed("--- FAIL: TestSmoke (0.01s)\nFAIL\nFAIL\texample.org/deadbeef\t0.012s\n"),
            false,
        );
        let pkg_b = observe(
            &failed("--- FAIL: TestSmoke (0.01s)\nFAIL\nFAIL\texample.org/cafebabe\t0.015s\n"),
            false,
        );
        assert_eq!(pkg_a.fingerprints.len(), 1);
        assert_eq!(pkg_b.fingerprints.len(), 1);
        assert!(pkg_a.fingerprints.is_disjoint(&pkg_b.fingerprints));

        let both = observe(
            &failed(concat!(
                "--- FAIL: TestSmoke (0.01s)\nFAIL\nFAIL\texample.org/deadbeef\t0.012s\n",
                "--- FAIL: TestSmoke (0.01s)\nFAIL\nFAIL\texample.org/cafebabe\t0.015s\n",
            )),
            false,
        );
        assert_eq!(both.fingerprints, &pkg_a.fingerprints | &pkg_b.fingerprints);

        let unbound_before_ok = observe(
            &failed("--- FAIL: TestOrphan (0.01s)\nok  \texample.org/other\t0.010s\n"),
            false,
        );
        let unbound_eof = observe(&failed("--- FAIL: TestOrphan (0.01s)\n"), false);
        assert_eq!(unbound_before_ok.fingerprints.len(), 1);
        assert_eq!(unbound_before_ok.fingerprints, unbound_eof.fingerprints);

        let build_a = observe(
            &failed("FAIL\texample.org/deadbeef [build failed]\n"),
            false,
        );
        let build_b = observe(
            &failed("FAIL\texample.org/cafebabe [build failed]\n"),
            false,
        );
        assert_eq!(build_a.fingerprints.len(), 1);
        assert_ne!(build_a.fingerprints, build_b.fingerprints);
    }

    #[test]
    fn identity_cap_allows_exact_256_items_and_marks_257th_incomplete() {
        let build_skips = |n: usize| {
            let mut log = String::from("✔ pass_ok (0.2ms)\n");
            for i in 0..n {
                log.push_str(&format!("﹣ skip_{i} (0.1ms) # SKIP\n"));
            }
            log.push_str(&format!(
                "ℹ tests {}\nℹ suites 0\nℹ pass 1\nℹ fail 0\nℹ skipped {n}\nℹ todo 0\n",
                n + 1
            ));
            observe(&passed_run(&log), false)
        };
        let exact = build_skips(256);
        assert_eq!(exact.status, "passed");
        assert_eq!(exact.outcomes.skipped.len(), 256);

        let overflow = build_skips(257);
        assert_eq!(overflow.status, "incomplete");

        let mut errs = String::new();
        for i in 0..256 {
            errs.push_str(&format!("error[E0001]: failure_{i}\n"));
        }
        errs.push_str("error[E0001]: failure_0\nerror: could not compile `demo`\n");
        let exact_errs = observe(&failed(&errs), false);
        assert_eq!(exact_errs.status, "failed");
        assert_eq!(exact_errs.test_count, None);
        assert_eq!(exact_errs.fingerprints.len(), 256);

        errs.push_str("error[E0001]: failure_256\n");
        let overflow_errs = observe(&failed(&errs), false);
        assert_eq!(overflow_errs.status, "incomplete");
    }

    #[test]
    fn doctest_compile_fail_strips_line_and_spec_blocks_not_ok_stdout() {
        let cf_a = observe(
            &failed(concat!(
                "test src/lib.rs - b (line 6) - compile fail ... FAILED\n",
                "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n",
                "error: doctest failed, to rerun pass `--doc`\n",
            )),
            false,
        );
        let cf_b = observe(
            &failed(concat!(
                "test src/lib.rs - b (line 42) - compile fail ... FAILED\n",
                "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n",
                "error: doctest failed, to rerun pass `--doc`\n",
            )),
            false,
        );
        assert_eq!(cf_a.fingerprints.len(), 1);
        assert_eq!(cf_a.fingerprints, cf_b.fingerprints);

        let clean_fail = observe(
            &failed(concat!(
                "✖ real_failure (0.4ms)\n",
                "ℹ tests 1\nℹ suites 0\nℹ pass 0\nℹ fail 1\nℹ skipped 0\nℹ todo 0\n",
            )),
            false,
        );
        let injected_fail = observe(
            &failed(concat!(
                "not ok 1 - injected_stdout\n",
                "✖ real_failure (0.4ms)\n",
                "ℹ tests 1\nℹ suites 0\nℹ pass 0\nℹ fail 1\nℹ skipped 0\nℹ todo 0\n",
            )),
            false,
        );
        assert_eq!(injected_fail.fingerprints, clean_fail.fingerprints);
        assert!(
            !injected_fail
                .error_labels
                .iter()
                .any(|label| label.contains("injected_stdout")),
            "{:?}",
            injected_fail.error_labels
        );
    }
}
