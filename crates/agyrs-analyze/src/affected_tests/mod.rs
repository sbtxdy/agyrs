//! Suggest executable tests with the narrowest available static evidence.
#[cfg(test)]
mod budget_tests;
mod commands;
mod history;

use crate::dep_graph::{detect_dep_graph_root, infer_dep_graph_probe_start, reverse_dependents};
use crate::workspace_io::{
    DualBudget, Report, compute_checks_budget, read_bounded_text, resolve_canonical_paths,
    validate_checked_cwd, validate_request_paths, walk_repo_files,
};
use agyrs_core::lang::{is_test_path, named_js_test, test_base};
use agyrs_core::paths::rel_posix_under;
use agyrs_core::rayon_bridge::spawn_rayon;
use agyrs_core::workspace::{IndexedDecodeKind, RepoHandle, WorkspaceEngine};
use agyrs_core::{AstAnalyzer, ToolOutput, ToolRuntimeConfig};
use commands::{Check, Packages};
use rayon::prelude::*;
use std::cell::LazyCell;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

#[derive(Debug, Clone, Copy, Ord, PartialOrd, Eq, PartialEq)]
enum Evidence {
    Graph,
    Package,
    Candidate,
}

impl Evidence {
    fn label(self) -> &'static str {
        match self {
            Self::Graph => "dep-graph",
            Self::Package => "pkg-scope",
            Self::Candidate => "candidate",
        }
    }
}

#[derive(Clone, Copy, Ord, PartialOrd, Eq, PartialEq)]
enum Priority {
    Owner,
    Direct,
    Module,
    Downstream,
}

impl Priority {
    fn tier(self) -> u8 {
        match self {
            Self::Owner | Self::Direct => 1,
            Self::Module => 2,
            Self::Downstream => 3,
        }
    }
}

struct Reason {
    priority: Priority,
    evidence: Evidence,
    why: String,
}

type Checks = BTreeMap<String, (Reason, Vec<String>)>;

fn add(checks: &mut Checks, check: Option<Check>, reason: Reason) {
    let Some(check) = check else { return };
    match checks.entry(check.text) {
        std::collections::btree_map::Entry::Vacant(entry) => {
            entry.insert((reason, check.covered_by));
        }
        std::collections::btree_map::Entry::Occupied(mut entry) => {
            let old = &mut entry.get_mut().0;
            let priority = old.priority.min(reason.priority);
            if (reason.priority.tier(), reason.evidence) < (old.priority.tier(), old.evidence) {
                *old = reason;
            }
            old.priority = priority;
        }
    }
}

fn rank(mut checks: Checks) -> Vec<(String, Reason)> {
    let covered: Vec<_> = checks
        .iter()
        .filter_map(|(cmd, (reason, parents))| {
            let parent = parents.iter().rev().find(|key| checks.contains_key(*key))?;
            Some((cmd.clone(), parent.clone(), reason.priority))
        })
        .collect();
    for (cmd, parent, priority) in covered {
        if let Some((reason, _)) = checks.get_mut(&parent) {
            reason.priority = reason.priority.min(priority);
            checks.remove(&cmd);
        }
    }
    let mut ranked: Vec<_> = checks
        .into_iter()
        .map(|(cmd, (reason, _))| (cmd, reason))
        .collect();
    ranked.sort_by_key(|(_, reason)| (reason.priority, reason.evidence));
    ranked
}

fn family(path: &Path) -> &str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
    {
        "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts" => "js",
        ext => ext,
    }
}

