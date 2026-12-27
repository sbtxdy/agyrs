//! In plain Go output the package name follows the individual outcomes.
//! Structured events carry the same information on each completed case.

use super::{MAX_IDENTITIES, Observation, fingerprint};
use crate::log_rules::GoTestEvent;
use std::collections::BTreeSet;

#[derive(Default)]
pub(super) struct GoCases {
    failures: Vec<String>,
    skips: Vec<String>,
    passes: Vec<String>,
    started: BTreeSet<String>,
    verbose: bool,
}

pub(super) fn package_row(line: &str) -> Option<(&str, bool)> {
    let failed = line.starts_with("FAIL\t");
    let rest = line.strip_prefix("FAIL\t").or_else(|| {
        line.strip_prefix("ok")
            .or_else(|| line.strip_prefix('?'))?
            .trim_start_matches(' ')
            .strip_prefix('\t')
    })?;
    Some((rest.split_whitespace().next()?, failed))
}

fn diagnostic(package: Option<&str>, case: &str) -> String {
    match package {
        Some(pkg) => format!("test go:{pkg}: {case}"),
        None => format!("test {case}"),
    }
}

fn record_failure(
    package: Option<&str>,
    name: &str,
    result: &mut Observation,
    samples: &mut Option<&mut Vec<String>>,
) -> bool {
    let diagnostic = diagnostic(package, name);
    if let Some(pkg) = package {
        result.outcomes.go_failure(&diagnostic, pkg);
    }
    result.record_diagnostic(samples, &diagnostic)
}

pub(super) fn record_event(
    event: GoTestEvent,
    result: &mut Observation,
    samples: &mut Option<&mut Vec<String>>,
    collect_errors: bool,
) -> bool {
    match event {
        GoTestEvent::Pass { package, name } => {
            result
                .outcomes
                .record_pass(&diagnostic(Some(&package), &name));
            true
        }
        GoTestEvent::Fail { package, name } if collect_errors => {
            record_failure(Some(&package), &name, result, samples)
        }
        GoTestEvent::PackageFail { .. } => true,
        GoTestEvent::Skip {
            package,
            name: Some(name),
        } => result.record_skip(fingerprint(&diagnostic(Some(&package), &name))),
        GoTestEvent::Skip {
            package,
            name: None,
        } => {
            result.outcomes.opaque_go_package(&package);
            true
        }
        _ => true,
    }
}

impl GoCases {
    pub(super) fn in_verbose_run(&self) -> bool {
        !self.started.is_empty()
    }

    pub(super) fn observe(&mut self, raw: &str) -> bool {
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix("--- PASS: ") {
            // Only subtests have indented status rows. A test log can quote
            // the exact same text as the go test reporter.
            if let Some((name, time)) = rest.rsplit_once(" (")
                && time.ends_with("s)")
                && (raw.starts_with("---") || name.contains('/'))
            {
                self.passes.push(name.to_owned());
            }
            self.verbose = true;
            return true;
        }
        if let Some(name) = raw.strip_prefix("=== RUN ") {
            self.started.insert(name.trim().to_owned());
            self.verbose = true;
            return true;
        }
        let (cases, rest) = if let Some(rest) = line.strip_prefix("--- FAIL:") {
            (&mut self.failures, rest)
        } else if let Some(rest) = line.strip_prefix("--- SKIP:") {
            self.verbose = true;
            (&mut self.skips, rest)
        } else {
            return false;
        };
        // Keep the first overflow so the shared cap reports incomplete.
        if let Some(case) = rest.split_whitespace().next()
            && (self.started.is_empty() || self.started.contains(case))
            && cases.len() <= MAX_IDENTITIES
            && !cases.iter().any(|name| name == case)
        {
            cases.push(case.to_owned());
        }
        true
    }

    pub(super) fn finish(
        &mut self,
        row: Option<(&str, bool)>,
        result: &mut Observation,
        samples: &mut Option<&mut Vec<String>>,
        collect_errors: bool,
    ) -> bool {
        let cases = std::mem::take(self);
        let package = row.map(|(pkg, _)| pkg);
        if let Some(pkg) = package
            && !cases.verbose
        {
            result.outcomes.opaque_go_package(pkg);
        }
        if package.is_some() {
            for name in cases.passes {
                // Preserve standalone outcome snippets, but require a matching
                // start whenever the package supplies verbose RUN markers.
                if cases.started.is_empty() || cases.started.contains(&name) {
                    result.outcomes.record_pass(&diagnostic(package, &name));
                }
            }
        }
        for name in cases.skips {
            if !result.record_skip(fingerprint(&diagnostic(package, &name))) {
                return false;
            }
        }
        if !collect_errors {
            return true;
        }
        // A stray failure before an ok row belongs to an unknown package.
        let failed_package = row.and_then(|(pkg, failed)| failed.then_some(pkg));
        if let Some(pkg) = failed_package
            && cases.failures.is_empty()
        {
            return result.record_diagnostic(samples, &format!("test go:{pkg}"));
        }
        cases
            .failures
            .iter()
            .all(|case| record_failure(failed_package, case, result, samples))
    }
}
