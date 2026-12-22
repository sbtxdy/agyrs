//! Node's spec reporter gives test locations in its trailing failure recap.
//! TAP puts the same locations in the YAML block immediately after failed items.
use super::{ANSI, TestOutcomes, node_diagnostic};
use crate::log_rules::node::{Outcome, SpecRecap, outcome};
use std::collections::{BTreeMap, VecDeque};
use std::iter::Peekable;
use std::str::Lines;

#[derive(Default)]
pub(super) struct Locations {
    spec: BTreeMap<String, VecDeque<String>>,
}

impl Locations {
    pub(super) fn new(stream: &str, remaining: usize) -> Self {
        let mut locations = Self::default();
        if !stream.contains("test at ") {
            return locations;
        }
        let mut recap = SpecRecap::default();
        let mut location = None;
        for raw in stream.lines().take(remaining) {
            let clean = ANSI.replace_all(raw.trim(), "");
            let line = clean.trim();
            if line.is_empty() {
                continue;
            }
            if recap.is_duplicate_outcome(line)
                && let Some(location) = location.take()
                && let Some(Outcome::Failed(name)) = outcome(line)
            {
                locations
                    .spec
                    .entry(name.to_owned())
                    .or_default()
                    .push_back(location);
            }
            location = line.strip_prefix("test at ").and_then(source_location);
        }
        locations
    }

    pub(super) fn diagnostic<'a>(
        &mut self,
        line: &str,
        name: &str,
        following: &mut Peekable<Lines<'a>>,
        outcomes: &mut TestOutcomes,
    ) -> String {
        let location = if line.starts_with("not ok ") {
            tap_file(following)
        } else {
            self.spec.get_mut(name).and_then(VecDeque::pop_front)
        };
        let Some(location) = location else {
            let diagnostic = node_diagnostic(name);
            outcomes.record_node_failure(&diagnostic, name);
            return diagnostic;
        };
        let diagnostic = format!("test node:{location}: {name}");
        // Neither reporter reliably prints a location for a skipped item.
        outcomes.record_node_failure(&diagnostic, name);
        diagnostic
    }
}

fn tap_file<'a>(following: &mut Peekable<Lines<'a>>) -> Option<String> {
    if ANSI.replace_all(following.peek()?, "").trim() != "---" {
        return None;
    }
    following.next();
    let mut location = None;
    while let Some(raw) = following.peek() {
        let clean = ANSI.replace_all(raw.trim(), "");
        let line = clean.trim();
        if line.starts_with("ok ") || line.starts_with("not ok ") {
            break;
        }
        following.next();
        if let Some(value) = line.strip_prefix("location: ") {
            location = source_location(value.trim_matches(['\'', '"']));
        }
        if line == "..." {
            break;
        }
    }
    location
}

fn source_location(location: &str) -> Option<String> {
    let (path, column) = location.rsplit_once(':')?;
    let (path, line) = path.rsplit_once(':')?;
    let line_number = line.parse::<u32>().ok()?;
    let column_number = column.parse::<u32>().ok()?;
    // Node escapes backslashes in TAP locations. Preserve the full directory
    // and drive, since separate packages commonly share the same basename.
    (!path.is_empty()).then(|| {
        format!(
            "{}:{line_number}:{column_number}",
            path.replace("\\\\", "/").replace('\\', "/")
        )
    })
}

#[cfg(test)]
mod tests {
    use crate::delta::tests::{failed, passed_run};
    use crate::delta::{Observation, observe, skipped_state};

    fn capture(stdout: &str) -> Observation {
        observe(&failed(stdout), false)
    }