fn skip_rust_comment_or_string(source: &str, i: usize) -> Option<usize> {
    let bytes = source.as_bytes();
    let n = bytes.len();
    if bytes[i] == b'/' && i + 1 < n && bytes[i + 1] == b'/' {
        let mut k = i + 2;
        while k < n && bytes[k] != b'\n' {
            k += 1;
        }
        return Some(k);
    }
    if bytes[i] == b'/' && i + 1 < n && bytes[i + 1] == b'*' {
        let mut depth = 1usize;
        let mut k = i + 2;
        while k < n && depth > 0 {
            if bytes[k] == b'/' && k + 1 < n && bytes[k + 1] == b'*' {
                depth += 1;
                k += 2;
            } else if bytes[k] == b'*' && k + 1 < n && bytes[k + 1] == b'/' {
                depth -= 1;
                k += 2;
            } else {
                k += 1;
            }
        }
        return Some(k);
    }
    let is_raw_prefix = (bytes[i] == b'r'
        || ((bytes[i] == b'b' || bytes[i] == b'c') && i + 1 < n && bytes[i + 1] == b'r'))
        && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'));
    if is_raw_prefix {
        let mut j = if bytes[i] == b'r' { i + 1 } else { i + 2 };
        let mut hashes = 0usize;
        while j < n && bytes[j] == b'#' {
            hashes += 1;
            j += 1;
        }
        if j < n && bytes[j] == b'"' {
            let mut k = j + 1;
            while k < n {
                if bytes[k] == b'"' {
                    let mut matched = 0usize;
                    while matched < hashes && k + 1 + matched < n && bytes[k + 1 + matched] == b'#'
                    {
                        matched += 1;
                    }
                    if matched == hashes {
                        return Some(k + 1 + hashes);
                    }
                }
                k += 1;
            }
            return Some(n);
        }
    }
    if bytes[i] == b'"' {
        let mut k = i + 1;
        while k < n {
            if bytes[k] == b'\\' {
                k = (k + 2).min(n);
                continue;
            }
            if bytes[k] == b'"' {
                return Some(k + 1);
            }
            k += 1;
        }
        return Some(n);
    }
    if bytes[i] == b'\'' {
        if i + 1 < n && bytes[i + 1] == b'\\' {
            if i + 2 >= n {
                return Some(n);
            }
            let mut k = i + 3;
            while k < n && bytes[k] != b'\n' {
                if bytes[k] == b'\'' {
                    return Some(k + 1);
                }
                k += 1;
            }
            return Some(k);
        }
        if let Some(ch) = source[i + 1..].chars().next()
            && ch != '\n'
            && ch != '\r'
        {
            let close = i + 1 + ch.len_utf8();
            if close < n && bytes[close] == b'\'' {
                return Some(close + 1);
            }
        }
    }
    None
}

fn is_rust_test_attr_compact(compact: &str) -> bool {
    if compact.starts_with("#[cfg(") && agyrs_core::lang::is_rust_cfg_test_attr(compact) {
        return true;
    }
    let Some(inner) = compact.strip_prefix("#[").and_then(|s| s.strip_suffix(']')) else {
        return false;
    };
    let head = inner.split('(').next().unwrap_or(inner);
    matches!(
        head,
        "test" | "tokio::test" | "rstest" | "rstest::rstest" | "async_std::test"
    )
}

pub(crate) fn rust_source_has_tests(source: &str) -> bool {
    let bytes = source.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;

    while i < n {
        if let Some(next_i) = skip_rust_comment_or_string(source, i) {
            i = next_i;
            continue;
        }
        if bytes[i] == b'#' {
            let mut j = i + 1;
            while j < n && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < n && bytes[j] == b'[' {
                let mut k = j + 1;
                let mut depth = 1usize;
                let mut compact = String::from("#[");
                while k < n && depth > 0 {
                    if let Some(next_k) = skip_rust_comment_or_string(source, k) {
                        k = next_k;
                        continue;
                    }
                    let b = bytes[k];
                    if b == b'[' {
                        depth += 1;
                        compact.push('[');
                    } else if b == b']' {
                        depth -= 1;
                        compact.push(']');
                    } else if !b.is_ascii_whitespace() && b.is_ascii() {
                        compact.push(b as char);
                    }
                    k += 1;
                }
                if depth == 0 && is_rust_test_attr_compact(&compact) {
                    return true;
                }
                i = k;
                continue;
            }
        }
        i += 1;
    }

    false
}

fn rust_test_source(root: &Path, rel: &str, repo: Option<&RepoHandle>) -> Option<Arc<str>> {
    const MAX_BYTES: u64 = 2 * 1024 * 1024;
    let path = root.join(rel);
    let cached = repo.and_then(|repo| {
        let state = repo.read_state();
        let file = &state.files[*state.path_to_idx.get(rel)?];
        // The index tries GB18030 before lossy UTF-8, unlike read_bounded_text.
        if !state.initialized
            || state.catalog_truncated
            || state.has_symlinks_in_scope(rel)
            || file.decode_kind == IndexedDecodeKind::NonUtf8Auto
        {
            return None;
        }
        Some((file.text.clone()?, file.fingerprint))
    });
    if let Some((text, fp)) = cached
        && fp.len <= MAX_BYTES
        && crate::workspace_io::regular_file_fingerprint(&path) == Some(fp)
    {
        return Some(text);
    }
    read_bounded_text(&path, MAX_BYTES).map(Arc::from)
}

