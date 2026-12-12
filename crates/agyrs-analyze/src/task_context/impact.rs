use super::{Context, Owner, Sections};
use crate::diff_impact::callers::{
    CallerMatchKind, CallerSource, CallerTarget, line_calls_symbol, scan_callers,
};
use crate::inspection::tier_one_checks;
use std::collections::HashSet;
use std::time::Instant;

#[derive(Default)]
pub(super) struct Impact {
    callers: Vec<String>,
    shared: Vec<String>,
    tests: Vec<String>,
    checks: Vec<String>,
}

impl Impact {
    pub(super) fn sections(mut self, code: Vec<String>) -> Sections {
        for rows in [&mut self.callers, &mut self.tests, &mut self.shared] {
            if rows.len() > 5 {
                let omitted = rows.len() - 5;
                rows.truncate(5);
                rows.push(format!("+{omitted} other sites"));
            }
        }
        vec![
            ("Implementation", code),
            ("Possible callers", self.callers),
            ("Shared implementation (possible)", self.shared),
            ("Test callers", self.tests),
            ("Suggested checks (not run)", self.checks),
        ]
    }
}

fn target(path: &str, name: &str, line: usize) -> CallerTarget {
    CallerTarget {
        display_name: name.into(),
        bare_name: name.into(),
        match_kind: CallerMatchKind::BareIdent,
        exported: true,
        source_paths: vec![path.into()],
        def_exclusions: vec![(path.into(), line, line)],
        qualified_owner: None,
    }
}

impl Context<'_> {
    fn shared_entry(&mut self, path: &str, owner: &Owner) -> Option<(CallerTarget, String)> {
        let absolute = self.root.join(path);
        let analyzer = self.analyzer;
        let graph = analyzer.extract_call_graph(&absolute, &self.source(&absolute)?.text)?;
        let entry = graph
            .functions
            .iter()
            .find(|function| function.line == owner.line && function.name == owner.name)?;
        let [call] = entry.calls.as_slice() else {
            return None;
        };
        let helper = graph.functions.iter().find(|function| {
            function.name == call.name
                && function.owner == entry.owner
                && function.line != entry.line
        })?;
        let sibling = graph.functions.iter().find(|function| {
            function.name != entry.name
                && function.owner == entry.owner
                && function.calls.len() == 1
                && function.calls[0].name == helper.name
        })?;
        if self.owner(&absolute, sibling.line)?.test {
            return None;
        }
        Some((
            target(path, &sibling.name, sibling.line),
            format!(
                "{path}:{}  {} and {} -> {}",
                helper.line, entry.name, sibling.name, helper.name
            ),
        ))
    }

    pub(super) fn impact(&mut self, path: &str, owner: Option<&Owner>) -> Impact {
        let mut impact = Impact::default();
        if let Some(owner) = owner.filter(|owner| !owner.test) {
            let mut targets = vec![target(path, &owner.name, owner.line)];
            if let Some((sibling, note)) = self.shared_entry(path, owner) {
                impact.shared.push(note);
                targets.push(sibling);
            }
            let results = scan_callers(
                self.root,
                &targets,
                64,
                self.analyzer,
                CallerSource::Workspace(self.engine),
                self.deadline,
            );
            self.incomplete |= results.truncated;
            let mut seen = HashSet::new();
            for mut report in results.reports {
                self.incomplete |= report.total_hits > report.hits.len();
                report.hits.sort_by_key(|hit| hit.rel_path != path);
                let name = report.display_name;
                let primary = name == owner.name;
                for hit in report.hits {
                    if Instant::now() >= self.deadline {
                        self.incomplete = true;
                        break;
                    }
                    if hit.priority >= 2 {
                        continue;
                    }
                    let absolute = self.root.join(&hit.rel_path);
                    let Some(raw) = self
                        .source(&absolute)
                        .and_then(|source| source.text.lines().nth(hit.line - 1))
                    else {
                        continue;
                    };
                    if !raw.trim().starts_with(&hit.snippet) {
                        self.incomplete = true;
                        continue;
                    }
                    if !line_calls_symbol(raw, &name)
                        || owner.free && raw.contains(&format!(".{name}("))
                    {
                        continue;
                    }
                    let Some(caller) = self.owner(&absolute, hit.line) else {
                        continue;
                    };
                    if caller.line == hit.line && caller.name == name
                        || !seen.insert((hit.rel_path.clone(), caller.line, name.clone()))
                    {
                        continue;
                    }
                    let row = format!("{}:{}  {} -> {name}", hit.rel_path, hit.line, caller.name);
                    if !primary {
                        if !caller.test {
                            impact.shared.push(row);
                        }
                    } else if caller.test {
                        impact.tests.push(row);
                    } else {
                        impact.callers.push(row);
                    }
                }
            }
        }
        impact.checks = tier_one_checks(
            self.root,
            path.into(),
            self.analyzer,
            self.engine,
            self.deadline,
        );
        impact.checks.truncate(3);
        impact
    }
}
