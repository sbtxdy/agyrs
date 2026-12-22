//! Match skipped cases to failures while keeping the journal's identity budget.

use super::{MAX_IDENTITIES, fingerprint, node_diagnostic, normalize_cargo_doctest_name};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

// A failure and its fallback share the space of one SHA-256 digest. Keep the
// first 128 bits of each, including the prefix used by diagnostic labels.
const DIGEST_CHARS: usize = 32;

fn digest_prefix(digest: &str) -> &str {
    digest.get(..DIGEST_CHARS).unwrap_or(digest)
}

#[derive(Debug, Default)]
pub struct TestOutcomes {
    pub node_failed: bool,
    pub(super) skipped: BTreeSet<String>,
    failed_names: BTreeMap<String, String>,
    // Keep Node identities independently of the five human-readable labels.
    // A failure without a source location otherwise becomes an opaque hash
    // once the label preview is full.
    node_failures: BTreeSet<String>,
    // Pester and dotnet diagnostics use ordinary fingerprints. Keep their
    // test identity independently of the bounded human-readable label preview.
    runner_test_failures: BTreeSet<String>,
    opaque_go_packages: BTreeSet<String>,
}

impl TestOutcomes {
    fn link(&mut self, failure: &str, runner: &str, fallback: &str) {
        let name = fingerprint(fallback);
        self.failed_names.insert(
            fingerprint(failure),
            format!("{runner}:{}", digest_prefix(&name)),
        );
    }

    pub(super) fn record_node_failure(&mut self, diagnostic: &str, name: &str) {
        if self.node_failures.len() < MAX_IDENTITIES {
            self.node_failures.insert(fingerprint(diagnostic));
        }
        self.link(diagnostic, "node", &node_diagnostic(name));
    }

    pub fn node_failures(&self) -> &BTreeSet<String> {
        &self.node_failures
    }

    pub fn runner_test_failures(&self) -> &BTreeSet<String> {
        &self.runner_test_failures
    }

    pub(super) fn record_runner_test_failure(&mut self, identity: String) {
        if self.runner_test_failures.len() < MAX_IDENTITIES {
            self.runner_test_failures.insert(identity);
        }
    }

    pub(super) fn cargo_failure(&mut self, target: Option<&str>, name: &str) -> String {
        let name = normalize_cargo_doctest_name(name);
        let scope = target.and_then(cargo_selector_scope);
        let diagnostic = scope.as_ref().map_or_else(
            || {
                target.map_or_else(
                    || format!("test {name}"),
                    |target| format!("test cargo:{target}: {name}"),
                )
            },
            |scope| format!("test cargo:{}:{name}", scope.exact),
        );
        let failure_id = fingerprint(&diagnostic);
        let exact_alias = scope.as_ref().map_or_else(
            || format!("test cargo:{name}"),
            |scope| format!("test cargo:{}:{name}", scope.exact),
        );
        let target_alias = scope
            .as_ref()
            .map(|scope| format!("test cargo:{}:{name}", scope.target));
        let mut aliases = vec![digest_prefix(&fingerprint(&exact_alias)).to_owned()];
        if let Some(target_alias) = target_alias {
            let digest = digest_prefix(&fingerprint(&target_alias)).to_owned();
            if !aliases.contains(&digest) {
                aliases.push(digest);
            }
        }
        self.failed_names
            .insert(failure_id, format!("cargo:{}", aliases.join(":")));
        diagnostic
    }

    pub(super) fn nextest_failure(&mut self, target: &str) -> String {
        let diagnostic = format!("nextest {target}");
        self.link(&diagnostic, "nextest", &diagnostic);
        diagnostic
    }

    pub(super) fn go_failure(&mut self, diagnostic: &str, package: &str) {
        self.link(diagnostic, "go", &format!("test go:{package}"));
    }

    pub(super) fn opaque_go_package(&mut self, package: &str) {
        if self.opaque_go_packages.len() <= MAX_IDENTITIES {
            let digest = fingerprint(&format!("test go:{package}"));
            self.opaque_go_packages
                .insert(format!("go:{}", digest_prefix(&digest)));
        }
    }

