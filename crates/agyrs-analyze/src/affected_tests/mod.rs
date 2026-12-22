//! Suggest executable tests with the narrowest available static evidence.
#[cfg(test)]
mod budget_tests;
pub(crate) mod callers;
mod commands;
mod history;
mod inventory;
mod ranking;

use crate::dep_graph::{SourceVersions, detect_dep_graph_root, infer_dep_graph_probe_start};
use crate::test_source::rust_source_has_tests;
use crate::workspace_io::{
    DualBudget, Report, compute_analyze_budget, read_bounded_text, resolve_canonical_paths,
    validate_checked_cwd, validate_request_paths,
};
use agyrs_core::paths::rel_posix_under;
use agyrs_core::rayon_bridge::spawn_rayon;
use agyrs_core::workspace::{
    FileChangeStamp, IndexedDecodeKind, RepoHandle, SyncedCatalog, WorkspaceEngine,
};
use agyrs_core::{AstAnalyzer, ToolOutput, ToolRuntimeConfig};
use commands::Check;
use ranking::ranked_checks;
use std::collections::BTreeMap;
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
        Some((file.text.clone()?, file.fingerprint, file.stamp))
    });
    if let Some((text, fp, stamp)) = cached
        && fp.len <= MAX_BYTES
        && stamp != FileChangeStamp::default()
        && FileChangeStamp::probe_regular_file(&path) == Some((fp, stamp))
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

pub fn tier_one_checks(
    root: &Path,
    path: String,
    analyzer: &dyn AstAnalyzer,
    engine: Option<&WorkspaceEngine>,
    deadline: Instant,
) -> Vec<String> {
    tier_one_with_sources(root, path, analyzer, engine, deadline, None).0
}

pub(crate) fn tier_one_with_sources(
    root: &Path,
    path: String,
    analyzer: &dyn AstAnalyzer,
    engine: Option<&WorkspaceEngine>,
    deadline: Instant,
    synced_catalog: Option<SyncedCatalog>,
) -> (Vec<String>, SourceVersions) {
    let result = ranked_checks(
        root,
        vec![path],
        analyzer,
        engine,
        deadline,
        true,
        synced_catalog,
    );
    let commands = result
        .ranked
        .into_iter()
        .filter(|(_, reason)| reason.priority.tier() == 1)
        .map(|(command, _)| command)
        .collect();
    (commands, result.verified)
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
    let result = ranked_checks(root, paths, analyzer, engine, deadline, false, None);
    if result.incomplete {
        coverage.scan_gap("test_discovery_limit");
    }
    render_checks(&result.ranked, budget, coverage)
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

pub(crate) struct CheckOptions<'a> {
    pub history_ref: Option<&'a str>,
    pub trace_worktree: bool,
}

