use super::{Context, Owner, Sections};
use crate::affected_tests::{callers, tier_one_with_sources};
use crate::dep_graph::bindings::origins::ImportClue;
use crate::diff_impact::callers::{
    CallerMatchKind, CallerSource, CallerTarget, scan_callers_with_filter,
};
use crate::identity::SiteKind;
use crate::inspection::compatible_source;
use agyrs_core::lang::{FileLang, detect_file_lang, is_test_path, symbol_name_eq};
use std::collections::{HashMap, HashSet, hash_map::Entry};
use std::fmt::Write;
use std::path::Path;
use std::sync::Arc;

const MAX_ROWS: usize = 5;

struct CallerRow {
    import: Option<Arc<ImportClue>>,
    test_scope: Option<String>,
    priority: u8,
    repeated_file: bool,
    location: String,
    clue: &'static str,
    short_clue: &'static str,
    snippet: String,
    extra_lines: Vec<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Detail {
    Evidence,
    Snippets,
    Compact,
}

fn render_callers(rows: &[CallerRow], detail: Detail) -> (Vec<String>, bool) {
    let compact = detail == Detail::Compact;
    let mut result = Vec::new();
    let mut folded = false;
    for row in rows.iter().take(MAX_ROWS) {
        let mut text = row.location.clone();
        if !compact {
            let _ = write!(text, " [{}]", row.clue);
        }
        if compact && row.extra_lines.len() > 1 {
            let _ = write!(text, " +{} lines", row.extra_lines.len());
            folded = true;
        } else {
            for line in &row.extra_lines {
                let _ = write!(text, " L{line}");
            }
        }
        if compact {
            text.push_str(row.short_clue);
        } else if !row.snippet.is_empty() {
            let _ = write!(text, "  {}", row.snippet);
        }
        if detail == Detail::Evidence {
            if let Some(import) = &row.import {
                let _ = write!(text, " [L{} {}]", import.line, import.description);
            }
            if let Some(scope) = &row.test_scope {
                let _ = write!(text, " [{scope}]");
            }
        }
        result.push(text);
    }
    let omitted = rows.len().saturating_sub(MAX_ROWS);
    if omitted > 0 {
        let noun = if omitted == 1 { "caller" } else { "callers" };
        // In compact reports later rows can fall beyond the wire limit.
        let hint = format!("+{omitted} other {noun} (more refs: analyze action=symbol_refs)");
        if compact {
            let _ = write!(result[0], "\n{hint}");
        } else {
            result.push(hint);
        }
    } else if folded {
        result[0].push_str("\nMore refs: analyze action=symbol_refs");
    }
    (result, folded)
}

#[derive(Default)]
pub(super) struct Impact {
    callers: Vec<CallerRow>,
    shared: Vec<String>,
    tests: Vec<CallerRow>,
    registrations: Vec<String>,
    values: Vec<String>,
    uncertain: Vec<String>,
    checks: Vec<String>,
    candidates: Vec<String>,
}

impl Impact {
    pub(super) fn sections(
        mut self,
        code: Vec<String>,
        context: &mut Context<'_>,
        extend: impl FnOnce(&mut Sections),
    ) -> Sections {
        if self.callers.len() > MAX_ROWS || self.tests.len() > MAX_ROWS {
            context.impact_coverage.omit("caller_limit");
        }
        for rows in [
            &mut self.shared,
            &mut self.registrations,
            &mut self.values,
            &mut self.uncertain,
        ] {
            if rows.len() > MAX_ROWS {
                context.impact_coverage.omit("site_limit");
                let omitted = rows.len() - MAX_ROWS;
                rows.truncate(MAX_ROWS);
                rows.push(format!("+{omitted} other sites"));
            }
        }
        let evidence = self
            .callers
            .iter()
            .chain(&self.tests)
            .any(|row| row.import.is_some() || row.test_scope.is_some());
        let detail = if evidence {
            Detail::Evidence
        } else {
            Detail::Snippets
        };
        let mut sections = vec![
            ("Implementation", code),
            ("Possible callers", render_callers(&self.callers, detail).0),
            ("Registrations", self.registrations),
            ("Function values", self.values),
            ("Unconfirmed", self.uncertain),
            ("Shared implementation (possible)", self.shared),
            ("Test callers", render_callers(&self.tests, detail).0),
            ("Suggested checks (not run)", self.checks),
            (callers::TITLE, self.candidates),
        ];
        extend(&mut sections);
        // Drop import details before call snippets, and snippets before locations.
        for fallback in [Detail::Snippets, Detail::Compact] {
            if detail == fallback {
                continue;
            }
            if (self.callers.is_empty() && self.tests.is_empty())
                || super::full_report_fits(&sections, context)
            {
                break;
            }
            for (title, lines) in &mut sections {
                let rows = match *title {
                    "Possible callers" => &self.callers,
                    "Test callers" => &self.tests,
                    _ => continue,
                };
                let (rendered, folded) = render_callers(rows, fallback);
                *lines = rendered;
                if folded {
                    context.impact_coverage.omit("output_budget");
                }
            }
        }
        sections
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
        symbol_mode: bool,
    ) -> Impact {
        let mut impact = Impact::default();
        let mut synced_catalog = None;
        let owner = owner.filter(|owner| !owner.test);
        // Skip the optional graph and any speculative work if its heading cannot fit.
        let candidate = owner.filter(|_| {
            self.budget
                .fits_joined("[static] Task context\n## ", callers::TITLE, "\n")
        });
        let shared = candidate.filter(|_| !self.expired()).and_then(|_| {
            crate::trace::ImpactAnalyzer::for_target(
                self.analyzer,
                self.engine,
                self.root,
                Path::new(path),
                self.deadline,
                self.request,
            )
        });
        let analyzer: &dyn agyrs_core::AstAnalyzer = shared.as_ref().map_or(self.analyzer, |a| a);
        if let Some(owner) = owner {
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
                    analyzer,
                    CallerSource::WorkspaceForChecks {
                        engine: self.engine,
                        evidence_for: symbol_mode.then_some(path),
                    },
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
            let mut seen = HashMap::<_, Option<usize>>::new();
            let mut shown_imports = HashSet::new();
            let mut shown_files = HashSet::new();
            for mut report in reports {
                let returned_uses = report.hits.iter().filter(|hit| hit.priority < 2).count();
                self.incomplete |= report.total_use_hits > returned_uses;
                report.hits.sort_by_key(|hit| {
                    (
                        hit.import.is_none() || hit.priority != 0,
                        hit.rel_path != path,
                    )
                });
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
                    let Some(source) = self.source(&absolute) else {
                        self.incomplete = true;
                        continue;
                    };
                    if hit
                        .import
                        .as_ref()
                        .is_some_and(|i| i.fingerprint != source.fingerprint)
                        || !source
                            .text
                            .lines()
                            .nth(hit.line - 1)
                            .is_some_and(|raw| raw.trim().starts_with(&hit.snippet))
                    {
                        self.incomplete = true;
                        continue;
                    }
                    let inline = source
                        .inline_tests
                        .iter()
                        .find(|&&(lo, hi)| (lo..=hi).contains(&hit.line))
                        .copied();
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
                    if caller.line == hit.line && caller.name == name {
                        continue;
                    }
                    // Calls through different aliases need separate evidence, even
                    // inside the same function (e.g. architecture-specific finders).
                    let rows = if caller.test {
                        &mut impact.tests
                    } else {
                        &mut impact.callers
                    };
                    let binding = hit.import.as_ref().map(|i| (i.line, i.local.clone()));
                    let key = (
                        hit.rel_path.clone(),
                        caller.line,
                        caller.test,
                        name.clone(),
                        binding.clone(),
                    );
                    let caller_index = match seen.entry(key) {
                        Entry::Vacant(slot) => slot.insert(None),
                        Entry::Occupied(slot) => {
                            if hit.kind == SiteKind::Direct
                                && let Some(index) = *slot.get()
                            {
                                rows[index].extra_lines.push(hit.line);
                            }
                            continue;
                        }
                    };
                    let row = format!("{}:{}  {} -> {name}", hit.rel_path, hit.line, caller.name);
                    if hit.kind == SiteKind::Unconfirmed {
                        impact.uncertain.push(row);
                    } else if !primary {
                        if !caller.test {
                            impact.shared.push(row);
                        }
                    } else {
                        // File-level evidence cannot resolve local shadowing or re-exports.
                        let (clue, short_clue) = if hit.rel_path == path {
                            ("same file", " [local]")
                        } else if hit.priority == 0 {
                            ("import hint", " [import?]")
                        } else {
                            ("other candidate", " [weak]")
                        };
                        let repeated_file = hit.import.is_some()
                            && !shown_files.insert((caller.test, hit.rel_path.clone()));
                        let import = hit.import.filter(|_| {
                            shown_imports.insert((caller.test, hit.rel_path.clone(), binding))
                        });
                        // Show the first use of each alias alongside its import.
                        let alias = import.as_ref().is_some_and(|i| i.local != name);
                        let direct = hit.kind == SiteKind::Direct;
                        let snippet =
                            if direct && (rows.is_empty() || caller.name == "<module>" || alias) {
                                hit.snippet
                            } else {
                                String::new()
                            };
                        if direct {
                            *caller_index = Some(rows.len());
                        }
                        let test_scope =
                            (symbol_mode && caller.test && rows.is_empty()).then(|| {
                                inline.map_or_else(
                                    || "test path".to_owned(),
                                    |(lo, hi)| format!("inline test L{lo}-{hi}"),
                                )
                            });
                        rows.push(CallerRow {
                            import,
                            test_scope,
                            priority: hit.priority,
                            repeated_file,
                            location: row,
                            clue,
                            short_clue,
                            snippet,
                            extra_lines: Vec::new(),
                        });
                    }
                }
            }
            // Diversify files only within the same confidence tier. A directory
            // require may carry a snippet without resolving to the target.
            for rows in [&mut impact.callers, &mut impact.tests] {
                if rows.len() > MAX_ROWS {
                    rows.sort_by_key(|row| (row.priority, row.repeated_file));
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
            analyzer,
            self.engine,
            self.deadline,
            synced_catalog,
        );
        impact.checks.truncate(3);
        if let Some(owner) = candidate
            && !self.expired()
        {
            impact.candidates = callers::candidates(
                self.root,
                callers::Target::Symbol {
                    path,
                    name: &owner.name,
                    line: owner.line,
                    pending: shared.as_ref().and_then(|shared| shared.pending()),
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