fn push_truncated_first_line(out: &mut String, line: &str, budget: DualBudget) {
    const SUFFIX: &str = "...";
    let rem = budget.sub(out).sub(SUFFIX);
    let by_chars = agyrs_core::budget::slice_safe_chars(line, rem.chars);
    let prefix = agyrs_core::budget::slice_utf8_bytes(by_chars, rem.bytes);
    if prefix.len() > 1 {
        out.push_str(prefix);
        out.push_str(SUFFIX);
    }
}

fn ranked_checks(
    root: &Path,
    paths: Vec<String>,
    analyzer: &dyn AstAnalyzer,
    engine: Option<&WorkspaceEngine>,
    deadline: Instant,
) -> (Vec<(String, Reason)>, bool) {
    let canon_root = agyrs_core::paths::canonicalize_best_effort(root);
    let root = canon_root.as_path();
    let paths: BTreeSet<_> = paths.into_iter().collect();
    let dirs: Vec<_> = paths.iter().filter(|p| root.join(p).is_dir()).collect();
    let mut changed: BTreeSet<_> = paths
        .iter()
        .filter(|p| !root.join(p).is_dir())
        .cloned()
        .collect();
    let repo = engine
        .map(|eng| eng.get_or_create_repo(root))
        .filter(|repo| root == repo.root());
    let inventory = repo
        .as_ref()
        .and_then(|repo| {
            repo.sync_if_needed(false);
            let state = repo.read_state();
            if !state.has_healthy_catalog() {
                return None;
            }
            // Explicit hidden/ignored directories absent from the tracked catalog fall back to disk walk.
            if !dirs.iter().all(|d| {
                state
                    .files
                    .iter()
                    .any(|f| crate::workspace_io::is_posix_path_in_dir(&f.rel_posix, d))
            }) {
                return None;
            }
            let mut files = Vec::new();
            let mut truncated = false;
            for f in &state.files {
                if is_test_path(Path::new(&f.rel_posix))
                    || dirs
                        .iter()
                        .any(|d| crate::workspace_io::is_posix_path_in_dir(&f.rel_posix, d))
                {
                    if files.len() >= crate::dep_graph::MAX_SCAN_FILES {
                        truncated = true;
                        break;
                    }
                    files.push(crate::workspace_io::WalkedFile {
                        abs_path: f.abs_path.clone(),
                        rel_path: f.rel_posix.clone(),
                    });
                }
            }
            Some(crate::workspace_io::RepoWalkResult { files, truncated })
        })
        .unwrap_or_else(|| {
            walk_repo_files(
                root,
                root,
                crate::dep_graph::MAX_SCAN_FILES,
                deadline,
                |_, rel| {
                    is_test_path(Path::new(rel))
                        || dirs
                            .iter()
                            .any(|d| crate::workspace_io::is_posix_path_in_dir(rel, d))
                },
            )
        });
    for f in &inventory.files {
        if dirs
            .iter()
            .any(|d| crate::workspace_io::is_posix_path_in_dir(&f.rel_path, d))
        {
            changed.insert(f.rel_path.clone());
        }
    }

    let changed: Vec<_> = changed.into_iter().collect();
    let reached = reverse_dependents(root, &changed, analyzer, engine, deadline);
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
    for rel in &changed {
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
            commands::nearest_manifest(root, &root.join(path), "Cargo.toml")
        })
        .collect();
    let assets: HashSet<_> = changed
        .iter()
        .filter(|p| !matches!(family(Path::new(p)), "rs" | "js" | "py" | "go"))
        .map(String::as_str)
        .collect();
    let mut possible: Vec<_> = inventory
        .files
        .iter()
        .map(|f| f.rel_path.as_str())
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
                        let source = rust_test_source(root, rel, repo.as_deref())?;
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
        let source = LazyCell::new(|| rust_test_source(root, rel, repo.as_deref()));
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
            && commands::nearest_manifest(root, &root.join(rel), "Cargo.toml")
                .is_some_and(|m| schema_packages.contains(&m))
        {
            (
                Priority::Module,
                Evidence::Candidate,
                "contract test in the changed schema's package",
            )
        } else if family(path) == "js"
            && let Some(manifest) =
                commands::nearest_manifest(root, &root.join(path), "package.json")
            && rel_posix_under(root, &manifest).is_some_and(|p| changed.binary_search(&p).is_ok())
        {
            (Priority::Owner, Evidence::Package, "manifest changed")
        } else if family(path) == "py"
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
    (
        rank(checks),
        inventory.truncated || reached.scan_truncated || Instant::now() >= deadline,
    )
}