pub(crate) async fn collect_checks(
    root: &Path,
    paths: Vec<String>,
    analyzer: Arc<dyn AstAnalyzer>,
    engine: Option<&'static WorkspaceEngine>,
    deadline: Instant,
    budget: DualBudget,
    options: CheckOptions<'_>,
) -> Option<Report> {
    let canonical = agyrs_core::paths::canonicalize_best_effort(root);
    let root = canonical.as_path();
    let workspace = canonical.clone();
    let (request, _waiting) = tokio::sync::oneshot::channel::<()>();
    let (suggestions, paths) = spawn_rayon(move || {
        let mut report = suggest(
            &workspace,
            paths.clone(),
            analyzer.as_ref(),
            engine,
            deadline,
            budget,
        );
        if options.trace_worktree && report.coverage.complete() && !paths.is_empty() {
            let header = format!("\n## {}", callers::TITLE);
            let mut spare = budget.sub(&report.text);
            let rows = callers::candidates(
                &workspace,
                callers::Target::Paths(&paths),
                analyzer.as_ref(),
                engine,
                deadline,
                || request.is_closed(),
                &mut report.coverage,
            );
            for (index, row) in rows.iter().enumerate() {
                let prefix = if index == 0 { header.as_str() } else { "" };
                if !spare.fits_joined(prefix, "\n", row) {
                    report.coverage.omit("output_budget");
                    break;
                }
                report.text.push_str(prefix);
                report.text.push('\n');
                report.text.push_str(row);
                spare = spare.sub(prefix).sub("\n").sub(row);
            }
        }
        (report, paths)
    })
    .await?;
    match options.history_ref {
        Some(revision) => {
            Some(history::append(suggestions, root, &paths, revision, deadline, budget).await)
        }
        None => Some(suggestions),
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
    let (budget, deadline) = compute_analyze_budget(&config, max_chars);
    collect_checks(
        &root,
        relative,
        analyzer,
        config.workspace_engine,
        deadline,
        budget,
        CheckOptions {
            history_ref: history_impact.then_some("HEAD"),
            trace_worktree: true,
        },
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
    fn cargo_ancestor_lookups_share_hits_and_misses_only_within_one_selection() {
        let ws = crate::tests::TempDirGuard::new("cargo-ancestors");
        let root = ws.path();
        ws.write("Cargo.toml", "[package]\nname='outer'\n");
        ws.write("pkg/Cargo.toml", "[package]\nname='inner'\n");
        let mut packages = commands::Packages::new(root);
        packages.cache_cargo_manifests(
            &["pkg/src/a/mod.rs".into(), "pkg/src/b/mod.rs".into()],
            Instant::now() + std::time::Duration::from_secs(10),
        );

        // A sibling reuses both the missing src manifest and the enclosing package.
        ws.write("pkg/src/Cargo.toml", "[package]\nname='new'\n");
        std::fs::remove_file(root.join("pkg/Cargo.toml")).unwrap();
        let sibling = root.join("pkg/src/c/mod.rs");
        assert_eq!(
            packages.cargo_manifest(&sibling),
            Some(root.join("pkg/Cargo.toml"))
        );

        let mut next = commands::Packages::new(root);
        assert_eq!(
            next.cargo_manifest(&sibling),
            Some(root.join("pkg/src/Cargo.toml"))
        );
        assert_eq!(
            next.cargo_manifest(&root.join("pkg/tests/test.rs")),
            Some(root.join("Cargo.toml"))
        );
    }

    #[test]
    fn tier_one_keeps_covering_commands_with_and_without_workspace_index() {
        let ws = crate::tests::TempDirGuard::new("tier-one-reuse");
        ws.write("Cargo.toml", "[package]\nname='demo'\nversion='0.1.0'\n");
        ws.write("src/lib.rs", "pub fn run() {}\n");
        ws.write("tests/common/lib.rs", "#[test] fn check() {}\n");
        ws.write("go.mod", "module example.org/demo\n");
        ws.write("api/sub/core.go", "package sub\n");
        ws.write("api/core_test.go", "package api\n");
        let engine = WorkspaceEngine::new_default();
        let checks = |rel: &str, engine: Option<&WorkspaceEngine>| {
            tier_one_checks(
                ws.path(),
                rel.into(),
                &agyrs_outline::TreeSitterAstAnalyzer,
                engine,
                Instant::now() + std::time::Duration::from_secs(10),
            )
        };
        for engine in [None, Some(&engine), Some(&engine)] {
            assert_eq!(checks("src/lib.rs", engine), ["cargo test -p demo --tests"]);
            assert_eq!(checks("api/sub/core.go", engine), ["go test ./api/..."]);
        }
    }

    use agyrs_outline::TreeSitterAstAnalyzer;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountImports(AtomicUsize);
    impl AstAnalyzer for CountImports {
        fn is_supported_path(&self, path: &Path) -> bool {
            TreeSitterAstAnalyzer.is_supported_path(path)
        }

        fn extract_symbols(&self, path: &Path, lines: &[&str]) -> Vec<agyrs_core::OutlineSymbol> {
            TreeSitterAstAnalyzer.extract_symbols(path, lines)
        }

        fn extract_imports(&self, path: &Path, source: &str) -> Vec<agyrs_core::ImportedModule> {
            self.0.fetch_add(1, Ordering::Relaxed);
            TreeSitterAstAnalyzer.extract_imports(path, source)
        }
    }

    #[test]
    fn tier_one_reads_tests_first_and_full_graph_fills_in_other_edges() {
        let ws = crate::tests::TempDirGuard::new("tier-one-cold");
        ws.write("Cargo.toml", "[package]\nname='demo'\nversion='0.1.0'\n");
        ws.write("src/lib.rs", "pub mod leaf; pub mod bridge;\n");
        ws.write("src/leaf.rs", "pub fn work() {}\n");
        ws.write("src/bridge.rs", "pub use crate::leaf::work;\n");
        ws.write(
            "src/leaf/worker.rs",
            "use super::work;\n#[test] fn runs() { work(); }\n",
        );
        ws.write("tests/run.test.js", "import '../src/leaf.rs';\n");
        let engine = WorkspaceEngine::new_default();
        let repo = engine.get_or_create_repo(ws.path());
        repo.sync_if_needed(true);
        let analyzer = CountImports(AtomicUsize::new(0));
        let deadline = || Instant::now() + std::time::Duration::from_secs(10);
        let checks = || {
            tier_one_checks(
                ws.path(),
                "src/leaf.rs".into(),
                &analyzer,
                Some(&engine),
                deadline(),
            )
        };
        let expected = [
            "cargo test -p demo --lib",
            "node --test ./tests/run.test.js",
        ];
        assert_eq!(checks(), expected);
        assert_eq!(analyzer.0.swap(0, Ordering::Relaxed), 2);
        assert_eq!(checks(), expected);
        assert_eq!(analyzer.0.swap(0, Ordering::Relaxed), 0);
        let graph =
            crate::dep_graph::load_full_dep_graph(ws.path(), &analyzer, Some(&engine), deadline());
        assert_eq!(analyzer.0.load(Ordering::Relaxed), 3);
        assert_eq!(graph.scanned_files, 5);
        assert!(!graph.scan_truncated);
        assert!(graph.reverse_edges["src/leaf.rs"].contains("src/leaf/worker.rs"));
        assert!(graph.reverse_edges["src/leaf.rs"].contains("src/bridge.rs"));
        assert_eq!(checks(), expected);
    }

    #[test]
    fn tier_one_skips_already_covered_contracts_and_keeps_script_references() {
        let ws = crate::tests::TempDirGuard::new("tier-one-contract");
        ws.write("Cargo.toml", "[package]\nname='demo'\nversion='0.1.0'\n");
        ws.write("src/lib.rs", "pub mod leaf; pub mod other;\n");
        ws.write("src/leaf.rs", "pub fn work() {}\n");
        ws.write("src/other.rs", "pub fn helper() {}\n");
        ws.write("run.ps1", "Write-Output 'running'\n");
        ws.write("src/contract_tests.rs", "use crate::leaf::work;\n#[test] fn runs() { work(); assert_ne!(\"run.ps1\", \"\"); }\n");
        ws.write(
            "src/other_tests.rs",
            "use crate::other::helper;\n#[test] fn runs() { helper(); }\n",
        );
        let engine = WorkspaceEngine::new_default();
        engine.get_or_create_repo(ws.path()).sync_if_needed(true);
        let analyzer = CountImports(AtomicUsize::new(0));
        let checks = |path: &str| {
            tier_one_checks(
                ws.path(),
                path.into(),
                &analyzer,
                Some(&engine),
                Instant::now() + std::time::Duration::from_secs(10),
            )
        };
        assert_eq!(checks("src/leaf.rs"), ["cargo test -p demo --lib"]);
        assert_eq!(analyzer.0.load(Ordering::Relaxed), 2);
        assert_eq!(
            checks("run.ps1"),
            ["cargo test -p demo --lib contract_tests"]
        );
        assert_eq!(
            checks("run.ps1"),
            ["cargo test -p demo --lib contract_tests"]
        );
    }

    #[test]
    fn tier_one_refreshes_files_entering_and_leaving_the_test_set() {
        let ws = crate::tests::TempDirGuard::new("tier-one-test-edits");
        ws.write("Cargo.toml", "[package]\nname='demo'\nversion='0.1.0'\n");
        ws.write("src/lib.rs", "pub mod leaf;\n");
        ws.write("src/leaf.rs", "pub fn work() {}\n");
        ws.write("src/main.rs", "fn main() {}\n");
        let engine = WorkspaceEngine::new_default();
        engine.get_or_create_repo(ws.path()).sync_if_needed(true);
        let deadline = || Instant::now() + std::time::Duration::from_secs(10);
        let checks = || {
            tier_one_checks(
                ws.path(),
                "src/leaf.rs".into(),
                &TreeSitterAstAnalyzer,
                Some(&engine),
                deadline(),
            )
        };
        assert_eq!(checks(), ["cargo test -p demo --lib"]);
        ws.write(
            "src/main.rs",
            "use demo::leaf::work;\n#[test] fn runs() { work(); }\nfn main() {}\n",
        );
        assert_eq!(checks(), ["cargo test -p demo"]);
        ws.write("src/main.rs", "fn main() {}\n");
        assert_eq!(checks(), ["cargo test -p demo --lib"]);
        let graph = crate::dep_graph::load_full_dep_graph(
            ws.path(),
            &TreeSitterAstAnalyzer,
            Some(&engine),
            deadline(),
        );
        assert!(!graph.forward_edges.contains_key("src/main.rs"));
    }

    #[test]
    fn tier_one_rechecks_inline_tests_after_same_fingerprint_edit() {
        let ws = crate::tests::TempDirGuard::new("tier-one-stamp");
        ws.write("Cargo.toml", "[package]\nname='demo'\nversion='0.1.0'\n");
        ws.write("src/lib.rs", "pub mod leaf;\n");
        ws.write("src/leaf.rs", "pub fn work() {}\n");
        let source = "use demo::leaf::work;\n#[xxxx] fn runs() { work(); }\nfn main() {}\n";
        ws.write("src/main.rs", source);
        let engine = WorkspaceEngine::new_default();
        let repo = engine.get_or_create_repo(ws.path());
        repo.sync_if_needed(true);
        let checks = || {
            tier_one_checks(
                ws.path(),
                "src/leaf.rs".into(),
                &TreeSitterAstAnalyzer,
                Some(&engine),
                Instant::now() + std::time::Duration::from_secs(10),
            )
        };
        assert_eq!(checks(), ["cargo test -p demo --lib"]);
        let path = ws.path().join("src/main.rs");
        crate::diff_impact::register_post_sync_hook(repo.root().to_owned(), move || {
            let before = std::fs::metadata(&path).unwrap();
            std::fs::write(&path, source.replace("xxxx", "test")).unwrap();
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(before.modified().unwrap())
                .unwrap();
        });
        assert_eq!(checks(), ["cargo test -p demo"]);
    }

    #[test]
    fn tier_one_includes_a_wider_command_two_hops_away() {
        let ws = crate::tests::TempDirGuard::new("tier-one-coverage");
        ws.write("Cargo.toml", "[package]\nname='demo'\nversion='0.1.0'\n");
        ws.write("src/lib.rs", "pub mod leaf; pub mod bridge;\n");
        ws.write("src/leaf.rs", "pub fn work() {}\n");
        ws.write("src/bridge.rs", "pub use crate::leaf::work;\n");
        ws.write(
            "tests/common/wide.rs",
            "use demo::bridge::work;\n#[test] fn runs() { work(); }\n",
        );
        let engine = WorkspaceEngine::new_default();
        let repo = engine.get_or_create_repo(ws.path());
        repo.sync_if_needed(true);
        for index in [Some(&engine), Some(&engine), None] {
            assert_eq!(
                tier_one_checks(
                    ws.path(),
                    "src/leaf.rs".into(),
                    &TreeSitterAstAnalyzer,
                    index,
                    Instant::now() + std::time::Duration::from_secs(10)
                ),
                ["cargo test -p demo --tests"]
            );
        }
    }

    #[test]
    fn tier_one_fallback_rebuilds_inventory_after_repo_generation_changes() {
        let ws = crate::tests::TempDirGuard::new("tier-one-stale-inventory");
        ws.write("Cargo.toml", "[package]\nname='demo'\nversion='0.1.0'\n");
        ws.write("src/lib.rs", "pub mod leaf; pub mod bridge;\n");
        ws.write("src/leaf.rs", "pub fn work() {}\n");
        ws.write("src/bridge.rs", "pub use crate::leaf::work;\n");
        ws.write(
            "tests/common/wide.rs",
            "use demo::bridge::work;\n#[test] fn runs() { work(); }\n",
        );
        ws.write(
            "other/Cargo.toml",
            "[package]\nname='other'\nversion='0.1.0'\n",
        );
        let engine = WorkspaceEngine::new_default();
        let repo = engine.get_or_create_repo(ws.path());
        repo.sync_if_needed(true);
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        let load = || inventory::load(repo.root(), &[], Some(&repo), deadline, None);
        let initial = load();
        assert!(Arc::ptr_eq(&initial, &load()));

        // This test has no import. Only a new inventory can match its name,
        // and its separate package keeps the wider command from covering it.
        let test_dir = repo.root().join("other/tests");
        crate::diff_impact::register_post_sync_hook(repo.root().to_owned(), move || {
            std::fs::create_dir(&test_dir).unwrap();
            std::fs::write(test_dir.join("leaf.rs"), "#[test] fn runs() {}\n").unwrap();
        });
        let synced_catalog = repo.sync_for_catalog_reuse().1;
        let ranking::RankedChecks {
            ranked, incomplete, ..
        } = ranked_checks(
            repo.root(),
            vec!["src/leaf.rs".into()],
            &TreeSitterAstAnalyzer,
            Some(&engine),
            deadline,
            true,
            synced_catalog,
        );
        assert!(!incomplete);
        let updated = load();
        assert_ne!(initial.catalog, updated.catalog);
        assert!(Arc::ptr_eq(&updated, &load()));
        assert!(ranked.iter().any(|(cmd, _)| cmd.contains("--test leaf")));
        assert!(
            ranked
                .iter()
                .any(|(cmd, _)| cmd == "cargo test -p demo --tests")
        );
    }

    #[test]
    fn tier_one_reuses_the_existing_graph_and_refreshes_changed_imports() {
        let ws = crate::tests::TempDirGuard::new("tier-one-imports");
        ws.write("src/input.js", "export const x = 1;\n");
        ws.write("tests/run.test.js", "import '../src/input.js';\n");
        let engine = WorkspaceEngine::new_default();
        let analyzer = CountImports(AtomicUsize::new(0));
        let deadline = || Instant::now() + std::time::Duration::from_secs(10);
        crate::dep_graph::load_full_dep_graph(ws.path(), &analyzer, Some(&engine), deadline());
        assert_eq!(analyzer.0.swap(0, Ordering::Relaxed), 2);
        let checks = || {
            tier_one_checks(
                ws.path(),
                "src/input.js".into(),
                &analyzer,
                Some(&engine),
                deadline(),
            )
        };
        assert_eq!(checks(), ["node --test ./tests/run.test.js"]);
        assert_eq!(analyzer.0.swap(0, Ordering::Relaxed), 0);

        ws.write("tests/run.test.js", "export const unused = 1;\n");
        assert!(checks().is_empty());
        assert_eq!(analyzer.0.swap(0, Ordering::Relaxed), 1);
        ws.write("tests/next.test.js", "import '../src/input.js';\n");
        assert_eq!(checks(), ["node --test ./tests/next.test.js"]);
        assert_eq!(analyzer.0.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn rust_test_source_reuses_only_current_compatible_text() {
        let ws = crate::tests::TempDirGuard::new("rust-test-source");
        let source = "src/lib.rs";
        let legacy = "src/legacy.rs";
        let plain = "#[xxxx] fn plain() {}\n";
        ws.write(source, plain);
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
        // The graph saw the original revision. A later reader must still
        // detect an edit made before the watcher delivers its notification.
        let reached = crate::dep_graph::reverse_dependents(
            repo.root(),
            &[source.into()],
            &TreeSitterAstAnalyzer,
            Some((&engine, &repo)),
            Instant::now() + std::time::Duration::from_secs(10),
            false,
        );
        let id = {
            let state = repo.read_state();
            state.files[state.path_to_idx[source]].id
        };
        assert!(reached.verified.contains_key(&id));
        let path = ws.path().join(source);
        let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
        ws.write(source, &plain.replace("xxxx", "test"));
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        assert!(rust_source_has_tests(&read(source)));
        ws.write(source, "#[test] fn newly_added() {}\n");
        assert!(rust_source_has_tests(&read(source)));
    }
}
