use super::commands::{self, Check, Packages};
use super::inventory::{self, Inventory};
use super::{
    Checks, Evidence, Priority, Reason, add, family, rank, rust_source_has_tests, rust_test_source,
};
use crate::dep_graph::{SourceVersions, reverse_dependents};
use crate::workspace_io::{is_posix_path_in_dir, read_bounded_text};
use agyrs_core::AstAnalyzer;
use agyrs_core::lang::{FileLang, detect_file_lang, named_js_test, test_base};
use agyrs_core::paths::rel_posix_under;
use agyrs_core::workspace::{RepoHandle, SyncedCatalog, WorkspaceEngine};
use rayon::prelude::*;
use std::cell::LazyCell;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;
use std::time::Instant;

pub(super) struct RankedChecks {
    pub(super) ranked: Vec<(String, Reason)>,
    pub(super) incomplete: bool,
    pub(super) verified: SourceVersions,
}

pub(super) fn ranked_checks(
    root: &Path,
    paths: Vec<String>,
    analyzer: &dyn AstAnalyzer,
    engine: Option<&WorkspaceEngine>,
    deadline: Instant,
    tier_one_only: bool,
    synced_catalog: Option<SyncedCatalog>,
) -> RankedChecks {
    let canon_root = agyrs_core::paths::canonicalize_best_effort(root);
    let root = canon_root.as_path();
    let paths: BTreeSet<_> = paths.into_iter().collect();
    let mut dirs = Vec::new();
    let mut changed = BTreeSet::new();
    for path in paths {
        if root.join(&path).is_dir() {
            dirs.push(path);
        } else {
            changed.insert(path);
        }
    }
    let repo = engine
        .map(|eng| eng.get_or_create_repo(root))
        .filter(|repo| root == repo.root());
    let repo = repo.as_deref();
    let load = |catalog| inventory::load(root, &dirs, repo, deadline, catalog);
    let initial = load(synced_catalog);
    for path in &initial.paths {
        if dirs.iter().any(|dir| is_posix_path_in_dir(path, dir)) {
            changed.insert(path.clone());
        }
    }
    let changed: Vec<_> = changed.into_iter().collect();
    let direct_tests = tier_one_only
        && dirs.is_empty()
        && !initial.truncated
        && changed.len() == 1
        && matches!(
            detect_file_lang(Path::new(&changed[0])),
            Some(FileLang::Rust | FileLang::PowerShell)
        );
    let select = |inventory: &Inventory, direct| {
        select_checks(
            root,
            &changed,
            analyzer,
            engine.zip(repo),
            deadline,
            inventory,
            direct,
        )
    };
    let mut result = select(&initial, direct_tests);
    if result.needs_full_graph {
        // Reuse the same repository and its path list across passes. A catalog
        // change during expansion requires one last pass over the new inventory.
        let current = load(None);
        let full = select(&current, false);
        let latest = current.catalog.map(|_| load(None));
        if let Some(new) = latest.filter(|new| new.catalog != current.catalog) {
            result = select(&new, false);
        } else if !full.checks.is_empty()
            || Instant::now() < deadline
            || initial.catalog != current.catalog
        {
            result = full;
        }
    }
    RankedChecks {
        ranked: rank(result.checks),
        incomplete: result.incomplete || Instant::now() >= deadline,
        verified: result.verified,
    }
}

struct Selection {
    checks: Checks,
    verified: SourceVersions,
    incomplete: bool,
    needs_full_graph: bool,
}

