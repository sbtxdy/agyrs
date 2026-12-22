use super::{Context, Owner, Sections};
use crate::affected_tests::{callers, tier_one_with_sources};
use crate::diff_impact::callers::{
    CallerMatchKind, CallerSource, CallerTarget, scan_callers_with_filter,
};
use crate::identity::SiteKind;
use crate::inspection::compatible_source;
use agyrs_core::lang::{FileLang, detect_file_lang, is_test_path, symbol_name_eq};
use std::collections::HashSet;
use std::path::Path;

#[derive(Default)]
pub(super) struct Impact {
    callers: Vec<String>,
    shared: Vec<String>,
    tests: Vec<String>,
    registrations: Vec<String>,
    values: Vec<String>,
    uncertain: Vec<String>,
    checks: Vec<String>,
    candidates: Vec<String>,
}

impl Impact {
    pub(super) fn sections(mut self, code: Vec<String>) -> Sections {
        for rows in [
            &mut self.callers,
            &mut self.tests,
            &mut self.shared,
            &mut self.registrations,
            &mut self.values,
            &mut self.uncertain,
        ] {
            if rows.len() > 5 {
                let omitted = rows.len() - 5;
                rows.truncate(5);
                rows.push(format!("+{omitted} other sites"));
            }
        }
        vec![
            ("Implementation", code),
            ("Possible callers", self.callers),
            ("Registrations", self.registrations),
            ("Function values", self.values),
            ("Unconfirmed", self.uncertain),
            ("Shared implementation (possible)", self.shared),
            ("Test callers", self.tests),
            ("Suggested checks (not run)", self.checks),
            (callers::TITLE, self.candidates),
        ]
    }
}

fn target(path: &str, owner: &Owner, qualifier: Option<&str>) -> CallerTarget {
    CallerTarget {
        display_name: owner.name.clone(),
        bare_name: owner.name.clone(),
        match_kind: CallerMatchKind::Call { free: owner.free },
        exported: true,
        source_paths: vec![path.into()],
        def_exclusions: vec![(path.into(), owner.line, owner.line)],
        qualified_owner: qualifier.map(str::to_owned),
    }
}

pub(super) fn common_entry(name: &str) -> bool {
    matches!(
        agyrs_core::lang::powershell_command_name(name)
            .to_ascii_lowercase()
            .as_str(),
        "main"
            | "run"
            | "handle"
            | "start"
            | "stop"
            | "init"
            | "setup"
            | "execute"
            | "dispatch"
            | "render"
            | "process"
            | "new"
            | "default"
    )
}

