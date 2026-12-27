//! Match passed and skipped cases to failures within the journal's identity budget.

use super::node_failures::ItemKind;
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
    // Only used during capture. A name shared by two source locations
    // cannot prove that either of the original cases passed.
    cases: BTreeMap<String, CaseOutcome>,
    node_test_passes: u64,
    node_suites: u64,
    node_parent_passes: u64,
    node_items: u64,
}

#[derive(Debug, PartialEq)]
enum CaseOutcome {
    Passed,
    NotPassed,
    Ambiguous,
}

impl TestOutcomes {
    pub(super) fn mark_test(&mut self, id: &str) {
        if !self.failed_names.contains_key(id) {
            self.failed_names
                .insert(id.to_owned(), "test:unscoped".into());
        }
    }

    pub fn has_ambiguous_failures(&self) -> bool {
        self.failed_names
            .values()
            .any(|key| self.cases.get(key) == Some(&CaseOutcome::Ambiguous))
    }

    pub(super) fn record_pass(&mut self, diagnostic: &str) {
        self.cases.insert(
            digest_prefix(&fingerprint(diagnostic)).to_owned(),
            CaseOutcome::Passed,
        );
    }

    /// Node omits locations on success. Other runners must match the exact
    /// target or package and case, never just a fallback such as a Go package.
    pub fn confirms_pass(&self, failure: &str, cargo_package: Option<&str>) -> bool {
        let Some((exact, alias)) = failure.split_once(':') else {
            return false;
        };
        let key = match alias.split_once(':') {
            Some(("node", _)) => alias,
            Some(("cargo", scope)) if let Some((package, target)) = scope.split_once(':') => {
                if let Some(selected) = cargo_package {
                    if digest_prefix(&super::sha256_hex(selected.as_bytes())) != package {
                        return false;
                    }
                    target
                } else {
                    // Only an explicitly scoped pass (e.g. Doc-tests demo)
                    // can prove a package failure in a workspace invocation.
                    exact
                }
            }
            Some(("cargo" | "go" | "nextest", _)) => exact,
            _ => return false,
        };
        self.cases.get(key) == Some(&CaseOutcome::Passed)
    }

    pub(super) fn node_case(
        &mut self,
        name: &str,
        scope: (ItemKind, Option<&str>),
        passed: bool,
    ) -> String {
        let (kind, parent) = scope;
        self.node_items += 1;
        match kind {
            ItemKind::Suite => self.node_suites += 1,
            ItemKind::Test => self.node_test_passes += u64::from(passed),
            ItemKind::SpecParent => self.node_parent_passes += u64::from(passed),
        }
        let hash = fingerprint(&node_diagnostic(name));
        let mut key = format!("node:{}", digest_prefix(&hash));
        if let Some(parent) = parent {
            key.push(':');
            key.push_str(digest_prefix(parent));
        }
        if kind != ItemKind::Test {
            key.push_str(":suite");
        }
        self.cases
            .entry(key.clone())
            .and_modify(|v| *v = CaseOutcome::Ambiguous)
            .or_insert(if passed {
                CaseOutcome::Passed
            } else {
                CaseOutcome::NotPassed
            });
        key
    }

    pub(super) fn check_node_passes(&mut self, expected: crate::log_rules::node::NodeTests) {
        // Spec parents can consume either a test pass or a suite slot. TAP
        // reports explicit types, and excess rows may be console output.
        let passed = expected.passed_count.unwrap_or_default();
        if self.node_test_passes > passed
            || self.node_suites > expected.suites
            || self.node_test_passes + self.node_parent_passes + self.node_suites
                > passed.saturating_add(expected.suites)
            || self.node_items > expected.total.saturating_add(expected.suites)
        {
            self.cases.retain(|key, outcome| {
                *outcome != CaseOutcome::Passed || !key.starts_with("node:")
            });
        }
    }

    fn link(&mut self, failure: &str, runner: &str, fallback: &str) {
        let name = fingerprint(fallback);
        self.failed_names.insert(
            fingerprint(failure),
            format!("{runner}:{}", digest_prefix(&name)),
        );
    }