    /// Encode only hashes and fixed runner tags, never names, paths or logs.
    pub fn recorded(mut self, errors: BTreeSet<String>) -> (BTreeSet<String>, BTreeSet<String>) {
        if errors.len() + self.skipped.len() + self.opaque_go_packages.len() > MAX_IDENTITIES {
            // Do not evict an actual failure to fit a package-only summary.
            self.skipped.insert("go".into());
        } else {
            self.skipped.extend(self.opaque_go_packages);
        }
        let errors = errors
            .into_iter()
            .map(|id| match self.failed_names.get(&id) {
                Some(alias) => format!("{}:{alias}", digest_prefix(&id)),
                None => id,
            })
            .collect();
        (errors, self.skipped)
    }
}

#[derive(Debug)]
struct CargoSelectorScope {
    exact: String,
    target: String,
}

fn cargo_selector_scope(selector: &str) -> Option<CargoSelectorScope> {
    let args: Vec<_> = selector.split_whitespace().collect();
    let mut package = None;
    let mut target = None;
    let mut index = 0;
    while index < args.len() {
        let arg = args[index];
        if matches!(arg, "-p" | "--package") {
            package = args.get(index + 1).copied();
            index += 2;
            continue;
        }
        if let Some(value) = arg
            .strip_prefix("--package=")
            .or_else(|| arg.strip_prefix("-p"))
            .filter(|value| !value.is_empty())
        {
            package = Some(value);
            index += 1;
            continue;
        }
        let (kind, value) = if let Some(value) = arg.strip_prefix("--test=") {
            ("test", Some(value))
        } else if let Some(value) = arg.strip_prefix("--bin=") {
            ("bin", Some(value))
        } else if let Some(value) = arg.strip_prefix("--example=") {
            ("example", Some(value))
        } else if let Some(value) = arg.strip_prefix("--bench=") {
            ("bench", Some(value))
        } else if matches!(arg, "--test" | "--bin" | "--example" | "--bench") {
            let kind = match arg {
                "--test" => "test",
                "--bin" => "bin",
                "--example" => "example",
                _ => "bench",
            };
            (kind, args.get(index + 1).copied())
        } else if arg == "--lib" {
            ("lib", None)
        } else if arg == "--doc" {
            ("doc", None)
        } else {
            index += 1;
            continue;
        };
        let target_key = value.map_or_else(|| kind.to_owned(), |name| format!("{kind}:{name}"));
        target = Some(target_key);
        index += if value.is_some() && matches!(arg, "--test" | "--bin" | "--example" | "--bench") {
            2
        } else {
            1
        };
    }
    let target = target?;
    Some(CargoSelectorScope {
        exact: package.map_or_else(
            || target.clone(),
            |package| format!("package:{package}/{target}"),
        ),
        target,
    })
}

/// A skipped Node suite can hide a disappearing child even when another
/// file still reports the same unqualified suite failure. Check all names.
pub fn skipped_state(
    baseline: &BTreeSet<String>,
    current: &BTreeSet<String>,
    skipped: &BTreeSet<String>,
) -> Option<&'static str> {
    if skipped.is_empty() || baseline.is_subset(current) {
        return None;
    }
    if !baseline.is_disjoint(skipped) {
        return Some("skipped_tests");
    }
    let short_skips: BTreeSet<_> = skipped.iter().map(|id| digest_prefix(id)).collect();
    let cargo_scope_skips: Vec<_> = skipped
        .iter()
        .filter_map(|id| id.strip_prefix("cargo-scope:"))
        .filter_map(|scope| {
            let mut parts = scope.split(':');
            Some((parts.next()?, parts.next()?, parts.next()?))
        })
        .collect();
    let mut state = None;
    for error in baseline {
        let Some((exact, fallback)) = error.split_once(':') else {
            continue;
        };
        let Some((runner, alias)) = fallback.split_once(':') else {
            continue;
        };
        if current.contains(error) && runner != "node" {
            continue;
        }
        if runner == "cargo" {
            if short_skips.contains(exact)
                || cargo_scope_skips.iter().any(|(scope, _, _)| {
                    *scope == exact || *scope == alias.split(':').next().unwrap_or_default()
                })
            {
                return Some("skipped_tests");
            }
            if skipped.contains("cargo") {
                state = Some("incomplete");
                continue;
            }
            let aliases: Vec<_> = alias.split(':').collect();
            let uncertain_target = aliases.get(1).is_some_and(|target| {
                cargo_scope_skips
                    .iter()
                    .any(|(_, scoped_target, _)| scoped_target == target)
            });
            let unknown_target = aliases.len() == 1
                && cargo_scope_skips
                    .iter()
                    .any(|(_, _, name)| *name == aliases[0]);
            if uncertain_target || unknown_target {
                state = Some("incomplete");
            } else if short_skips.contains(alias) {
                return Some("skipped_tests");
            }
            continue;
        }
        if short_skips.contains(exact) || (runner != "go" && short_skips.contains(alias)) {
            return Some("skipped_tests");
        }
        // Terse Rust results can omit the names of ignored tests. A
        // non-verbose Go package summary hides skips and passes alike.
        if skipped.contains(runner) || skipped.contains(fallback) {
            state = Some("incomplete");
        }
    }
    state
}