    #[test]
    fn node_failures_follow_the_file_across_spec_and_tap_and_keep_skip_aliases() {
        let spec = capture(concat!(
            "✖ smoke (0.2ms)\n✔ smoke (1ms)\n",
            "ℹ tests 2\nℹ pass 1\nℹ fail 1\n✖ failing tests:\n\n",
            "test at C:\\repo\\left pkg\\same.mjs:4:5\n\n",
            "\x1b[31m✖ smoke (0.2ms)\x1b[0m\n",
        ));
        let tap = |package| {
            capture(&format!(
                concat!(
                    "not ok 3 - smoke\n  ---\n  duration_ms: 0.1\n  type: 'test'\n",
                    "  location: 'C:\\\\repo\\\\{} pkg\\\\same.mjs:4:5'\n  ...\n",
                ),
                package
            ))
        };
        let left = tap("left");
        let right = tap("right");
        assert_eq!(spec.fingerprints.len(), 1);
        assert_eq!(left.fingerprints, spec.fingerprints);
        assert!(left.fingerprints.is_disjoint(&right.fingerprints));
        let skip = observe(
            &passed_run("ok 1 - other\nok 2 - smoke # SKIP\n# tests 2\n# pass 1\n# skipped 1\n"),
            false,
        );
        let (after, skipped) = skip.outcomes.recorded(skip.fingerprints);
        for run in [left, right, spec] {
            let (before, _) = run.outcomes.recorded(run.fingerprints);
            assert_eq!(
                skipped_state(&before, &after, &skipped),
                Some("skipped_tests")
            );
            assert!(!run.error_labels[0].contains("same.mjs"));
        }
    }

    #[test]
    fn node_spec_recaps_disambiguate_multiple_identical_failures_without_counting_todo() {
        let run = capture(concat!(
            "✖ smoke (1ms)\n⚠ smoke (1ms) # TODO\n✖ smoke (1ms)\n",
            "ℹ tests 3\nℹ fail 2\nℹ todo 1\n✖ failing tests:\n",
            "test at left.mjs:1:1\n✖ smoke (1ms)\n",
            "test at skipped.mjs:2:1\n⚠ smoke (1ms) # TODO\n",
            "test at right.mjs:3:1\n✖ smoke (1ms)\n",
        ));
        let left = capture("not ok 1 - smoke\n  ---\n  location: 'left.mjs:1:1'\n  ...");
        let right = capture("not ok 2 - smoke\n  ---\n  location: 'right.mjs:3:1'\n  ...");
        assert_eq!(run.fingerprints, &left.fingerprints | &right.fingerprints);
        let plain = capture("not ok 1 - smoke\n  ---\n  ...\n  location: 'next.mjs:2:2'");
        assert!(run.fingerprints.is_disjoint(&plain.fingerprints));
        let (_, skipped) = run.outcomes.recorded(run.fingerprints);
        assert_eq!(plain.fingerprints, skipped);
    }

    #[test]
    fn node_same_name_tests_in_one_file_keep_distinct_source_locations() {
        let spec = capture(concat!(
            "✖ smoke (1ms)\n✖ smoke (1ms)\n",
            "ℹ tests 2\nℹ fail 2\n✖ failing tests:\n",
            "test at C:\\repo\\same.mjs:3:5\n✖ smoke (1ms)\n",
            "test at C:\\repo\\same.mjs:4:5\n✖ smoke (1ms)\n",
        ));
        let first = capture(concat!(
            "not ok 1 - smoke\n  ---\n",
            "  location: 'C:\\\\repo\\\\same.mjs:3:5'\n  ...\n",
        ));
        let second = capture(concat!(
            "not ok 1 - smoke\n  ---\n",
            "  location: 'C:\\\\repo\\\\same.mjs:4:5'\n  ...\n",
        ));

        assert_eq!(spec.fingerprints.len(), 2);
        assert_eq!(first.fingerprints.len(), 1);
        assert_eq!(second.fingerprints.len(), 1);
        assert!(first.fingerprints.is_subset(&spec.fingerprints));
        assert!(second.fingerprints.is_subset(&spec.fingerprints));
        assert!(first.fingerprints.is_disjoint(&second.fingerprints));
    }

    #[test]
    fn tap_yaml_assertion_details_are_not_recorded_as_compiler_errors() {
        let run = capture(concat!(
            "TAP version 13\n",
            "not ok 1 - smoke\n",
            "  ---\n",
            "  error: expected true, got false\n",
            "  code: 'ERR_ASSERTION'\n",
            "  location: 'test.mjs:12:3'\n",
            "  ...\n",
            "ℹ tests 1\nℹ pass 0\nℹ fail 1\n",
        ));
        assert_eq!(run.fingerprints.len(), 1);
        assert_eq!(run.status, "failed");
        assert_eq!(run.error_labels.len(), 1);
        assert!(
            run.error_labels[0].starts_with("test:"),
            "{:?}",
            run.error_labels
        );
    }
}