pub fn tier_one_checks(
    root: &Path,
    path: String,
    analyzer: &dyn AstAnalyzer,
    engine: Option<&WorkspaceEngine>,
    deadline: Instant,
) -> Vec<String> {
    ranked_checks(root, vec![path], analyzer, engine, deadline)
        .0
        .into_iter()
        .filter(|(_, reason)| reason.priority.tier() == 1)
        .map(|(command, _)| command)
        .collect()
}

pub(crate) fn suggest(
    root: &Path,
    paths: Vec<String>,
    analyzer: &dyn AstAnalyzer,
    engine: Option<&WorkspaceEngine>,
    deadline: Instant,
    budget: DualBudget,
) -> Report {
    let mut coverage = agyrs_core::continuation::Coverage::default();
    if paths.is_empty() {
        return Report::bounded(
            "No changed files provided; no affected tests to suggest.".to_string(),
            budget,
            coverage,
        );
    }
    let (ranked, incomplete) = ranked_checks(root, paths, analyzer, engine, deadline);
    if incomplete {
        coverage.scan_gap("test_discovery_limit");
    }
    render_checks(&ranked, budget, coverage)
}

fn render_checks(
    ranked: &[(String, Reason)],
    budget: DualBudget,
    mut coverage: agyrs_core::continuation::Coverage,
) -> Report {
    const HEADER: &str = "Suggested Checks (run each command from the workspace root)";
    const CARGO_NOTE: &str = " (Cargo success with 0 tests confirms compilation only)";
    let mut out = String::from(HEADER);
    if ranked.is_empty() {
        out.push_str("\nNo matching test command found within the scan and output limits.");
        return Report::bounded(out, budget, coverage);
    }

    // Rank already puts every T1 before T2/T3. Reserve executable rows before
    // spending space on explanations, so a verbose reason cannot crowd out a test.
    let mut spare = budget.sub(HEADER);
    let mut rows = Vec::new();
    let mut warned = false;
    for (cmd, reason) in ranked {
        let row = format!("\n- [{}] {cmd}", reason.evidence.label());
        let note = if !warned && cmd.contains("cargo test -p ") {
            CARGO_NOTE
        } else {
            ""
        };
        let left = ranked.len() - rows.len() - 1;
        let reserve = if left > 0 {
            format!("\n... (+{left} more)")
        } else {
            String::new()
        };
        if !spare.fits_joined(&row, note, &reserve) {
            if rows.is_empty() {
                coverage.omit("output_budget");
                // Keep the top command visible under very small budgets, even if
                // the count has to move into the heading ahead of a clipped row.
                out = if left > 0 {
                    format!("Suggested Checks (workspace root, +{left} more)")
                } else {
                    "Suggested Checks".into()
                };
                if budget.sub(&out).fits(&row) {
                    out.push_str(&row);
                    if budget.sub(&out).fits(note) {
                        out.push_str(note);
                    }
                } else {
                    push_truncated_first_line(&mut out, &row, budget);
                }
                return Report::bounded(out, budget, coverage);
            }
            break;
        }
        spare = spare.sub(&row).sub(note);
        warned |= !note.is_empty();
        rows.push((row, reason, note));
    }
    let omitted = ranked.len() - rows.len();
    let mut footer = String::new();
    if omitted > 0 {
        coverage.omit("output_budget");
        let noun = if omitted == 1 { "check" } else { "checks" };
        footer = format!("\n... (+{omitted} more {noun} omitted)");
        if !spare.fits(&footer) {
            footer = format!("\n... (+{omitted} more)");
        }
        spare = spare.sub(&footer);
    }
    for (row, reason, note) in rows {
        out.push_str(&row);
        let tier = reason.priority.tier();
        let mut detail = format!(" — T{tier}: {}", reason.why);
        if !spare.fits(&detail) {
            coverage.omit("output_budget");
            detail = format!(" — T{tier}");
        }
        if spare.fits(&detail) {
            out.push_str(&detail);
            spare = spare.sub(&detail);
        }
        out.push_str(note);
    }
    out.push_str(&footer);
    Report::bounded(out, budget, coverage)
}

