//! Rank tests against the proposed file set. Only emit paths that survive the patch.
use super::{FileVersionPair, is_config, overlay::Snapshot};
use crate::dep_graph::graph::{indirect_ts_edges, resolve_imports_to_edges, reverse_distances};
use crate::dep_graph::resolve::ImportResolver;
use crate::dep_graph::resolve::js_ts::is_ts_source;
use crate::dep_graph::{
    are_manifest_fingerprints_stale, is_dep_graph_manifest_rel, is_dep_graph_source_path,
    snapshot_manifest_fingerprints,
};
use crate::test_source::rust_source_has_tests;
use crate::workspace_io::{DualBudget, Report};
use agyrs_core::AstAnalyzer;
use agyrs_core::continuation::Coverage;
use agyrs_core::lang::{is_test_path, test_base};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;
use std::time::Instant;

pub(super) fn suggest(
    root: &Path,
    pairs: &[FileVersionPair],
    snapshot: &Snapshot,
    symbols_complete: bool,
    analyzer: &dyn AstAnalyzer,
    deadline: Instant,
    budget: DualBudget,
) -> Report {
    let mut coverage = Coverage::default();
    let mut paths = BTreeSet::new();
    for pair in pairs {
        for path in [&pair.diff.old_path, &pair.diff.new_path] {
            if !path.is_empty() {
                paths.insert(path.clone());
            }
        }
    }
    let changed: Vec<_> = paths.into_iter().collect();
    let mut reverse: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut candidates = BTreeSet::new();
    let mut text = String::from("\n\nAffected Tests (static candidates)");
    // A modified manifest must never be substituted with its pre-patch disk version.
    let resolver = if changed.iter().any(|p| is_config(Path::new(p))) {
        coverage.scan_gap("patch_config_changed");
        text.push_str(
            "\n[partial] Configuration changed; using changed files and naming evidence.",
        );
        None
    } else {
        let mut known = snapshot.known.clone();
        // Removed modules remain resolution targets for surviving references to the old name.
        known.extend(changed.iter().cloned());
        let manifests: Vec<_> = known
            .iter()
            .filter(|rel| is_dep_graph_manifest_rel(rel))
            .map(|rel| root.join(rel))
            .collect();
        let versions = snapshot_manifest_fingerprints(root, &manifests);
        Some((ImportResolver::build(root, known), versions))
    };
    let mut project_files = Vec::new();
    let mut limited = snapshot.partial;
    for (rel, source) in &snapshot.files {
        if Instant::now() >= deadline {
            limited = true;
            break;
        }
        let path = root.join(rel);
        if let Some((resolver, _)) = &resolver
            && is_dep_graph_source_path(&path, analyzer)
        {
            let imports = analyzer.extract_imports(&path, source);
            let edges = resolve_imports_to_edges(rel, &imports, resolver, false);
            if resolver.has_scoped_ts_paths() && is_ts_source(rel) && !imports.is_empty() {
                let pending = if resolver.needs_ts_project(rel, &imports) {
                    imports
                } else {
                    Vec::new()
                };
                project_files.push((rel.as_str(), edges, pending));
            } else {
                for target in edges.locals {
                    reverse.entry(target).or_default().insert(rel.clone());
                }
            }
        }
        if is_test_path(Path::new(rel)) || (rel.ends_with(".rs") && rust_source_has_tests(source)) {
            candidates.insert(rel.as_str());
        }
    }
    let mut projects = resolver
        .as_ref()
        .map(|(resolver, _)| {
            indirect_ts_edges(
                resolver,
                project_files
                    .iter()
                    .map(|(rel, edges, imports)| (*rel, edges, imports.as_slice())),
            )
        })
        .unwrap_or_default();
    for (rel, edges, _) in project_files {
        for target in projects.updates.remove(rel).unwrap_or(edges).locals {
            reverse.entry(target).or_default().insert(rel.to_owned());
        }
    }
    if let Some((resolver, versions)) = resolver
        && (resolver.extra_config_files_stale() || are_manifest_fingerprints_stale(&versions))
    {
        coverage.scan_gap("patch_config_changed");
        text.push_str(
            "\n[partial] Configuration changed during preview; retry with current files.",
        );
        reverse.clear();
    }
    if limited {
        coverage.scan_gap("test_discovery_limit");
        text.push_str(
            "\n[partial] Test scan incomplete (input unavailable or scan limit reached).",
        );
    }
    let distances = reverse_distances(&changed, &reverse, &projects.scopes, 3);
    let mut ranked = Vec::new();
    for rel in candidates {
        let path = Path::new(rel);
        if let Some(&hops) = distances.get(rel) {
            ranked.push((
                hops,
                rel,
                if hops == 0 {
                    "changed test"
                } else {
                    "dependent"
                },
            ));
        } else if let Some(name) = test_base(path)
            && changed
                .iter()
                .any(|p| Path::new(p).file_stem().is_some_and(|stem| stem == name))
        {
            ranked.push((4, rel, "matching name"));
        }
    }
    ranked.sort_unstable();
    if ranked.is_empty() && symbols_complete && coverage.scan_complete() {
        text.push_str("\nNo matching tests found in the preview.");
    }
    for (_, rel, why) in ranked {
        let _ = write!(text, "\n- {rel} [{why}]");
        if text.len() > budget.bytes {
            break;
        }
    }
    Report::bounded(text, budget, coverage)
}