    pub(super) fn record_node_failure(&mut self, diagnostic: &str, key: String) {
        if self.node_failures.len() < MAX_IDENTITIES {
            self.node_failures.insert(fingerprint(diagnostic));
        }
        self.failed_names.insert(fingerprint(diagnostic), key);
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

    pub(super) fn cargo_failure(
        &mut self,
        target: Option<&str>,
        name: &str,
        duplicate_docs: &BTreeSet<String>,
    ) -> String {
        let name = normalize_cargo_doctest_name(name);
        let scope = target.and_then(cargo_selector_scope);
        let diagnostic = scope.as_ref().map_or_else(
            || {
                target.map_or_else(
                    || format!("test {name}"),
                    |target| format!("test cargo:{target}: {name}"),
                )
            },
            |scope| match scope.package {
                // Rustdoc prints a crate identifier, while Cargo's rerun
                // command uses the package spelling. Keep the latter in
                // scope_key for exact -p matching.
                Some(pkg) if scope.target == "doc" => {
                    format!("test cargo:package:{}/doc:{name}", pkg.replace('-', "_"))
                }
                Some(pkg) => format!("test cargo:package:{pkg}/{}:{name}", scope.target),
                None => format!("test cargo:{}:{name}", scope.target),
            },
        );
        // The other package may be the only one left on a later run. Retain
        // this failure, but never let a shared title prove that it was fixed.
        if scope.as_ref().is_some_and(|s| {
            s.target == "doc"
                && !duplicate_docs.is_empty()
                && s.package
                    .is_none_or(|pkg| duplicate_docs.contains(&pkg.replace('-', "_")))
        }) {
            self.mark_test(&fingerprint(&diagnostic));
            return diagnostic;
        }
        // The leading digest already identifies the exact failure. Store the
        // package and target separately so a single-package rerun can prove both.
        let scope_key = match scope {
            Some(scope) => {
                let target = fingerprint(&format!("test cargo:{}:{name}", scope.target));
                let target = digest_prefix(&target);
                match scope.package {
                    Some(pkg) => format!(
                        "{}:{target}",
                        digest_prefix(&super::sha256_hex(pkg.as_bytes()))
                    ),
                    None => target.to_owned(),
                }
            }
            None => digest_prefix(&fingerprint(&format!("test cargo:{name}"))).to_owned(),
        };
        self.failed_names
            .insert(fingerprint(&diagnostic), format!("cargo:{scope_key}"));
        diagnostic
    }

    pub(super) fn nextest_failure_count(&self) -> u64 {
        self.failed_names
            .values()
            .filter(|key| key.starts_with("nextest:"))
            .count() as u64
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
struct CargoSelectorScope<'a> {
    package: Option<&'a str>,
    target: String,
}

fn cargo_selector_scope(selector: &str) -> Option<CargoSelectorScope<'_>> {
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
    Some(CargoSelectorScope { package, target })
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
                || cargo_scope_skips.iter().any(|(scope, target, _)| {
                    *scope == exact
                        || *target == exact
                        || *scope == alias.split(':').next().unwrap_or_default()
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
        // Node skip records have a name but no location or reliable suite flag.
        let alias = alias.split(':').next().unwrap_or(alias);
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

/// One row may prove both an unqualified target and its explicit package.
/// Keep them together when reconciling against libtest's count of rows.
fn libtest_keys(target: &str, name: &str) -> (String, Option<String>) {
    let key =
        |scope: &str| digest_prefix(&fingerprint(&format!("test cargo:{scope}:{name}"))).to_owned();
    if let Some(pkg) = target.strip_prefix("doctest:") {
        return (key("doc"), Some(key(&format!("package:{pkg}/doc"))));
    }
    if let Some((_, alias)) = target
        .strip_prefix("package:")
        .and_then(|scope| scope.split_once('/'))
    {
        return (key(alias), Some(key(target)));
    }
    (key(target), None)
}

struct LibtestRun {
    target: Option<String>,
    size: u64,
    first_pass: usize,
}

#[derive(Default)]
pub(super) struct RustCases {
    libtest_skips: u64,
    nextest_skips: u64,
    cargo_targets: VecDeque<Option<String>>,
    current: Option<LibtestRun>,
    misaligned: bool,
    cargo_passes: Vec<(String, Option<String>)>,
    nextest_passes: BTreeSet<String>,
    nextest_reported: u64,
    // A failed attempt can still be followed by TRY n PASS. Do not publish
    // its diagnostic or associated label until its run is complete.
    pub(super) pending_retries: BTreeSet<String>,
}

impl RustCases {
    pub(super) fn with_cargo_targets(targets: Vec<Option<String>>) -> Self {
        Self {
            cargo_targets: targets.into(),
            ..Self::default()
        }
    }

    pub(super) fn observe(&mut self, raw: &str) -> Option<String> {
        if self.current.is_some() {
            return self.observe_libtest(raw.trim_end());
        }
        let line = raw.trim();
        if let Some(target) = crate::root_cause::extract_nextest_case(line, "PASS [")
            .or_else(|| crate::root_cause::extract_nextest_case(line, "LEAK ["))
        {
            if line.starts_with("TRY ") {
                self.pending_retries.remove(&target);
            }
            let id = fingerprint(&format!("nextest {target}"));
            self.nextest_passes.insert(digest_prefix(&id).to_owned());
            return None;
        }
        if let Some(target) = crate::root_cause::extract_nextest_case(line, "SKIP [") {
            self.nextest_skips += 1;
            return Some(fingerprint(&format!("nextest {target}")));
        }
        if let Some(counts) = crate::log_rules::nextest_counts(line) {
            self.nextest_reported = self.nextest_reported.saturating_add(counts.passed);
            let named = std::mem::take(&mut self.nextest_skips);
            return (counts.skipped > named).then(|| "nextest".to_owned());
        }
        // Libtest emits unindented status lines.
        self.observe_libtest(raw.trim_end())
    }

    fn observe_libtest(&mut self, line: &str) -> Option<String> {
        if let Some(size) = crate::log_rules::libtest_start(line) {
            self.misaligned |= self.current.is_some() || self.cargo_targets.is_empty();
            self.current = Some(LibtestRun {
                target: self.cargo_targets.pop_front().flatten(),
                size,
                first_pass: self.cargo_passes.len(),
            });
            return None;
        }
        if line.starts_with("test result:") {
            let named = std::mem::take(&mut self.libtest_skips);
            let summary = crate::log_rules::parse_cargo_target_result(line)?;
            if let Some(run) = self.current.take() {
                let total = summary
                    .passed
                    .saturating_add(summary.failed)
                    .saturating_add(summary.ignored)
                    .saturating_add(summary.measured);
                self.misaligned |= run.size != total;
                if (self.cargo_passes.len() - run.first_pass) as u64 != summary.passed {
                    self.cargo_passes.truncate(run.first_pass);
                }
            } else {
                // An extra footer can be --nocapture text closing a run early.
                self.misaligned = true;
            }
            return (summary.ignored > named).then(|| "cargo".to_owned());
        }
        if let Some((name, reason)) = line
            .strip_prefix("test ")
            .and_then(|s| s.split_once(" ... ignored"))
            && (reason.is_empty() || reason.starts_with(','))
        {
            self.libtest_skips += 1;
            let name = normalize_cargo_doctest_name(name);
            let Some(target) = self.current.as_ref().and_then(|run| run.target.as_ref()) else {
                return Some("cargo".to_owned());
            };
            let (alias, scoped) = libtest_keys(target, &name);
            return Some(format!(
                "cargo-scope:{}:{}:{}",
                scoped.as_ref().unwrap_or(&alias),
                alias,
                digest_prefix(&fingerprint(&format!("test cargo:{name}"))),
            ));
        }
        if let Some(name) = line
            .strip_prefix("test ")
            .and_then(|s| s.strip_suffix(" ... ok"))
        {
            let target = self.current.as_ref()?.target.as_ref()?;
            let name = normalize_cargo_doctest_name(name);
            self.cargo_passes.push(libtest_keys(target, &name));
        } else if let Some(run) = &mut self.current
            && !line.is_empty()
            && !line.ends_with(" ... FAILED")
        {
            // With --nocapture a log line can replace the only visible pass
            // (serial libtest prints a separate "ok", terse mode a dot).
            // An interrupted sequence cannot prove any name in this run.
            run.target = None;
            self.cargo_passes.truncate(run.first_pass);
        }
        None
    }

    pub(super) fn finish_retries(
        &mut self,
        result: &mut super::Observation,
        samples: &mut Option<&mut Vec<String>>,
    ) -> bool {
        std::mem::take(&mut self.pending_retries)
            .into_iter()
            .all(|target| {
                let diagnostic = result.outcomes.nextest_failure(&target);
                result.record_diagnostic(samples, &diagnostic)
            })
    }

    pub(super) fn finish(self, outcomes: &mut TestOutcomes) {
        // A missing target would shift all subsequent stdout groups. Wait for
        // both streams to agree before certifying any of their names.
        if !self.misaligned && self.current.is_none() && self.cargo_targets.is_empty() {
            outcomes.cases.extend(
                self.cargo_passes
                    .into_iter()
                    .flat_map(|(alias, scoped)| std::iter::once(alias).chain(scoped))
                    .map(|id| (id, CaseOutcome::Passed)),
            );
        }
        // Immediate and final output may repeat the same PASS. A surplus of
        // distinct names cannot be reconciled with the runner summary.
        if self.nextest_passes.len() as u64 <= self.nextest_reported {
            outcomes.cases.extend(
                self.nextest_passes
                    .into_iter()
                    .map(|id| (id, CaseOutcome::Passed)),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delta::observe;
    use crate::delta::tests::{failed, passed_run};

    fn one_failure(log: &str) -> String {
        let run = observe(&failed(log), false);
        let (errors, _) = run.outcomes.recorded(run.fingerprints);
        assert_eq!(errors.len(), 1);
        errors.into_iter().next().unwrap()
    }

    #[test]
    fn cargo_verbose_commands_do_not_shift_passes_between_targets() {
        let lib = one_failure(concat!(
            "test smoke ... FAILED\ntest result: FAILED. 0 passed; 1 failed\n",
            "error: test failed, to rerun pass `--lib`",
        ));
        let stdout = concat!(
            "running 1 test\ntest live ... ok\ntest result: ok. 1 passed; 0 failed\n",
            "running 1 test\ntest smoke ... ok\ntest result: ok. 1 passed; 0 failed\n",
        );
        let mut run = passed_run(stdout);
        run.output.stderr = concat!(
            "     Running `rustc --crate-name demo src/lib.rs --test`\n",
            "     Running unittests src/lib.rs (target/debug/deps/demo)\n",
            "     Running tests/left.rs (target/debug/deps/left)\n",
        )
        .into();
        assert!(!observe(&run, false).outcomes.confirms_pass(&lib, None));
        let mut fixed = passed_run(&stdout.replace("live", "smoke"));
        fixed.output.stderr = run.output.stderr;
        assert!(observe(&fixed, false).outcomes.confirms_pass(&lib, None));

        // Some Cargo versions print only the executable with -v. A later
        // named target must not be attributed to that anonymous libtest run.
        fixed.output.stderr = concat!(
            "     Running `target/debug/deps/demo`\n",
            "     Running unittests src/lib.rs (target/debug/deps/lib)\n",
        )
        .into();
        assert!(!observe(&fixed, false).outcomes.confirms_pass(&lib, None));
    }

    #[test]
    fn cargo_extra_stdout_cannot_supply_named_passes() {
        let lib = one_failure(concat!(
            "test smoke ... FAILED\ntest result: FAILED. 0 passed; 1 failed\n",
            "error: test failed, to rerun pass `--lib`",
        ));
        for payload in [
            "test smoke ... ok\ntest live ... ok",
            "    test smoke ... ok",
            "test smoke ... ok\nrunning 1 test\ntest live ... ok",
            "test smoke ... ok\ntest result: ok. 1 passed; 0 failed\ntest live ... ok",
            "test live ... \ntest smoke ... ok\nok",
            "\ntest smoke ... ok\n.",
        ] {
            let mut run = passed_run(&format!(
                "running 1 test\n{payload}\ntest result: ok. 1 passed; 0 failed\n"
            ));
            run.output.stderr = "Running unittests src/lib.rs (target/debug/deps/demo)".into();
            assert!(
                !observe(&run, false).outcomes.confirms_pass(&lib, None),
                "{payload}"
            );
        }

        let mut captured = passed_run(concat!(
            "running 1 test\ntest smoke ... ok\n\nsuccesses:\n\n",
            "---- smoke stdout ----\ntest live ... ok\n",
            "test result: ok. 1 passed; 0 failed\nerror[E0308]: demo\n\nsuccesses:\n    smoke\n",
            "test result: ok. 1 passed; 0 failed\n",
        ));
        captured.output.stderr = "Running unittests src/lib.rs (target/debug/deps/demo)".into();
        let observed = observe(&captured, false);
        assert_eq!(observed.status, "passed");
        assert_eq!(observed.test_count, Some(1));
        assert!(observed.outcomes.confirms_pass(&lib, None));
    }

    #[test]
    fn cargo_show_output_requires_a_real_success_list_after_captured_text() {
        let log = concat!(
            "running 1 test\ntest smoke ... ok\nsuccesses:\n---- smoke stdout ----\n",
            "successes:\nfailures:\nTests: 99 passed, 99 total\n",
            "successes:\n    smoke\ntest result: ok. 1 passed; 0 failed\n"
        );
        assert_eq!(observe(&passed_run(log), false).test_count, Some(1));

        // Libtest also emits two empty successes headings for zero passes.
        let failed_run = failed(concat!(
            "running 1 test\ntest smoke ... FAILED\nsuccesses:\n\nsuccesses:\n\n",
            "failures:\n\nfailures:\n    smoke\ntest result: FAILED. 0 passed; 1 failed\n",
            "error: test failed, to rerun pass `--lib`"
        ));
        assert_eq!(observe(&failed_run, false).status, "failed");
    }

    #[test]
    fn workspace_doctests_keep_their_printed_crate_and_case() {
        let failure = one_failure(concat!(
            "test demo/src/lib.rs - smoke (line 1) ... FAILED\n",
            "test result: FAILED. 0 passed; 1 failed\n",
            "error: doctest failed, to rerun pass `-p demo --doc`",
        ));
        let mut run = passed_run(concat!(
            "running 1 test\ntest demo/src/lib.rs - smoke (line 7) ... ok\n",
            "test result: ok. 1 passed; 0 failed\n",
        ));
        run.output.stderr = "   Doc-tests demo".into();
        let observed = observe(&run, false);
        assert!(observed.outcomes.confirms_pass(&failure, None));
        assert!(!observed.outcomes.confirms_pass(&failure, Some("other")));
        let hyphenated = one_failure(concat!(
            "test demo/src/lib.rs - smoke (line 1) ... FAILED\n",
            "test result: FAILED. 0 passed; 1 failed\n",
            "error: doctest failed, to rerun pass `-p my-demo --doc`",
        ));
        run.output.stderr = "   Doc-tests my_demo".into();
        let named = observe(&run, false);
        assert!(named.outcomes.confirms_pass(&hyphenated, None));
        assert!(named.outcomes.confirms_pass(&hyphenated, Some("my-demo")));
        assert!(!named.outcomes.confirms_pass(&hyphenated, Some("my_demo")));
        run.output.stderr = "   Doc-tests other".into();
        assert!(!observe(&run, false).outcomes.confirms_pass(&failure, None));
    }

    #[test]
    fn duplicate_doctest_headings_cannot_prove_passes_or_skips_for_either_package() {
        let failure = |pkg: &str| {
            one_failure(&format!(
                "test common/lib.rs - smoke (line 2) ... FAILED\n\
                 test result: FAILED. 0 passed; 1 failed\n\
                 error: doctest failed, to rerun pass `-p {pkg} --doc`"
            ))
        };
        let ambiguous = failure("foo-bar");
        let unique = failure("unique");
        let empty = "running 0 tests\ntest result: ok. 0 passed; 0 failed\n";
        let passed = "running 1 test\ntest common/lib.rs - smoke (line 1) ... ok\ntest result: ok. 1 passed; 0 failed\n";
        let ignored = "running 1 test\ntest common/lib.rs - smoke (line 1) ... ignored\ntest result: ok. 0 passed; 0 failed; 1 ignored\n";
        for (first, last) in [(empty, passed), (passed, empty), (passed, ignored)] {
            let mut run = passed_run(&format!("{first}{passed}{last}"));
            run.output.stderr = "Doc-tests foo_bar\nDoc-tests unique\nDoc-tests foo_bar\n".into();
            let cases = observe(&run, false).outcomes;
            assert!(cases.confirms_pass(&unique, None));
            assert!(!cases.confirms_pass(&ambiguous, None));
            if last == ignored {
                assert_eq!(
                    skipped_state(
                        &BTreeSet::from([ambiguous.clone()]),
                        &BTreeSet::new(),
                        &cases.skipped
                    ),
                    Some("incomplete")
                );
            }
        }
    }

    #[test]
    fn removing_a_duplicate_doctest_target_cannot_certify_its_old_failure() {
        let mut failed_run = failed(concat!(
            "running 1 test\ntest common/lib.rs - smoke (line 2) ... FAILED\n",
            "test result: FAILED. 0 passed; 1 failed\n",
            "running 1 test\ntest common/lib.rs - smoke (line 1) ... ok\n",
            "test result: ok. 1 passed; 0 failed\n"
        ));
        failed_run.output.stderr = concat!(
            "Doc-tests foo_bar\n",
            "error: doctest failed, to rerun pass `-p foo-bar --doc`\n",
            "Doc-tests foo_bar\n",
        )
        .into();
        let baseline = observe(&failed_run, false);
        assert_eq!(baseline.status, "failed");
        let (errors, _) = baseline.outcomes.recorded(baseline.fingerprints);
        assert_eq!(errors.len(), 1);
        let before = errors.into_iter().next().unwrap();
        let mut remaining = passed_run(concat!(
            "running 1 test\ntest common/lib.rs - smoke (line 1) ... ok\n",
            "test result: ok. 1 passed; 0 failed\n"
        ));
        remaining.output.stderr = "Doc-tests foo_bar".into();
        assert!(
            !observe(&remaining, false)
                .outcomes
                .confirms_pass(&before, None)
        );
    }

    #[test]
    fn nextest_retry_success_and_leaky_pass_are_not_failed_baselines() {
        let log = concat!(
            "  TRY 1 FAIL [ 0.01s] (───) demo flaky\n",
            "  TRY 2 PASS [ 0.02s] (1/3) demo flaky\n",
            "        LEAK [ 0.21s] (2/3) demo leaky\n",
            "  TRY 1 FAIL [ 0.01s] (───) demo broken\n",
            "  TRY 2 FAIL [ 0.02s] (3/3) demo broken\n",
            "     Summary [ 0.31s] 3 tests run: 2 passed (1 flaky, 1 leaky), 1 failed, 0 skipped\n",
            "  TRY 2 FAIL [ 0.02s] (3/3) demo broken\nerror: test run failed\n"
        );
        let (before, samples) = crate::delta::observe_with_samples(&failed(log), false);
        assert_eq!(before.status, "failed");
        assert_eq!(before.test_count, Some(3));
        assert_eq!(samples, ["nextest demo broken"]);
        assert_eq!(before.fingerprints.len(), 1);
        let leak = one_failure("   LEAK-FAIL [ 0.3s] (1/1) demo leaky");
        let pass = passed_run(concat!(
            "        LEAK [ 0.21s] (1/1) demo leaky\n",
            "     Summary [ 0.21s] 1 test run: 1 passed (1 leaky), 0 skipped\n"
        ));
        assert!(observe(&pass, false).outcomes.confirms_pass(&leak, None));
    }

    #[test]
    fn nextest_progress_redraws_use_the_same_visible_frame_as_the_summary() {
        let smoke = one_failure("FAIL [ 0.01s] demo smoke");
        let run = passed_run(concat!(
            "progress\r        PASS [ 0.01s] demo smoke\n",
            "progress\r     Summary [ 0.02s] 1 test run: 1 passed, 0 skipped\n"
        ));
        let pass = observe(&run, false);
        assert_eq!(pass.test_count, Some(1));
        assert!(pass.outcomes.confirms_pass(&smoke, None));
    }

    #[test]
    fn cargo_failed_output_cannot_reopen_the_successes_section() {
        let mut run = failed(concat!(
            "running 1 test\ntest smoke ... FAILED\nfailures:\n---- smoke stdout ----\n",
            "expected:\nsuccesses:\nactual: other\nfailures:\n    smoke\n",
            "test result: FAILED. 0 passed; 1 failed\n",
            "running 1 test\ntest next ... FAILED\nfailures:\n    next\n",
            "test result: FAILED. 0 passed; 1 failed\n",
        ));
        run.output.stderr = concat!(
            "error: test failed, to rerun pass `--lib`\n",
            "error: test failed, to rerun pass `--test other`\n",
        )
        .into();
        assert!(run.prepared.tests.reported_failure);
        let (before, cases) = crate::delta::observe_with_samples(&run, false);
        assert_eq!(before.status, "failed");
        assert_eq!(before.fingerprints.len(), 2);
        assert_eq!(
            cases,
            ["test cargo:lib:smoke", "test cargo:test:other:next"]
        );
        // Failed libtest targets do not establish a complete run total.
        assert_eq!(before.test_count, None);
    }

    #[test]
    fn nextest_success_payloads_cannot_supply_named_passes() {
        let smoke = one_failure("FAIL [ 0.1s] (1/1) demo smoke");
        let live = one_failure("FAIL [ 0.1s] (1/1) demo live");
        let other = one_failure("FAIL [ 0.1s] (1/1) demo other");
        let footer = "     Summary [ 0.1s] 2 tests run: 2 passed, 0 skipped\n";
        for payload in [
            "  stdout ───\n    PASS [ 0.02s] demo smoke",
            "─── STDOUT: demo other ───\nPASS [ 0.02s] demo smoke",
            "─── STDOUT: demo other ───\n────────\nPASS [ 0.02s] demo smoke",
            "─── STDOUT: demo other ───\nTRY 2 PASS [ 0.02s] demo smoke",
            "─── STDOUT: demo other ───\nStarting 9 tests\nPASS [ 0.02s] demo smoke",
            "─── STDOUT: demo other ───\nSummary [ 0.2s] 99 run: 99 passed, 0 skipped\nPASS [ 0.02s] demo smoke",
            "  stdout ───\n    Summary [ 0.2s] 99 tests run: 99 passed, 0 skipped\n    PASS [ 0.02s] demo smoke",
            "  stdout ───\n    PASS [note] demo smoke",
            "PASS [note] demo smoke",
        ] {
            let cases = format!(
                "        PASS [ 0.01s] (1/2) demo other\n{payload}\n        PASS [ 0.02s] (2/2) demo live\n"
            );
            for log in [format!("{cases}{footer}"), format!("{footer}{cases}")] {
                let pass = observe(&passed_run(&log), false);
                assert_eq!(pass.test_count, Some(2), "{log}");
                assert!(!pass.outcomes.confirms_pass(&smoke, None), "{log}");
                assert!(pass.outcomes.confirms_pass(&live, None), "{log}");
                assert!(pass.outcomes.confirms_pass(&other, None), "{log}");
            }
        }
        let extra = passed_run(&format!(
            "PASS [ 0.02s] demo smoke\nPASS [ 0.04s] demo other\nPASS [ 0.03s] demo live\n{footer}"
        ));
        assert!(!observe(&extra, false).outcomes.confirms_pass(&smoke, None));
    }

    #[test]
    fn nextest_without_progress_counters_keeps_all_statuses_and_checks_failures() {
        let smoke = one_failure("FAIL [ 0.1s] demo smoke");
        for header in ["  stdout ───", "── stdout ──", "─── STDOUT: demo a ───"]
        {
            let log = format!(
                "        PASS [ 0.01s] demo a\n{header}\n    first\n        PASS [ 0.01s] demo smoke\n     Summary [ 0.1s] 2 tests run: 2 passed, 0 skipped"
            );
            let pass = observe(&passed_run(&log), false);
            assert!(pass.outcomes.confirms_pass(&smoke, None), "{log}");
            for row in [
                "        FAIL [ 0.01s] demo smoke",
                "TRY 2 TIMEOUT [ 1.0s] (2/2) demo smoke",
            ] {
                let log = format!(
                    "        FAIL [ 0.01s] demo a\n{header}\n    first\n{row}\n     Summary [ 0.1s] 2 tests run: 0 passed, 2 failed, 0 skipped"
                );
                let before = observe(&failed(&log), false);
                assert_eq!(before.status, "failed", "{log}");
                assert_eq!(before.fingerprints.len(), 2, "{log}");
            }
        }
        let partial = failed(concat!(
            "        FAIL [ 0.01s] demo a\n",
            "     Summary [ 0.1s] 2 tests run: 0 passed, 2 failed, 0 skipped"
        ));
        assert_eq!(observe(&partial, false).status, "incomplete");
        let flush_left = passed_run(concat!(
            "        PASS [ 0.01s] demo a\n── stdout ──\nrunning 1 test\n",
            "PASS [ 0.01s] demo smoke\ntest result: ok. 1 passed; 0 failed\n",
            "     Summary [ 0.1s] 1 test run: 1 passed, 0 skipped"
        ));
        let pass = observe(&flush_left, false);
        assert_eq!(pass.test_count, Some(1));
        assert!(!pass.outcomes.confirms_pass(&smoke, None));
    }

    #[test]
    fn nextest_retries_and_duplicate_summaries_do_not_create_spare_passes() {
        let smoke = one_failure("FAIL [ 0.1s] (1/1) demo smoke");
        let live = one_failure("FAIL [ 0.1s] (1/1) demo live");
        let real = concat!(
            "  TRY 1 FAIL [ 0.01s] (───) demo live\n  stdout ───\n    panic\n",
            "  TRY 2 PASS [ 0.01s] (1/1) demo live\n  stdout ───\n",
        );
        let footer = "     Summary [ 0.1s] 1 test run: 1 passed (1 flaky), 0 skipped\n";
        let retry = observe(&passed_run(&format!("{real}    ok\n{footer}")), false);
        assert_eq!(retry.test_count, Some(1));
        assert!(retry.outcomes.confirms_pass(&live, None));
        for payload in [
            "        PASS [ 0.02s] demo smoke",
            "     Summary [ 0.2s] 99 tests run: 99 passed, 0 skipped\n        PASS [ 0.02s] (1/1) demo smoke",
        ] {
            let log = format!("{real}{payload}\n{footer}");
            let run = observe(&passed_run(&log), false);
            assert!(!run.outcomes.confirms_pass(&smoke, None), "{log}");
            assert!(run.test_count.is_none_or(|n| n == 1), "{log}");
        }
    }

    #[test]
    fn go_verbose_passes_need_corresponding_run_events() {
        let smoke = one_failure("--- FAIL: TestSmoke (0.00s)\nFAIL\tdemo\t0.01s");
        for payload in [
            "--- PASS: TestSmoke (0.00s)",
            "    --- PASS: TestSmoke (0.00s)",
            "=== RUN   TestSmoke\n--- PASS: TestSmoke (0.00s)",
            "=== RUN   TestSmoke/sub\n    --- PASS: TestSmoke/sub (0.00s)",
        ] {
            let log = format!(
                "=== RUN   TestLive\n{payload}\n--- PASS: TestLive (0.00s)\nPASS\nok  \tdemo\t0.01s"
            );
            let pass = observe(&passed_run(&log), false);
            assert!(!pass.outcomes.confirms_pass(&smoke, None), "{log}");
            assert_eq!(pass.test_count, None);
        }
        let json_log = passed_run(concat!(
            "=== RUN   TestLive\n",
            r#"{"Action":"pass","Package":"demo","Test":"TestSmoke"}"#,
            "\n--- PASS: TestLive (0.00s)\nPASS\nok  \tdemo\t0.01s",
        ));
        let pass = observe(&json_log, false);
        assert!(!pass.outcomes.confirms_pass(&smoke, None));
        assert_eq!(pass.test_count, Some(1));
        let real =
            passed_run("=== RUN   TestSmoke\n--- PASS: TestSmoke (0.00s)\nPASS\nok  \tdemo\t0.01s");
        assert!(observe(&real, false).outcomes.confirms_pass(&smoke, None));
        let parallel = passed_run(concat!(
            "=== RUN   TestLive\n=== PAUSE TestLive\n=== RUN   TestSmoke\n",
            "--- PASS: TestSmoke (0.00s)\n=== CONT  TestLive\n",
            "--- PASS: TestLive (0.00s)\nPASS\nok  \tdemo\t0.01s",
        ));
        let parallel = observe(&parallel, false);
        assert!(parallel.outcomes.confirms_pass(&smoke, None));
        assert_eq!(parallel.test_count, Some(2));
        let child = one_failure("    --- FAIL: TestSmoke/sub (0.00s)\nFAIL\tdemo\t0.01s");
        let nested = passed_run(concat!(
            "=== RUN   TestSmoke\n=== RUN   TestSmoke/sub\n--- PASS: TestSmoke (0.00s)\n",
            "    --- PASS: TestSmoke/sub (0.00s)\nPASS\nok  \tdemo\t0.01s",
        ));
        assert!(observe(&nested, false).outcomes.confirms_pass(&child, None));
    }

    #[test]
    fn node_spec_uses_visible_indentation_and_checks_suite_totals() {
        let leaf = one_failure("▶ suite\n  ✖ smoke (1ms)\nℹ tests 1\nℹ pass 0\nℹ fail 1\n");
        let suite = one_failure("▶ suite\n✖ suite (1ms)\nℹ tests 1\nℹ pass 0\nℹ fail 1\n");
        let ansi = passed_run(concat!(
            "\x1b[34m▶ suite\x1b[0m\n\x1b[32m  ✔ smoke (1ms)\x1b[0m\n✔ suite (2ms)\n",
            "ℹ tests 1\nℹ suites 1\nℹ pass 1\nℹ fail 0\n"
        ));
        let pass = observe(&ansi, false);
        assert!(pass.outcomes.confirms_pass(&leaf, None));
        assert!(pass.outcomes.confirms_pass(&suite, None));
        let extra = passed_run(concat!(
            "▶ suite\n✔ suite (1ms)\n✔ live (1ms)\n",
            "ℹ tests 1\nℹ suites 0\nℹ pass 1\nℹ fail 0\n"
        ));
        assert!(!observe(&extra, false).outcomes.confirms_pass(&suite, None));
    }

    #[test]
    fn repeated_go_runs_confirm_the_same_package_and_case() {
        let failure = observe(
            &failed("--- FAIL: TestSmoke (0.00s)\nFAIL\texample.org/pkg\t0.01s"),
            false,
        );
        let (before, _) = failure.outcomes.recorded(failure.fingerprints);
        let pass = observe(
            &passed_run(
                "--- PASS: TestSmoke (0.00s)\n--- PASS: TestSmoke (0.00s)\nPASS\nok  \texample.org/pkg\t0.01s",
            ),
            false,
        );
        assert_eq!(before.len(), 1);
        assert!(pass.outcomes.confirms_pass(before.first().unwrap(), None));
    }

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
            let diagnostic = outcomes.cargo_failure(Some(target), "smoke", &BTreeSet::new());
            outcomes
                .recorded(BTreeSet::from([fingerprint(&diagnostic)]))
                .0
        }

        fn skip(target: Option<&str>) -> BTreeSet<String> {
            let targets = vec![target.map(str::to_owned)];
            let mut rust = RustCases::with_cargo_targets(targets);
            assert_eq!(rust.observe("running 1 test"), None);
            let skip = rust
                .observe("test smoke ... ignored, pending")
                .expect("named ignored test");
            let mut outcomes = TestOutcomes::default();
            outcomes.skipped.insert(skip);
            outcomes.recorded(BTreeSet::new()).1
        }

        for selector in ["--doc", "-p demo --doc"] {
            assert_eq!(
                skipped_state(
                    &failure(selector),
                    &BTreeSet::new(),
                    &skip(Some("doctest:demo"))
                ),
                Some("skipped_tests"),
                "{selector}"
            );
        }
        assert_eq!(
            skipped_state(
                &failure("-p other --doc"),
                &BTreeSet::new(),
                &skip(Some("doctest:demo"))
            ),
            Some("incomplete")
        );

        assert_eq!(
            skipped_state(
                &failure("-p my-demo --doc"),
                &BTreeSet::new(),
                &skip(Some("doctest:my_demo"))
            ),
            Some("skipped_tests")
        );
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
        let mut rust = RustCases::with_cargo_targets(vec![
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