pub(crate) async fn collect_checks(
    root: &Path,
    paths: Vec<String>,
    analyzer: Arc<dyn AstAnalyzer>,
    engine: Option<&'static WorkspaceEngine>,
    deadline: Instant,
    budget: DualBudget,
    history_ref: Option<&str>,
) -> Option<Report> {
    let canonical = agyrs_core::paths::canonicalize_best_effort(root);
    let root = canonical.as_path();
    let workspace = canonical.clone();
    let seeds = history_ref.map(|_| paths.clone());
    let suggestions = spawn_rayon(move || {
        suggest(
            &workspace,
            paths,
            analyzer.as_ref(),
            engine,
            deadline,
            budget,
        )
    })
    .await?;
    match (history_ref, seeds) {
        (Some(revision), Some(seeds)) => {
            Some(history::append(suggestions, root, &seeds, revision, deadline, budget).await)
        }
        _ => Some(suggestions),
    }
}

pub(crate) async fn for_paths(
    paths: Vec<String>,
    path_limit: usize,
    max_chars: Option<usize>,
    history_impact: bool,
    cwd: &Path,
    config: ToolRuntimeConfig,
    analyzer: Arc<dyn AstAnalyzer>,
) -> ToolOutput {
    let paths =
        match validate_request_paths(&paths, path_limit, "{\"paths\":[\"src/lib.rs\"]}", true) {
            Ok(paths) => paths,
            Err(err) => return err,
        };
    let cwd = match validate_checked_cwd(cwd) {
        Ok(cwd) => cwd,
        Err(err) => return err,
    };
    let absolute = match resolve_canonical_paths(&paths, &cwd) {
        Ok(v) => v,
        Err(e) => return ToolOutput::err(e),
    };
    let probe_start = infer_dep_graph_probe_start(&cwd, &paths, &absolute);
    let root = detect_dep_graph_root(&probe_start, &absolute);
    let mut relative = Vec::with_capacity(paths.len());
    for (raw, abs) in paths.iter().zip(absolute) {
        let Some(rel) = rel_posix_under(&root, &abs) else {
            return ToolOutput::err(format!("Path outside workspace: {raw}"));
        };
        if !abs.exists() {
            return ToolOutput::err(format!("Path does not exist: {raw}"));
        }
        relative.push(rel);
    }
    let (budget, deadline) = compute_checks_budget(&config, max_chars);
    collect_checks(
        &root,
        relative,
        analyzer,
        config.workspace_engine,
        deadline,
        budget,
        history_impact.then_some("HEAD"),
    )
    .await
    .map_or_else(
        || ToolOutput::err("Test discovery worker failed."),
        Report::into_output,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rust_test_source_reuses_only_current_compatible_text() {
        let ws = crate::tests::TempDirGuard::new("rust-test-source");
        let source = "src/lib.rs";
        let legacy = "src/legacy.rs";
        ws.write(source, "pub fn plain() {}\n");
        ws.write_bytes(legacy, b"// \xd6\xd0\n#[test] fn check() {}\n");
        let engine = WorkspaceEngine::new_default();
        let repo = engine.get_or_create_repo(ws.path());
        repo.sync_if_needed(true);
        let original = {
            let state = repo.read_state();
            assert_eq!(
                state.files[state.path_to_idx[legacy]].decode_kind,
                IndexedDecodeKind::NonUtf8Auto
            );
            state.files[state.path_to_idx[source]]
                .text
                .clone()
                .expect("indexed source")
        };
        let read = |rel| rust_test_source(ws.path(), rel, Some(&repo)).expect("test source");
        assert!(Arc::ptr_eq(&read(source), &original));
        assert_eq!(
            read(legacy).as_ref(),
            read_bounded_text(&ws.path().join(legacy), 1024).expect("disk decoding")
        );
        ws.write(source, "#[test] fn newly_added() {}\n");
        assert!(rust_source_has_tests(&read(source)));
    }
}