#[derive(Default)]
pub(super) struct RustSkips {
    libtest: u64,
    nextest: u64,
    cargo_targets: VecDeque<Option<String>>,
    current_cargo_target: Option<String>,
}

impl RustSkips {
    pub(super) fn with_cargo_targets(targets: Vec<Option<String>>) -> Self {
        Self {
            cargo_targets: targets.into(),
            ..Self::default()
        }
    }

    pub(super) fn observe(&mut self, line: &str) -> Option<String> {
        if is_libtest_start(line) {
            if !self.cargo_targets.is_empty() {
                self.current_cargo_target = self.cargo_targets.pop_front().flatten();
            }
            return None;
        }
        if line.starts_with("test result:") {
            let named = std::mem::take(&mut self.libtest);
            let count = crate::log_rules::parse_cargo_target_result(line)?.ignored;
            self.current_cargo_target = None;
            return (count > named).then(|| "cargo".to_owned());
        }
        if let Some((name, reason)) = line
            .strip_prefix("test ")
            .and_then(|s| s.split_once(" ... ignored"))
            && (reason.is_empty() || reason.starts_with(','))
        {
            self.libtest += 1;
            let name = normalize_cargo_doctest_name(name);
            let Some(target) = &self.current_cargo_target else {
                return Some("cargo".to_owned());
            };
            let exact = fingerprint(&format!("test cargo:{target}:{name}"));
            let target = target
                .strip_prefix("package:")
                .map_or(target.as_str(), |scope| {
                    scope
                        .split_once('/')
                        .map_or(target.as_str(), |(_, target)| target)
                });
            let target_alias = fingerprint(&format!("test cargo:{target}:{name}"));
            return Some(format!(
                "cargo-scope:{}:{}:{}",
                digest_prefix(&exact),
                digest_prefix(&target_alias),
                digest_prefix(&fingerprint(&format!("test cargo:{name}"))),
            ));
        }
        if let Some(target) = crate::root_cause::extract_nextest_skipped_target(line) {
            self.nextest += 1;
            return Some(fingerprint(&format!("nextest {target}")));
        }
        if let Some(count) = crate::log_rules::nextest_skip_count(line) {
            let named = std::mem::take(&mut self.nextest);
            return (count > named).then(|| "nextest".to_owned());
        }
        None
    }
}