fn select_checks(
    root: &Path,
    changed: &[String],
    analyzer: &dyn AstAnalyzer,
    synced: Option<(&WorkspaceEngine, &RepoHandle)>,
    deadline: Instant,
    inventory: &Inventory,
    direct_tests: bool,
) -> Selection {
    let repo = synced.map(|(_, repo)| repo);
    let reached = reverse_dependents(root, changed, analyzer, synced, deadline, direct_tests);
    let names: HashSet<_> = changed
        .iter()
        .filter_map(|p| {
            let p = Path::new(p);
            let key = (family(p), p.file_stem()?.to_str()?);
            (key != ("rs", "tests")).then_some(key)
        })
        .collect();
    let parents: HashSet<_> = changed
        .iter()
        .filter_map(|p| {
            let p = Path::new(p);
            Some((family(p), p.parent()?))
        })
        .collect();
    let mut checks = BTreeMap::new();
    let mut packages = Packages::new(root);
    for rel in changed {
        if Instant::now() >= deadline {
            break;
        }
        let path = Path::new(rel);
        if path.extension().is_some_and(|e| e == "rs")
            || path.file_name().is_some_and(|f| f == "Cargo.toml")
        {
            if let Some((cmd, narrow)) = packages.rust(rel) {
                add(
                    &mut checks,
                    Some(cmd),
                    Reason {
                        priority: Priority::Owner,
                        evidence: Evidence::Package,
                        why: if narrow {
                            "owning Cargo integration target"
                        } else {
                            "owning Cargo tests"
                        }
                        .into(),
                    },
                );
            }
        } else if path.extension().is_some_and(|e| e == "go")
            || path.file_name().is_some_and(|f| f == "go.mod")
        {
            add(
                &mut checks,
                packages.go(rel),
                Reason {
                    priority: Priority::Owner,
                    evidence: Evidence::Package,
                    why: "owning Go package".into(),
                },
            );
        }
    }
    let schema_packages: HashSet<_> = changed
        .iter()
        .filter_map(|rel| {
            let path = Path::new(rel);
            if path.extension()?.to_str()? != "rs"
                || !matches!(path.file_stem()?.to_str()?, "tools" | "schemas" | "schema")
            {
                return None;
            }
            packages.cargo_manifest(&root.join(path))
        })
        .collect();
    let assets: HashSet<_> = changed
        .iter()
        .filter(|p| !matches!(family(Path::new(p)), "rs" | "js" | "py" | "go"))
        .map(String::as_str)
        .collect();
    // A source edit cannot change test ownership through a project manifest.
    // Avoid walking ancestors for every unrelated JS/Python test in the repo.
    let manifest_changed = |name: &str| {
        changed
            .iter()
            .any(|rel| Path::new(rel).file_name().is_some_and(|file| file == name))
    };
    let js_manifest_changed = manifest_changed("package.json");
    let python_manifest_changed = commands::PYTEST_MARKERS
        .iter()
        .any(|name| manifest_changed(name));
    let mut possible: Vec<_> = inventory
        .paths
        .iter()
        .map(String::as_str)
        .chain(reached.distances.keys().map(String::as_str))
        .collect();
    possible.sort_unstable();
    possible.dedup();
    // Keep path order for ranking ties and bound speculative reads near the deadline.
    let candidates = possible
        .chunks(128)
        .take_while(|_| Instant::now() < deadline)
        .flat_map(|batch| {
            batch
                .par_iter()
                .copied()
                .filter_map(|rel| {
                    let named = test_base(Path::new(rel));
                    let hops = reached.distances.get(rel);
                    if named.is_none() {
                        if hops.is_none() || !rel.ends_with(".rs") || Instant::now() >= deadline {
                            return None;
                        }
                        let source = rust_test_source(root, rel, repo)?;
                        if !rust_source_has_tests(&source) {
                            return None;
                        }
                    }
                    Some((rel, named, hops))
                })
                .collect::<Vec<_>>()
        });
    for (rel, named, hops) in candidates {
        if Instant::now() >= deadline {
            break;
        }
        let path = Path::new(rel);
        let source = LazyCell::new(|| rust_test_source(root, rel, repo));
        let contract = path.extension().is_some_and(|ext| ext == "rs")
            && path
                .file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.starts_with("contract_"));
        let (priority, evidence, why) = if let Some(hops) = hops {
            match hops {
                0 => (Priority::Direct, Evidence::Graph, "changed module"),
                1 => (Priority::Direct, Evidence::Graph, "direct dependent"),
                2 => (Priority::Downstream, Evidence::Graph, "two hops"),
                _ => (Priority::Downstream, Evidence::Graph, "three hops"),
            }
        } else if contract
            && !assets.is_empty()
            && source
                .as_deref()
                .is_some_and(|test| test.split('"').any(|literal| assets.contains(literal)))
        {
            (
                Priority::Direct,
                Evidence::Candidate,
                "contract test references a changed path",
            )
        } else if contract
            && !schema_packages.is_empty()
            && packages
                .cargo_manifest(&root.join(rel))
                .is_some_and(|m| schema_packages.contains(&m))
        {
            (
                Priority::Module,
                Evidence::Candidate,
                "contract test in the changed schema's package",
            )
        } else if js_manifest_changed
            && family(path) == "js"
            && let Some(manifest) =
                commands::nearest_manifest(root, &root.join(path), "package.json")
            && rel_posix_under(root, &manifest).is_some_and(|p| changed.binary_search(&p).is_ok())
        {
            (Priority::Owner, Evidence::Package, "manifest changed")
        } else if python_manifest_changed
            && family(path) == "py"
            && let Some(dir) = commands::nearest_python_project_dir(root, &root.join(path))
            && commands::PYTEST_MARKERS.iter().any(|marker| {
                rel_posix_under(root, &dir.join(marker))
                    .is_some_and(|p| changed.binary_search(&p).is_ok())
            })
        {
            (Priority::Owner, Evidence::Package, "manifest changed")
        } else if named.is_some_and(|n| names.contains(&(family(path), n))) {
            (Priority::Module, Evidence::Candidate, "matching test name")
        } else if path
            .parent()
            .is_some_and(|p| parents.contains(&(family(path), p)))
        {
            (Priority::Module, Evidence::Candidate, "same directory")
        } else {
            continue;
        };
        let mut why = why.to_owned();
        let cmd = match path.extension().and_then(|s| s.to_str()) {
            Some("rs") => {
                let Some((mut cmd, narrow)) = packages.rust(rel) else {
                    continue;
                };
                // Unnamed files already passed the inline test check in the parallel scan.
                if !narrow
                    && named.is_some()
                    && !source.as_deref().is_some_and(rust_source_has_tests)
                {
                    continue;
                }
                if contract
                    && cmd.text.ends_with(" --lib")
                    && let Some(module) = path.file_stem().and_then(|stem| stem.to_str())
                    && module
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_')
                {
                    cmd.covered_by.insert(0, cmd.text.clone());
                    cmd.text.push(' ');
                    cmd.text.push_str(module);
                }
                Some(cmd)
            }
            Some("py") => packages.pytest(rel).map(Check::new),
            Some("go") => packages.go(rel),
            _ => {
                let explicitly_named = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .and_then(named_js_test)
                    .is_some();
                if !explicitly_named
                    && !read_bounded_text(&root.join(path), 2 * 1024 * 1024)
                        .is_some_and(|text| analyzer.has_js_test_entrypoint(path, &text))
                {
                    continue;
                }
                let Some((cmd, name)) = packages.js(rel) else {
                    continue;
                };
                if let Some(name) = name {
                    why.push_str(&format!(" (package {name})"));
                }
                Some(Check::new(cmd))
            }
        };
        add(
            &mut checks,
            cmd,
            Reason {
                priority,
                evidence,
                why,
            },
        );
    }
    // A downstream command may cover a direct one. For a script, a transitive
    // import can also take precedence over a literal contract-test reference.
    let needs_full_graph = !reached.other_sources.is_empty()
        && ((!assets.is_empty() && !checks.is_empty())
            || may_cover_tier_one(&checks, &reached.other_sources, &mut packages, deadline))
        && Instant::now() < deadline;
    Selection {
        checks,
        verified: reached.verified,
        incomplete: inventory.truncated || reached.scan_truncated,
        needs_full_graph,
    }
}

fn may_cover_tier_one(
    checks: &Checks,
    others: &[String],
    packages: &mut Packages<'_>,
    deadline: Instant,
) -> bool {
    let parents: HashSet<_> = checks
        .values()
        .filter(|(reason, _)| reason.priority.tier() == 1)
        .flat_map(|(_, parents)| parents.iter())
        // A downstream match cannot change an existing T1 command's evidence.
        .filter(|parent| {
            checks
                .get(*parent)
                .is_none_or(|(reason, _)| reason.priority.tier() != 1)
        })
        .collect();
    if parents.is_empty() {
        return false;
    }
    packages.cache_cargo_manifests(others, deadline);
    others
        .iter()
        .take_while(|_| Instant::now() < deadline)
        .any(|rel| {
            if rel.ends_with(".go") {
                return packages
                    .go(rel)
                    .is_some_and(|cmd| parents.contains(&cmd.text));
            }
            rel.ends_with(".rs")
                && packages
                    .rust(rel)
                    .is_some_and(|(cmd, _)| parents.contains(&cmd.text))
        })
}