impl Context<'_> {
    fn shared_entry(&mut self, path: &str, owner: &Owner) -> Option<(Owner, String)> {
        let absolute = self.root.join(path);
        let language = detect_file_lang(&absolute);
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
            symbol_name_eq(language, &function.name, &call.name)
                && function.owner == entry.owner
                && function.line != entry.line
        })?;
        let sibling = graph
            .functions
            .iter()
            .filter(|function| {
                !symbol_name_eq(language, &function.name, &entry.name)
                    && function.owner == entry.owner
                    && function.calls.len() == 1
                    && symbol_name_eq(language, &function.calls[0].name, &helper.name)
            })
            .filter_map(|function| self.owner(&absolute, function.line))
            .find(|candidate| !candidate.test)?;
        let note = format!(
            "{path}:{}  {} and {} -> {}",
            helper.line, entry.name, sibling.name, helper.name
        );
        Some((sibling, note))
    }

    pub(super) fn impact(
        &mut self,
        path: &str,
        owner: Option<&Owner>,
        qualifier: Option<&str>,
    ) -> Impact {
        let mut impact = Impact::default();
        let mut synced_catalog = None;
        if let Some(owner) = owner.filter(|owner| !owner.test) {
            let mut targets = vec![target(path, owner, qualifier)];
            if let Some((sibling, note)) = self.shared_entry(path, owner) {
                impact.shared.push(note);
                targets.push(target(path, &sibling, qualifier));
            }
            // Filter before the per-symbol cap. A shared wrapper may have a
            // different name policy than the entry that led us to it.
            let language = detect_file_lang(Path::new(path));
            let compatible = |rel: &str| compatible_source(language, Path::new(rel));
            let mut reports = Vec::new();
            for group in
                targets.chunk_by(|a, b| common_entry(&a.bare_name) == common_entry(&b.bare_name))
            {
                if self.expired() {
                    self.incomplete = true;
                    break;
                }
                let results = scan_callers_with_filter(
                    self.root,
                    group,
                    64,
                    self.analyzer,
                    CallerSource::WorkspaceForChecks(self.engine),
                    self.deadline,
                    if common_entry(&group[0].bare_name) {
                        Some(&compatible)
                    } else {
                        None
                    },
                );
                self.incomplete |= results.truncated;
                synced_catalog = results.synced_catalog;
                self.missing_grammars.extend(results.missing_grammars);
                reports.extend(results.reports);
            }
            let mut seen = HashSet::new();
            for mut report in reports {
                let returned_uses = report.hits.iter().filter(|hit| hit.priority < 2).count();
                self.incomplete |= report.total_use_hits > returned_uses;
                report.hits.sort_by_key(|hit| hit.rel_path != path);
                let name = report.display_name;
                let primary = name == owner.name;
                for hit in report.hits {
                    if hit.priority >= 2 {
                        continue;
                    }
                    if self.expired() {
                        self.incomplete = true;
                        break;
                    }
                    let absolute = self.root.join(&hit.rel_path);
                    let Some(raw) = self
                        .source(&absolute)
                        .and_then(|source| source.text.lines().nth(hit.line - 1))
                    else {
                        self.incomplete = true;
                        continue;
                    };
                    if !raw.trim().starts_with(&hit.snippet) {
                        self.incomplete = true;
                        continue;
                    }
                    if matches!(hit.kind, SiteKind::Registration | SiteKind::FunctionValue) {
                        let row = format!("{}:{}  {}", hit.rel_path, hit.line, hit.snippet);
                        if hit.kind == SiteKind::Registration {
                            impact.registrations.push(row);
                        } else {
                            impact.values.push(row);
                        }
                        continue;
                    }
                    let caller = match self.owner(&absolute, hit.line) {
                        Some(caller) => caller,
                        None if matches!(
                            detect_file_lang(&absolute),
                            Some(
                                FileLang::JavaScript
                                    | FileLang::TypeScript
                                    | FileLang::Tsx
                                    | FileLang::Python
                                    | FileLang::PowerShell
                            )
                        ) =>
                        {
                            Owner {
                                name: "<module>".into(),
                                line: hit.line,
                                free: false,
                                test: is_test_path(hit.rel_path.as_ref()),
                            }
                        }
                        None => continue,
                    };
                    if caller.line == hit.line && caller.name == name
                        || !seen.insert((hit.rel_path.clone(), caller.line, name.clone()))
                    {
                        continue;
                    }
                    let row = format!("{}:{}  {} -> {name}", hit.rel_path, hit.line, caller.name);
                    if hit.kind == SiteKind::Unconfirmed {
                        impact.uncertain.push(row);
                    } else if !primary {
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
            #[cfg(test)]
            super::profile_tests::mark("callers", 0);
        }
        if self.expired() {
            self.incomplete = true;
            return impact;
        }
        (impact.checks, self.verified) = tier_one_with_sources(
            self.root,
            path.into(),
            self.analyzer,
            self.engine,
            self.deadline,
            synced_catalog,
        );
        impact.checks.truncate(3);
        // Skip the optional graph when even its heading cannot fit. The
        // primary report already accounts for truncation at this budget.
        if let Some(owner) = owner.filter(|owner| !owner.test)
            && !self.expired()
            && self
                .budget
                .fits_joined("[static] Task context\n## ", callers::TITLE, "\n")
        {
            impact.candidates = callers::candidates(
                self.root,
                callers::Target::Symbol {
                    path,
                    name: &owner.name,
                    line: owner.line,
                },
                self.analyzer,
                self.engine,
                self.deadline,
                || self.request.is_closed(),
                &mut self.candidate_coverage,
            );
        }
        #[cfg(test)]
        super::profile_tests::mark("checks", 0);
        impact
    }
}