fn is_libtest_start(line: &str) -> bool {
    let mut words = line.split_whitespace();
    words.next() == Some("running")
        && words
            .next()
            .is_some_and(|count| count.parse::<u64>().is_ok())
        && matches!(words.next(), Some("test" | "tests"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delta::observe;
    use crate::delta::tests::{failed, passed_run};

    #[test]
    fn go_json_uses_terminal_case_events_instead_of_output_text() {
        let failure = observe(
            &failed(
                r#"{"Action":"output","Package":"pkg","Test":"TestSmoke","Output":"file.go:4: error: boom\n"}
{"Action":"fail","Package":"pkg","Test":"TestSmoke"}
{"Action":"fail","Package":"pkg"}"#,
            ),
            false,
        );
        assert_eq!(failure.error_labels.len(), 1);
        assert!(failure.error_labels[0].starts_with("test:"));
        let (before, _) = failure.outcomes.recorded(failure.fingerprints);
        let skip = r#"{"Action":"skip","Package":"pkg","Test":"TestSmoke"}"#;
        let empty = observe(&passed_run(skip), false);
        assert_eq!(empty.tests, "zero");
        assert_eq!(empty.test_count, Some(0));
        let log = format!(
            "{skip}\n{}",
            r#"{"Action":"pass","Package":"other","Test":"TestSmoke"}"#
        );
        let run = observe(&passed_run(&log), false);
        assert_eq!(run.test_count, Some(1));
        let (after, skipped) = run.outcomes.recorded(run.fingerprints);
        assert_eq!(
            skipped_state(&before, &after, &skipped),
            Some("skipped_tests")
        );
    }

    #[test]
    fn go_json_unmatched_filter_is_zero_even_when_the_package_passes() {
        let log = r#"{"Action":"output","Package":"example.org/test","Output":"ok  \texample.org/test\t0.022s [no tests to run]\n"}
{"Action":"pass","Package":"example.org/test"}"#;
        let empty = observe(&passed_run(log), false);
        assert_eq!(empty.tests, "zero");
        assert_eq!(empty.test_count, Some(0));

        let failure = observe(
            &failed(r#"{"Action":"fail","Package":"example.org/test","Test":"TestFoo"}"#),
            false,
        );
        let (before, _) = failure.outcomes.recorded(failure.fingerprints);
        let mixed = format!(
            "{log}\n{}",
            r#"{"Action":"pass","Package":"other","Test":"TestFoo"}"#
        );
        let run = observe(&passed_run(&mixed), false);
        assert_eq!(run.test_count, Some(1));
        let (after, skipped) = run.outcomes.recorded(run.fingerprints);
        assert_eq!(skipped_state(&before, &after, &skipped), Some("incomplete"));
    }

    #[test]
    fn nextest_padded_counters_and_nested_libtest_output_preserve_one_identity() {
        let before = observe(
            &failed(concat!(
                "FAIL [ 0.01s] ( 1/13) demo smoke\n  stdout ───\n\n",
                "    test smoke ... FAILED\n\n    test result: FAILED. 0 passed; 1 failed\n",
                "Summary [ 0.01s] 13 tests run: 12 passed, 1 failed, 0 skipped\n",
                "FAIL [ 0.01s] (13/13) demo smoke\nerror: test run failed\n",
            )),
            false,
        );
        assert_eq!(before.status, "failed");
        assert_eq!(before.fingerprints.len(), 1);
        let (errors, _) = before.outcomes.recorded(before.fingerprints);
        let run = observe(
            &passed_run(concat!(
                "SKIP [         ] (─────) demo smoke\n",
                "Summary [ 0.01s] 12 tests run: 12 passed, 1 skipped\n",
            )),
            false,
        );
        assert_eq!(run.test_count, Some(12));
        let (after, skipped) = run.outcomes.recorded(run.fingerprints);
        assert_eq!(
            skipped_state(&errors, &after, &skipped),
            Some("skipped_tests")
        );
    }

    #[test]
    fn cargo_ignored_cases_keep_target_scope_and_flag_unknown_packages_as_incomplete() {
        fn failure(target: &str) -> BTreeSet<String> {
            let mut outcomes = TestOutcomes::default();
            let diagnostic = outcomes.cargo_failure(Some(target), "smoke");
            outcomes
                .recorded(BTreeSet::from([fingerprint(&diagnostic)]))
                .0
        }

        fn skip(target: Option<&str>) -> BTreeSet<String> {
            let targets = vec![target.map(str::to_owned)];
            let mut rust = RustSkips::with_cargo_targets(targets);
            assert_eq!(rust.observe("running 1 test"), None);
            let skip = rust
                .observe("test smoke ... ignored, pending")
                .expect("named ignored test");
            let mut outcomes = TestOutcomes::default();
            outcomes.skipped.insert(skip);
            outcomes.recorded(BTreeSet::new()).1
        }

        let unique_package_target = failure("--test left");
        let matching_target = skip(Some("test:left"));
        assert_eq!(
            skipped_state(&unique_package_target, &BTreeSet::new(), &matching_target),
            Some("skipped_tests")
        );

        let workspace_target = failure("-p demo --test left");
        let same_target_without_package = skip(Some("test:left"));
        assert_eq!(
            skipped_state(
                &workspace_target,
                &BTreeSet::new(),
                &same_target_without_package
            ),
            Some("incomplete")
        );

        let matching_workspace_target = skip(Some("package:demo/test:left"));
        assert_eq!(
            skipped_state(
                &workspace_target,
                &BTreeSet::new(),
                &matching_workspace_target
            ),
            Some("skipped_tests")
        );

        let different_target = skip(Some("test:right"));
        assert_eq!(
            skipped_state(&workspace_target, &BTreeSet::new(), &different_target),
            None
        );

        let unknown_target = skip(None);
        assert_eq!(
            skipped_state(&workspace_target, &BTreeSet::new(), &unknown_target),
            Some("incomplete")
        );
    }

    #[test]
    fn cargo_target_queue_advances_once_for_each_libtest_run() {
        let mut rust = RustSkips::with_cargo_targets(vec![
            Some("test:left".into()),
            Some("test:right".into()),
        ]);
        assert_eq!(rust.observe("running 1 test"), None);
        assert!(
            rust.observe("test smoke ... ignored")
                .expect("left skip")
                .starts_with("cargo-scope:")
        );
        assert_eq!(
            rust.observe("test result: ok. 0 passed; 0 failed; 1 ignored"),
            None
        );
        assert_eq!(rust.observe("running 1 test"), None);
        let right = rust.observe("test smoke ... ignored").expect("right skip");
        let mut outcomes = TestOutcomes::default();
        outcomes.skipped.insert(right);
        let (_, skips) = outcomes.recorded(BTreeSet::new());
        let left = TestOutcomes::default()
            .recorded(BTreeSet::from([fingerprint("test cargo:test:left: smoke")]))
            .0;
        assert_eq!(skipped_state(&left, &BTreeSet::new(), &skips), None);
    }

    #[test]
    fn package_summaries_do_not_exhaust_the_failure_or_skip_budget() {
        let mut log = String::new();
        for i in 0..=MAX_IDENTITIES {
            log.push_str(&format!("?   \tmod/p{i}\t[no test files]\n"));
        }
        log.push_str("--- PASS: TestLive (0.00s)\nok  \tmod/live\t0.01s\n");
        let run = observe(&passed_run(&log), false);
        assert_eq!(run.status, "passed");
        assert_eq!(run.test_count, Some(1));
        let (after, skipped) = run.outcomes.recorded(run.fingerprints);
        let failure = observe(
            &failed("--- FAIL: TestSmoke (0.00s)\nFAIL\tmod/p0\t0.01s"),
            false,
        );
        let (before, _) = failure.outcomes.recorded(failure.fingerprints);
        assert_eq!(skipped_state(&before, &after, &skipped), Some("incomplete"));
        let compile = observe(&failed("error: broken build"), false);
        assert_eq!(skipped_state(&compile.fingerprints, &after, &skipped), None);
    }

    #[test]
    fn skipped_suite_cannot_hide_a_child_when_a_namesake_still_fails() {
        let baseline = observe(
            &failed(concat!(
                "✖ smoke (1ms)\n✖ suite (2ms)\n✖ smoke (1ms)\n✖ suite (2ms)\n",
                "ℹ tests 2\nℹ fail 2\n✖ failing tests:\n",
                "test at left.mjs:1:1\n✖ smoke (1ms)\ntest at right.mjs:1:1\n✖ smoke (1ms)\n",
            )),
            false,
        );
        let current = observe(
            &failed(concat!(
                "﹣ suite (0.1ms) # SKIP\n✖ smoke (1ms)\n✖ suite (2ms)\n",
                "ℹ tests 1\nℹ fail 1\n✖ failing tests:\n",
                "test at right.mjs:1:1\n✖ smoke (1ms)\n",
            )),
            false,
        );
        let (before, _) = baseline.outcomes.recorded(baseline.fingerprints);
        let (after, skipped) = current.outcomes.recorded(current.fingerprints);
        assert_eq!(before.difference(&after).count(), 1);
        assert_eq!(
            skipped_state(&before, &after, &skipped),
            Some("skipped_tests")
        );
    }
}
