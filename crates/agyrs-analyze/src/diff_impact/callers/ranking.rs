//! Rank static caller candidates before the per-symbol cap.
use super::super::callers_filter::{is_non_prod_caller_path, line_in_ranges};
use super::{Bindings, CallerHit, CallerReport, CallerTarget, ImportClue, SiteKind};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::Arc;

pub(super) struct Candidate<'a> {
    pub target: usize,
    pub hit: CallerHit,
    pub other_module: Option<&'a str>,
}

pub(super) struct FileHits<'a> {
    pub hits: Vec<Candidate<'a>>,
    pub definitions: Vec<(usize, &'a str)>,
    pub inline_tests: Vec<(usize, usize)>,
}

impl<'a> Candidate<'a> {
    // Prefer calls to value references within one binding on one line.
    pub(super) fn prefer(&mut self, kind: SiteKind, import: Option<Arc<ImportClue>>) {
        if (kind, import.is_none()) < (self.hit.kind, self.hit.import.is_none()) {
            self.hit.kind = kind;
            self.hit.import = import;
        }
    }

    pub(super) fn assign_priority(&mut self, bindings: &Bindings, paths: &HashSet<String>) {
        let hit = &mut self.hit;
        let imports_target = self.other_module.is_none()
            && !hit.import.as_ref().is_some_and(|clue| clue.uncertain)
            && paths
                .iter()
                .any(|path| path == &hit.rel_path || bindings.files.contains(path));
        let is_import_line = bindings.lines.contains(&hit.line) && hit.kind != SiteKind::Direct;
        hit.priority = u8::from(!imports_target) + if is_import_line { 2 } else { 0 };
    }
}

impl FileHits<'_> {
    fn resolve_bindings(&mut self, definitions: &HashSet<(usize, &str)>) {
        if self
            .hits
            .iter()
            .all(|candidate| candidate.other_module.is_none())
        {
            return;
        }
        // In run(real) the callee may belong to another module while the
        // argument references this target. Drop conflicts before deduplication.
        self.hits.retain(|candidate| {
            !candidate
                .other_module
                .is_some_and(|path| definitions.contains(&(candidate.target, path)))
        });
        self.hits.sort_by_key(|candidate| {
            let hit = &candidate.hit;
            (
                candidate.target,
                hit.line,
                hit.kind,
                hit.priority,
                hit.import.is_none(),
            )
        });
        self.hits
            .dedup_by_key(|candidate| (candidate.target, candidate.hit.line));
    }

    pub(super) fn powershell(hits: Vec<(usize, CallerHit)>) -> Self {
        Self {
            hits: hits
                .into_iter()
                .map(|(target, hit)| Candidate {
                    target,
                    hit,
                    other_module: None,
                })
                .collect(),
            definitions: Vec::new(),
            inline_tests: Vec::new(),
        }
    }
}

fn rank((sample, hit): &(bool, CallerHit)) -> (bool, bool, u8, SiteKind, bool, &str, usize) {
    (
        hit.priority >= 2,
        *sample,
        hit.priority,
        hit.kind,
        hit.import.is_none(),
        &hit.rel_path,
        hit.line,
    )
}

pub(super) fn reports(
    per_file_hits: Vec<FileHits>,
    targets: &[CallerTarget],
    prefer_production: bool,
    max_callers_per_symbol: usize,
) -> Vec<CallerReport> {
    // A different import path may be a forwarding module. Exclude it only
    // when the same scan found a competing declaration for this target.
    let definitions: HashSet<_> = per_file_hits
        .iter()
        .flat_map(|file| file.definitions.iter().copied())
        .collect();
    let mut grouped: BTreeMap<usize, Vec<(bool, CallerHit)>> = BTreeMap::new();
    for mut file in per_file_hits {
        file.resolve_bindings(&definitions);
        let sample = prefer_production
            && file.hits.first().is_some_and(|candidate| {
                is_non_prod_caller_path(Path::new(&candidate.hit.rel_path))
            });
        for Candidate { target, hit, .. } in file.hits {
            let non_prod =
                sample || (prefer_production && line_in_ranges(hit.line, &file.inline_tests));
            grouped.entry(target).or_default().push((non_prod, hit));
        }
    }

    targets
        .iter()
        .enumerate()
        .map(|(idx, target)| {
            let mut hits = grouped.remove(&idx).unwrap_or_default();
            hits.sort_by(|a, b| rank(a).cmp(&rank(b)));
            let total_hits = hits.len();
            let total_use_hits = hits.iter().filter(|(_, hit)| hit.priority < 2).count();
            let hits = hits
                .into_iter()
                .take(max_callers_per_symbol)
                .map(|(_, hit)| hit)
                .collect();
            CallerReport {
                display_name: target.display_name.clone(),
                hits,
                total_hits,
                total_use_hits,
            }
        })
        .collect()
}
