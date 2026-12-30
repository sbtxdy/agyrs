//! Incremental per-repository dependency graph backed by `WorkspaceEngine`.
//!
//! Caches `ImportResolver` and per-file resolved edges across calls. Editing a single source
//! file re-parses and re-resolves ONLY that file (<0.5 ms), while manifest/catalog changes
//! rebuild `ImportResolver` and re-resolve from `FileAstCache` with zero Tree-sitter re-parsing.

pub(crate) use super::cache_state::CachedRepoDepGraph;
use super::cache_state::{
    ExtractTask, GenerationSnapshot, extract_dirty_tasks, is_dep_graph_manifest_rel,
    partition_test_importers, probe_live_states, resolver_inputs_stale,
    snapshot_manifest_fingerprints,
};
use super::format::render_dep_graph;
use super::graph::{
    BuiltDependencyGraph, FullDepGraphSnapshot, MAX_SOURCE_FILE_BYTES, ResolvedFileEdges,
    resolve_imports_to_edges,
};
use super::resolve::ImportResolver;
use super::{
    DepDirection, DepGraphOpts, FocusResolveOutcome, MAX_SCAN_FILES, is_dep_graph_source_path,
    resolve_focus_paths,
};
use crate::workspace_io::{Report, is_posix_path_in_dir, walk_repo_files};
use agyrs_core::lang::is_test_path;
use agyrs_core::paths::canonicalize_best_effort;
use agyrs_core::workspace::{FileChangeStamp, RepoHandle, WorkspaceEngine};
use agyrs_core::{AstAnalyzer, ImportedModule, ToolOutput};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

#[cfg(test)]
mod snapshot_tests;

/// Selects which structured value a cache query should publish.
///
/// Query execution and presentation are intentionally separate. The cache never uses a
/// `ToolOutput` as an in-process data carrier, which keeps reverse-dependency and snapshot
/// consumers independent from the user-facing wire format.
#[derive(Clone, Copy)]
pub(super) enum CachedGraphQuery {
    Render { expand_projects: bool },
    Reverse { direct_tests: bool },
    FullSnapshot,
}

pub(super) enum CachedGraphResult {
    Render(Report),
    Reverse(super::ReverseDependents),
    FullSnapshot(Arc<FullDepGraphSnapshot>),
}

/// Attempts to serve `dep_graph` via `WorkspaceEngine`'s incremental graph cache.
/// Returns `None` if any edge condition requires falling back to a direct disk walk
/// (e.g. symlinked repo, truncated catalog, explicit focus path outside default catalog,
/// stale concurrent generation, or `opts.root` differing from the tracked repo root).
pub(super) fn try_execute_dep_graph_cached(
    opts: &DepGraphOpts,
    ast_analyzer: &dyn AstAnalyzer,
    engine: &WorkspaceEngine,
) -> Option<ToolOutput> {
    match execute_cached(
        opts,
        ast_analyzer,
        engine,
        CachedGraphQuery::Render {
            expand_projects: false,
        },
    )? {
        CachedGraphResult::Render(report) => Some(report.into_output()),
        CachedGraphResult::Reverse(_) | CachedGraphResult::FullSnapshot(_) => None,
    }
}

pub(super) fn execute_cached(
    opts: &DepGraphOpts,
    ast_analyzer: &dyn AstAnalyzer,
    engine: &WorkspaceEngine,
    query: CachedGraphQuery,
) -> Option<CachedGraphResult> {
    let repo: Arc<RepoHandle> = engine.get_or_create_repo(&opts.root);
    if canonicalize_best_effort(&opts.root) != repo.root() {
        return None;
    }
    repo.sync_if_needed(false);
    execute_on_synced_repo(opts, ast_analyzer, engine, &repo, query)
}

struct CachedDepsContext<'a> {
    opts: &'a DepGraphOpts,
    ast_analyzer: &'a dyn AstAnalyzer,
    engine: &'a WorkspaceEngine,
    repo: &'a RepoHandle,
    cache_ext: &'a Arc<CachedRepoDepGraph>,
    snap: GenerationSnapshot,
    focus_files: Vec<String>,
    focus_set: HashSet<String>,
    focus_truncated: bool,
    verify_live_disk: bool,
    watcher_active: bool,
    render_key: String,
}

mod execute;
pub(super) use execute::execute_on_synced_repo;

#[cfg(test)]
mod tests {
    use super::super::cache_state::{
        CachedFileEntry, DepGraphCacheState, MAX_RENDERED_GRAPH_CACHE,
    };
    use super::*;
    use agyrs_core::OutlineSymbol;
    use agyrs_core::workspace::FileFingerprint;
    use parking_lot::Mutex;
    use rayon::prelude::*;
    use std::fs;
    use std::time::Duration;

    pub(super) struct DummyImportAnalyzer;

    impl AstAnalyzer for DummyImportAnalyzer {
        fn is_supported_path(&self, path: &Path) -> bool {
            path.extension().and_then(|e| e.to_str()) == Some("ts")
        }
        fn extract_symbols(&self, _path: &Path, _lines: &[&str]) -> Vec<OutlineSymbol> {
            Vec::new()
        }
        fn extract_imports(&self, _path: &Path, source: &str) -> Vec<ImportedModule> {
            source
                .lines()
                .enumerate()
                .filter_map(|(i, line)| {
                    let rest = line.strip_prefix("import '")?.strip_suffix("';")?;
                    Some(ImportedModule {
                        alias: None,
                        specifier: rest.to_string(),
                        line: i + 1,
                        end_line: i + 1,
                        kind: "import".to_string(),
                        is_reexport: false,
                    })
                })
                .collect()
        }
    }

    #[test]
    fn concurrent_dep_graph_cached_on_global_rayon_pool_never_deadlocks() {
        let root = std::env::temp_dir().join(format!(
            "agy-depgraph-rayon-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&root).unwrap();
        for i in 0..12 {
            let next = (i + 1) % 12;
            fs::write(
                root.join(format!("m{i}.ts")),
                format!("import './m{next}';\nexport const v{i} = {i};\n"),
            )
            .unwrap();
        }
        let canon_root = canonicalize_best_effort(&root);
        let engine = WorkspaceEngine::new_default();
        let analyzer = DummyImportAnalyzer;

        // Hammer the same RepoHandle concurrently from inside the global Rayon pool
        // with mixed `Deps` and `Both` requests to verify zero lock/work-stealing deadlock.
        let results: Vec<ToolOutput> = (0..12)
            .into_par_iter()
            .map(|i| {
                let opts = DepGraphOpts {
                    root: canon_root.clone(),
                    input_cwd: canon_root.clone(),
                    raw_paths: vec![format!("m{}.ts", i % 4)],
                    direction: if i % 2 == 0 {
                        DepDirection::Deps
                    } else {
                        DepDirection::Both
                    },
                    depth: 2,
                    detect_cycles: true,
                    include_external: false,
                    exclude_tests: false,
                    max_chars: Some(9000),
                    max_bytes: Some(9800),
                    deadline: Instant::now() + Duration::from_secs(10),
                };
                try_execute_dep_graph_cached(&opts, &analyzer, &engine)
                    .expect("cached dep_graph should succeed")
            })
            .collect();

        assert_eq!(results.len(), 12);
        for out in results {
            assert!(!out.is_error, "unexpected error: {}", out.text);
            assert!(out.text.contains("Focus Nodes"));
        }
        let _ = fs::remove_dir_all(&root);
    }

    struct StagedImportAnalyzer {
        pause_on_marker: String,
        paused_once: std::sync::atomic::AtomicBool,
        entered_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
        resume_rx: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    }

    impl StagedImportAnalyzer {
        fn new(
            pause_on_marker: &str,
            entered_tx: std::sync::mpsc::Sender<()>,
            resume_rx: std::sync::mpsc::Receiver<()>,
        ) -> Self {
            Self {
                pause_on_marker: pause_on_marker.to_string(),
                paused_once: std::sync::atomic::AtomicBool::new(false),
                entered_tx: Mutex::new(Some(entered_tx)),
                resume_rx: Mutex::new(Some(resume_rx)),
            }
        }
    }

    impl AstAnalyzer for StagedImportAnalyzer {
        fn is_supported_path(&self, path: &Path) -> bool {
            path.extension().and_then(|e| e.to_str()) == Some("ts")
        }
        fn extract_symbols(&self, _path: &Path, _lines: &[&str]) -> Vec<OutlineSymbol> {
            Vec::new()
        }
        fn extract_imports(&self, _path: &Path, source: &str) -> Vec<ImportedModule> {
            if source.contains(&self.pause_on_marker)
                && !self
                    .paused_once
                    .swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                if let Some(tx) = self.entered_tx.lock().take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = self.resume_rx.lock().take() {
                    let _ = rx.recv_timeout(Duration::from_secs(5));
                }
            }
            DummyImportAnalyzer.extract_imports(_path, source)
        }
    }

    pub(super) fn make_dep_opts(
        canon_root: &Path,
        raw_path: &str,
        direction: DepDirection,
    ) -> DepGraphOpts {
        DepGraphOpts {
            root: canon_root.to_path_buf(),
            input_cwd: canon_root.to_path_buf(),
            raw_paths: vec![raw_path.to_string()],
            direction,
            depth: 2,
            detect_cycles: true,
            include_external: false,
            exclude_tests: false,
            max_chars: Some(9000),
            max_bytes: Some(9800),
            deadline: Instant::now() + Duration::from_secs(10),
        }
    }

    fn make_staged_fixture(tag: &str) -> (PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "agy-depgraph-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("a.ts"), "import './b';\n").unwrap();
        fs::write(root.join("b.ts"), "export const b = 1;\n").unwrap();
        fs::write(root.join("c.ts"), "export const c = 2;\n").unwrap();
        let canon = canonicalize_best_effort(&root);
        (root, canon)
    }

    #[test]
    fn empty_focus_distinguishes_an_exhausted_walk_from_a_complete_scan() {
        let workspace = crate::tests::TempDirGuard::new("dep-empty");
        workspace.write("docs/readme.md", "no sources here\n");
        let root = canonicalize_best_effort(workspace.path());
        let opts = make_dep_opts(&root, "docs", DepDirection::Both);
        let engine = WorkspaceEngine::new_default();
        let warm = try_execute_dep_graph_cached(&opts, &DummyImportAnalyzer, &engine).unwrap();
        let cold = super::super::execute_disk_graph(opts, &DummyImportAnalyzer, None);
        assert_eq!(cold, warm);
        assert_eq!(cold.structured_content.unwrap()["complete"], true);

        workspace.write("docs/a.ts", "export const a = 1;\n");
        let mut expired = make_dep_opts(&root, "docs", DepDirection::Both);
        expired.deadline = Instant::now();
        let out = super::super::execute_disk_graph(expired, &DummyImportAnalyzer, None);
        assert!(
            !out.is_error && out.text.contains("scan capped"),
            "{}",
            out.text
        );
        let meta = out.structured_content.unwrap();
        assert_eq!(meta["complete"], false);
        assert_eq!(meta["scan_complete"], false);
        assert_eq!(meta["reasons"], serde_json::json!(["scan_limit"]));
    }

    #[test]
    fn both_and_rdeps_stale_writeback_aborts_when_content_or_rendered_generation_advances() {
        // Case 1 (`Both`): newer `Both` commits `c.ts` and bumps `synced_content_generation`.
        let (root_both, canon_both) = make_staged_fixture("stale-both");
        let engine_both = Arc::new(WorkspaceEngine::new_default());
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        let analyzer_both = Arc::new(StagedImportAnalyzer::new("./b", entered_tx, resume_rx));

        let stale_both = {
            let (root, engine, analyzer) = (
                canon_both.clone(),
                Arc::clone(&engine_both),
                Arc::clone(&analyzer_both),
            );
            std::thread::spawn(move || {
                try_execute_dep_graph_cached(
                    &make_dep_opts(&root, "a.ts", DepDirection::Both),
                    analyzer.as_ref(),
                    engine.as_ref(),
                )
            })
        };
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("stale Both should pause during extraction");

        fs::write(root_both.join("a.ts"), "import './c';\n// gen-2\n").unwrap();
        let fresh = try_execute_dep_graph_cached(
            &make_dep_opts(&canon_both, "a.ts", DepDirection::Both),
            analyzer_both.as_ref(),
            engine_both.as_ref(),
        )
        .expect("fresh Both should populate cache");
        assert!(
            !fresh.is_error && fresh.text.contains("c.ts") && !fresh.text.contains("b.ts"),
            "{}",
            fresh.text
        );

        let repo_both = engine_both.get_or_create_repo(&canon_both);
        let expected_gen = repo_both.read_state().content_generation;
        let cache_ext_both = repo_both.dep_graph_extension(CachedRepoDepGraph::new);
        assert_eq!(
            cache_ext_both.inner.lock().synced_content_generation,
            expected_gen
        );

        resume_tx.send(()).expect("resume stale Both");
        assert!(
            stale_both.join().expect("join stale Both").is_none(),
            "stale Both must abort when synced_content_generation advanced"
        );
        {
            let st = cache_ext_both.inner.lock();
            assert_eq!(st.synced_content_generation, expected_gen);
            assert!(
                st.graph
                    .forward_edges
                    .get("a.ts")
                    .is_some_and(|s| s.contains("c.ts") && !s.contains("b.ts"))
            );
            assert!(
                st.graph
                    .reverse_edges
                    .get("c.ts")
                    .is_some_and(|r| r.contains("a.ts"))
            );
            assert!(!st.graph.reverse_edges.contains_key("b.ts"));
        }
        let _ = fs::remove_dir_all(&root_both);

        // Case 2 (`Rdeps`): newer `Deps` advances `rendered_generation` while `synced_content_generation == 0`.
        let (root_rdeps, canon_rdeps) = make_staged_fixture("stale-rdeps");
        let engine_rdeps = Arc::new(WorkspaceEngine::new_default());
        let (entered_tx2, entered_rx2) = std::sync::mpsc::channel();
        let (resume_tx2, resume_rx2) = std::sync::mpsc::channel();
        let analyzer_rdeps = Arc::new(StagedImportAnalyzer::new("./b", entered_tx2, resume_rx2));

        let stale_rdeps = {
            let (root, engine, analyzer) = (
                canon_rdeps.clone(),
                Arc::clone(&engine_rdeps),
                Arc::clone(&analyzer_rdeps),
            );
            std::thread::spawn(move || {
                try_execute_dep_graph_cached(
                    &make_dep_opts(&root, "b.ts", DepDirection::Rdeps),
                    analyzer.as_ref(),
                    engine.as_ref(),
                )
            })
        };
        entered_rx2
            .recv_timeout(Duration::from_secs(5))
            .expect("stale Rdeps should pause during extraction");

        fs::write(root_rdeps.join("a.ts"), "import './c';\n// gen-2 deps\n").unwrap();
        let fresh_deps = try_execute_dep_graph_cached(
            &make_dep_opts(&canon_rdeps, "a.ts", DepDirection::Deps),
            analyzer_rdeps.as_ref(),
            engine_rdeps.as_ref(),
        )
        .expect("fresh Deps should advance rendered_generation");
        assert!(
            !fresh_deps.is_error && fresh_deps.text.contains("c.ts"),
            "{}",
            fresh_deps.text
        );

        let repo_rdeps = engine_rdeps.get_or_create_repo(&canon_rdeps);
        let expected_rendered = repo_rdeps.read_state().content_generation;
        let cache_ext_rdeps = repo_rdeps.dep_graph_extension(CachedRepoDepGraph::new);
        {
            let st = cache_ext_rdeps.inner.lock();
            assert_eq!(st.rendered_generation, expected_rendered);
            assert_eq!(st.synced_content_generation, 0);
        }

        resume_tx2.send(()).expect("resume stale Rdeps");
        assert!(
            stale_rdeps.join().expect("join stale Rdeps").is_none(),
            "stale Rdeps must abort when rendered_generation advanced"
        );
        {
            let st = cache_ext_rdeps.inner.lock();
            assert!(!st.full_graph_built);
            assert_eq!(st.synced_content_generation, 0);
            assert!(
                st.graph
                    .forward_edges
                    .get("a.ts")
                    .is_some_and(|s| s.contains("c.ts") && !s.contains("b.ts"))
            );
        }
        let _ = fs::remove_dir_all(&root_rdeps);
    }

    #[test]
    fn rendered_generation_never_regresses_or_overwrites_newer_cache_on_out_of_order_deps() {
        let mut st = DepGraphCacheState {
            catalog_generation: 1,
            manifest_generation: 1,
            ..DepGraphCacheState::default()
        };
        assert!(st.prepare_render_generation(2));
        st.store_rendered("k".to_string(), "gen-2-output".to_string(), 2, 1, 1, 0);

        assert!(!st.prepare_render_generation(1));
        assert_eq!(st.rendered_generation, 2);
        st.store_rendered(
            "k".to_string(),
            "stale-gen-1-output".to_string(),
            1,
            1,
            1,
            0,
        );
        assert_eq!(
            st.rendered_cache.get("k").map(String::as_str),
            Some("gen-2-output")
        );

        // Concurrent staged `Deps` race: stale gen-1 pauses while gen-2 finishes and caches `c.ts`.
        let (root, canon) = make_staged_fixture("stale-deps-rendered-gen");
        let engine = Arc::new(WorkspaceEngine::new_default());
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        let analyzer = Arc::new(StagedImportAnalyzer::new("./b", entered_tx, resume_rx));

        let stale_deps = {
            let (root, engine, analyzer) =
                (canon.clone(), Arc::clone(&engine), Arc::clone(&analyzer));
            std::thread::spawn(move || {
                try_execute_dep_graph_cached(
                    &make_dep_opts(&root, "a.ts", DepDirection::Deps),
                    analyzer.as_ref(),
                    engine.as_ref(),
                )
            })
        };
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("stale Deps should pause during extraction");

        fs::write(root.join("a.ts"), "import './c';\n// gen-2\n").unwrap();
        let fresh_deps = try_execute_dep_graph_cached(
            &make_dep_opts(&canon, "a.ts", DepDirection::Deps),
            analyzer.as_ref(),
            engine.as_ref(),
        )
        .expect("fresh Deps should populate gen-2 cache");
        assert!(
            !fresh_deps.is_error
                && fresh_deps.text.contains("c.ts")
                && !fresh_deps.text.contains("b.ts"),
            "{}",
            fresh_deps.text
        );

        let repo = engine.get_or_create_repo(&canon);
        let expected_rendered = repo.read_state().content_generation;
        let cache_ext = repo.dep_graph_extension(CachedRepoDepGraph::new);
        assert_eq!(
            cache_ext.inner.lock().rendered_generation,
            expected_rendered
        );

        resume_tx.send(()).expect("resume stale Deps");
        assert!(
            stale_deps.join().expect("join stale Deps").is_none(),
            "stale Deps must abort without regressing rendered_generation or overwriting cache"
        );
        {
            let guard = cache_ext.inner.lock();
            assert_eq!(guard.rendered_generation, expected_rendered);
            assert!(
                guard
                    .rendered_cache
                    .values()
                    .any(|out| out.contains("c.ts") && !out.contains("b.ts"))
            );
        }

        let hit = try_execute_dep_graph_cached(
            &make_dep_opts(&canon, "a.ts", DepDirection::Deps),
            analyzer.as_ref(),
            engine.as_ref(),
        )
        .expect("subsequent Deps call should hit gen-2 rendered_cache");
        assert_eq!(hit.structured_content, fresh_deps.structured_content);
        assert!(
            hit.text.contains("c.ts") && !hit.text.contains("b.ts"),
            "{}",
            hit.text
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cached_dep_graph_handles_explicit_hidden_and_empty_directories() {
        let root = std::env::temp_dir().join(format!(
            "agy-depgraph-hidden-dir-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join(".hidden")).unwrap();
        fs::create_dir_all(root.join("empty_sub")).unwrap();
        fs::write(root.join("src/index.ts"), "export const ok = true;\n").unwrap();
        fs::write(root.join(".hidden/mod_a.ts"), "import './mod_b';\n").unwrap();
        fs::write(root.join(".hidden/mod_b.ts"), "export const b = 1;\n").unwrap();
        fs::write(root.join("empty_sub/notes.txt"), "not a source file\n").unwrap();

        let canon = canonicalize_best_effort(&root);
        let engine = WorkspaceEngine::new_default();
        let analyzer = DummyImportAnalyzer;

        let warm = try_execute_dep_graph_cached(
            &make_dep_opts(&canon, "src/index.ts", DepDirection::Both),
            &analyzer,
            &engine,
        )
        .expect("cataloged file should be served from cache");
        assert!(!warm.is_error);

        // Tracked normal directory must stay on the cached path (not trigger disk fallback).
        let tracked_dir = try_execute_dep_graph_cached(
            &make_dep_opts(&canon, "src", DepDirection::Both),
            &analyzer,
            &engine,
        )
        .expect("tracked normal directory should be served from cache");
        assert!(!tracked_dir.is_error && tracked_dir.text.contains("src/index.ts"));

        // Hidden directory with a single source file (non-truncated dir_walk) must still fall back.
        fs::create_dir_all(root.join(".single_hidden")).unwrap();
        fs::write(
            root.join(".single_hidden/only.ts"),
            "export const one = 1;\n",
        )
        .unwrap();
        assert!(
            try_execute_dep_graph_cached(
                &make_dep_opts(&canon, ".single_hidden", DepDirection::Both),
                &analyzer,
                &engine,
            )
            .is_none(),
            "single-file hidden directory must fall back to sync disk walk even without truncation"
        );

        // Explicit hidden directory must not falsely report "No supported source files found";
        // returning None triggers `execute_dep_graph_sync` fallback matching uncached behavior.
        let hidden_opts = make_dep_opts(&canon, ".hidden", DepDirection::Both);
        assert!(
            try_execute_dep_graph_cached(&hidden_opts, &analyzer, &engine).is_none(),
            "explicit hidden directory containing source files must fall back to sync disk walk"
        );
        let fallback_out = super::super::execute_dep_graph_sync(hidden_opts, Arc::new(analyzer));
        assert!(
            !fallback_out.is_error
                && fallback_out.text.contains(".hidden/mod_a.ts")
                && fallback_out.text.contains(".hidden/mod_b.ts"),
            "expected hidden directory dependency graph, got:\n{}",
            fallback_out.text
        );

        let empty_out = try_execute_dep_graph_cached(
            &make_dep_opts(&canon, "empty_sub", DepDirection::Both),
            &DummyImportAnalyzer,
            &engine,
        )
        .expect("empty/non-AST directory should return fast ok message");
        assert!(
            empty_out
                .text
                .contains("No supported source files found under the provided path(s)."),
            "{}",
            empty_out.text
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn is_stale_writeback_checks_every_generation_boundary() {
        let st = DepGraphCacheState {
            catalog_generation: 10,
            manifest_generation: 20,
            synced_content_generation: 30,
            resolver_epoch: 7,
            rendered_generation: 35,
            ..DepGraphCacheState::default()
        };

        assert!(!st.is_stale_writeback(10, 20, 35, 7));
        assert!(!st.is_stale_writeback(10, 20, 40, 7));

        // Each independent generation or resolver_epoch check triggers staleness on mismatch.
        assert!(st.is_stale_writeback(9, 20, 40, 7));
        assert!(st.is_stale_writeback(11, 20, 40, 7));
        assert!(st.is_stale_writeback(10, 19, 40, 7));
        assert!(st.is_stale_writeback(10, 21, 40, 7));
        assert!(st.is_stale_writeback(10, 20, 34, 7));
        assert!(st.is_stale_writeback(10, 20, 40, 6));
        assert!(st.is_stale_writeback(10, 20, 40, 8));

        let synced_higher = DepGraphCacheState {
            catalog_generation: 10,
            manifest_generation: 20,
            synced_content_generation: 31,
            resolver_epoch: 7,
            rendered_generation: 25,
            ..DepGraphCacheState::default()
        };
        assert!(!synced_higher.is_stale_writeback(10, 20, 31, 7));
        assert!(synced_higher.is_stale_writeback(10, 20, 30, 7));
    }

    #[test]
    fn prepare_render_generation_and_store_rendered_cover_all_guards() {
        let mut st = DepGraphCacheState {
            catalog_generation: 2,
            manifest_generation: 3,
            synced_content_generation: 5,
            resolver_epoch: 4,
            rendered_generation: 4,
            ..DepGraphCacheState::default()
        };
        st.rendered_cache.insert("k".into(), "old".into());

        // `synced_content_generation > content_gen` rejects without wiping cache or bumping gen.
        assert!(!st.prepare_render_generation(4));
        assert_eq!(st.rendered_generation, 4);
        assert_eq!(st.rendered_cache.get("k").map(String::as_str), Some("old"));

        // Advancing past both generations clears stale rendered_cache and updates rendered_generation.
        assert!(st.prepare_render_generation(5));
        assert_eq!(st.rendered_generation, 5);
        assert!(st.rendered_cache.is_empty());

        // Same generation and resolver_epoch succeeds and preserves existing rendered_cache entries.
        st.store_rendered("k".into(), "gen5".into(), 5, 2, 3, 4);
        assert_eq!(st.rendered_cache.get("k").map(String::as_str), Some("gen5"));
        assert!(st.prepare_render_generation(5));
        assert_eq!(st.rendered_cache.get("k").map(String::as_str), Some("gen5"));

        // Mismatched generation or resolver_epoch fields in `store_rendered` must drop stale outputs.
        st.store_rendered("bad_cat".into(), "x".into(), 5, 1, 3, 4);
        st.store_rendered("bad_man".into(), "x".into(), 5, 2, 4, 4);
        st.store_rendered("bad_gen".into(), "x".into(), 6, 2, 3, 4);
        st.store_rendered("bad_epoch".into(), "x".into(), 5, 2, 3, 3);
        assert_eq!(st.rendered_cache.len(), 1);

        // `rendered_generation > content_gen` rejects cleanly.
        assert!(!st.prepare_render_generation(4));
        assert_eq!(st.rendered_generation, 5);

        // Filling up to MAX_RENDERED_GRAPH_CACHE keeps entries; exceeding clears before inserting.
        for i in 0..(MAX_RENDERED_GRAPH_CACHE - 1) {
            st.store_rendered(format!("fill_{i}"), format!("v_{i}"), 5, 2, 3, 4);
        }
        assert_eq!(st.rendered_cache.len(), MAX_RENDERED_GRAPH_CACHE);
        st.store_rendered("overflow".into(), "v_over".into(), 5, 2, 3, 4);
        assert_eq!(st.rendered_cache.len(), 1);
    }

    #[test]
    fn cached_resolver_if_fresh_checks_both_catalog_and_manifest_generations() {
        let (root, canon) = make_staged_fixture("resolver-fresh-gens");
        let engine = WorkspaceEngine::new_default();
        let analyzer = DummyImportAnalyzer;
        let out = try_execute_dep_graph_cached(
            &make_dep_opts(&canon, "a.ts", DepDirection::Deps),
            &analyzer,
            &engine,
        )
        .expect("cached dep graph");
        assert!(!out.is_error, "{}", out.text);

        let repo = engine.get_or_create_repo(&canon);
        let state = repo.read_state();
        let (cat, man) = (state.catalog_generation, state.manifest_generation);
        drop(state);

        let cache_ext = repo.dep_graph_extension(CachedRepoDepGraph::new);
        assert!(cache_ext.cached_resolver_if_fresh(cat, man).is_some());
        assert!(cache_ext.cached_resolver_if_fresh(cat + 1, man).is_none());
        assert!(cache_ext.cached_resolver_if_fresh(cat, man + 1).is_none());

        // A manifest can appear before the watcher advances either generation.
        fs::write(canon.join("tsconfig.json"), "{}").unwrap();
        assert!(cache_ext.cached_resolver_if_fresh(cat, man).is_none());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn remove_file_edges_and_apply_recomputed_edges_maintain_all_edge_maps() {
        let mut st = DepGraphCacheState::default();
        let entry_a = CachedFileEntry {
            fingerprint: FileFingerprint {
                len: 10,
                mtime_ns: 1,
            },
            stamp: FileChangeStamp::default(),
            stamp_stable_at_read: false,
            catalog_version: 1,
            imports: Arc::from([]),
            edges: Arc::new(ResolvedFileEdges {
                locals: BTreeSet::from(["b.ts".to_string()]),
                cycle_locals: BTreeSet::from(["b.ts".to_string()]),
                externals: BTreeSet::from(["pkg-a".to_string()]),
            }),
        };
        let entry_c = CachedFileEntry {
            fingerprint: FileFingerprint {
                len: 12,
                mtime_ns: 2,
            },
            stamp: FileChangeStamp::default(),
            stamp_stable_at_read: false,
            catalog_version: 1,
            imports: Arc::from([]),
            edges: Arc::new(ResolvedFileEdges {
                locals: BTreeSet::from(["b.ts".to_string()]),
                cycle_locals: BTreeSet::new(),
                externals: BTreeSet::new(),
            }),
        };
        st.insert_file_edges("a.ts".to_string(), entry_a);
        st.insert_file_edges("c.ts".to_string(), entry_c);
        assert_eq!(
            st.graph.reverse_edges.get("b.ts").map(|s| s.len()),
            Some(2),
            "both a.ts and c.ts should appear in b.ts reverse_edges"
        );

        // Unchanged recomputation is a clean no-op.
        st.apply_recomputed_edges(
            "a.ts",
            ResolvedFileEdges {
                locals: BTreeSet::from(["b.ts".to_string()]),
                cycle_locals: BTreeSet::from(["b.ts".to_string()]),
                externals: BTreeSet::from(["pkg-a".to_string()]),
            },
        );
        assert!(st.graph.forward_edges.contains_key("a.ts"));

        // Clearing edges via `apply_recomputed_edges` removes empty map entries & prunes reverse_edges.
        st.apply_recomputed_edges("a.ts", ResolvedFileEdges::default());
        assert!(!st.graph.forward_edges.contains_key("a.ts"));
        assert!(!st.render_edges.cycle_forward_edges.contains_key("a.ts"));
        assert!(!st.render_edges.external_edges.contains_key("a.ts"));
        assert_eq!(
            st.graph.reverse_edges.get("b.ts"),
            Some(&BTreeSet::from(["c.ts".to_string()]))
        );

        // Removing the remaining importer deletes the empty `reverse_edges["b.ts"]` bucket too.
        st.remove_file_edges("c.ts");
        assert!(!st.files.contains_key("c.ts"));
        assert!(!st.graph.forward_edges.contains_key("c.ts"));
        assert!(!st.graph.reverse_edges.contains_key("b.ts"));
    }

    #[test]
    fn concurrent_same_generation_resolver_rebuild_rejects_stale_writeback() {
        let parent = crate::tests::TempDirGuard::new("dep-same-gen-resolver-race");
        parent.write("repo/tsconfig.json", r#"{"extends":"../base.json"}"#);
        parent.write("repo/app.ts", "import '@app/target';\n");
        parent.write("repo/v1/target.ts", "export const v = 1;\n");
        parent.write("repo/v2/target.ts", "export const v = 2;\n");
        let base_cfg = parent.path().join("base.json");
        let write_base = |dir: &str| {
            fs::write(
                &base_cfg,
                format!(
                    r#"{{"compilerOptions":{{"baseUrl":".","paths":{{"@app/*":["{dir}/*"]}}}}}}"#
                ),
            )
            .expect("write external base config");
        };
        write_base("v1");
        let before_mtime = fs::metadata(&base_cfg).unwrap().modified().unwrap();

        let canon_repo = canonicalize_best_effort(&parent.path().join("repo"));
        let engine = Arc::new(WorkspaceEngine::new_default());
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        let analyzer = Arc::new(StagedImportAnalyzer::new(
            "@app/target",
            entered_tx,
            resume_rx,
        ));

        let stale_thread = {
            let (root, engine, analyzer) = (
                canon_repo.clone(),
                Arc::clone(&engine),
                Arc::clone(&analyzer),
            );
            std::thread::spawn(move || {
                try_execute_dep_graph_cached(
                    &make_dep_opts(&root, "app.ts", DepDirection::Deps),
                    analyzer.as_ref(),
                    engine.as_ref(),
                )
            })
        };
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("stale thread should pause during extraction under resolver v1");

        let repo = engine.get_or_create_repo(&canon_repo);
        let cache_ext = repo.dep_graph_extension(CachedRepoDepGraph::new);
        let (cat_before, man_before, cont_before) = {
            let st = repo.read_state();
            (
                st.catalog_generation,
                st.manifest_generation,
                st.content_generation,
            )
        };
        let epoch_before = cache_ext.inner.lock().resolver_epoch;

        // Same-size, same-mtime edit to an external extended config keeps repo generations fixed.
        write_base("v2");
        fs::File::options()
            .write(true)
            .open(&base_cfg)
            .unwrap()
            .set_modified(before_mtime)
            .unwrap();

        let fresh = try_execute_dep_graph_cached(
            &make_dep_opts(&canon_repo, "app.ts", DepDirection::Deps),
            analyzer.as_ref(),
            engine.as_ref(),
        )
        .expect("fresh thread should rebuild resolver and resolve v2");
        assert!(
            !fresh.is_error
                && fresh.text.contains("v2/target.ts")
                && !fresh.text.contains("v1/target.ts"),
            "{}",
            fresh.text
        );

        {
            let st = repo.read_state();
            assert_eq!(st.catalog_generation, cat_before);
            assert_eq!(st.manifest_generation, man_before);
            assert_eq!(st.content_generation, cont_before);
        }
        let epoch_after = cache_ext.inner.lock().resolver_epoch;
        assert!(
            epoch_after > epoch_before,
            "resolver_epoch should advance on same-generation external config rebuild"
        );

        resume_tx.send(()).expect("resume stale thread");
        assert!(
            stale_thread.join().expect("join stale thread").is_none(),
            "stale thread must abort writeback after resolver_epoch advanced"
        );

        let st = cache_ext.inner.lock();
        assert_eq!(st.resolver_epoch, epoch_after);
        assert!(
            st.graph
                .forward_edges
                .get("app.ts")
                .is_some_and(
                    |edges| edges.contains("v2/target.ts") && !edges.contains("v1/target.ts")
                ),
            "stale writeback must not poison forward_edges: {:?}",
            st.graph.forward_edges
        );
        assert!(
            st.rendered_cache
                .values()
                .all(|rendered| !rendered.contains("v1/target.ts")),
            "stale writeback must not poison rendered_cache"
        );
    }

    #[test]
    fn pruned_file_reappearing_on_disk_invalidates_deps_resolver() {
        let (root, canon) = make_staged_fixture("dep-pruned-resurrect-deps");
        let engine = WorkspaceEngine::new_default();
        let analyzer = DummyImportAnalyzer;

        let initial = try_execute_dep_graph_cached(
            &make_dep_opts(&canon, "a.ts", DepDirection::Both),
            &analyzer,
            &engine,
        )
        .expect("initial Both");
        assert!(initial.text.contains("b.ts"), "{}", initial.text);

        // Simulate Step 3 having pruned a transiently missing `b.ts` from `resolver` while
        // `RepoState` generations remained unchanged, then `b.ts` reappearing on disk.
        let repo = engine.get_or_create_repo(&canon);
        let cache_ext = repo.dep_graph_extension(CachedRepoDepGraph::new);
        {
            let mut st = cache_ext.inner.lock();
            let mut known = st.resolver.as_ref().unwrap().known_files().clone();
            known.remove("b.ts");
            let pruned = Arc::new(
                st.resolver
                    .as_ref()
                    .unwrap()
                    .with_updated_known_files(known),
            );
            st.resolver = Some(pruned);
            st.resolver_epoch = st.resolver_epoch.wrapping_add(1);
            st.resolver_pruned_files.insert("b.ts".to_string());
            st.apply_recomputed_edges("a.ts", ResolvedFileEdges::default());
            st.rendered_cache.clear();
        }

        let recovered = try_execute_dep_graph_cached(
            &make_dep_opts(&canon, "a.ts", DepDirection::Deps),
            &analyzer,
            &engine,
        )
        .expect("Deps after b.ts reappeared");
        assert!(
            recovered.text.contains("b.ts"),
            "Deps must rebuild resolver when transiently pruned file reappears:\n{}",
            recovered.text
        );
        assert!(
            cache_ext.inner.lock().resolver_pruned_files.is_empty(),
            "rebuilt resolver should clear resolver_pruned_files"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn structured_cache_queries_return_graph_values_without_tool_output_sentinels() {
        let (root, canon) = make_staged_fixture("structured-query-result");
        let engine = WorkspaceEngine::new_default();
        let analyzer = DummyImportAnalyzer;

        let snapshot_opts = DepGraphOpts {
            root: canon.clone(),
            input_cwd: canon.clone(),
            raw_paths: Vec::new(),
            direction: DepDirection::Both,
            depth: 1,
            detect_cycles: false,
            include_external: false,
            exclude_tests: false,
            max_chars: None,
            max_bytes: None,
            deadline: Instant::now() + Duration::from_secs(10),
        };
        let snapshot = execute_cached(
            &snapshot_opts,
            &analyzer,
            &engine,
            CachedGraphQuery::FullSnapshot,
        )
        .expect("full snapshot query should be served from cache");
        let CachedGraphResult::FullSnapshot(snapshot) = snapshot else {
            panic!("full snapshot query returned a rendered result");
        };
        assert!(
            snapshot
                .forward_edges
                .get("a.ts")
                .is_some_and(|edges| edges.contains("b.ts")),
            "snapshot should expose structured forward edges: {:?}",
            snapshot.forward_edges
        );

        let reverse_opts = make_dep_opts(&canon, "b.ts", DepDirection::Rdeps);
        let reverse = execute_cached(
            &reverse_opts,
            &analyzer,
            &engine,
            CachedGraphQuery::Reverse {
                direct_tests: false,
            },
        )
        .expect("reverse query should be served from cache");
        let CachedGraphResult::Reverse(reverse) = reverse else {
            panic!("reverse query returned a rendered result");
        };
        assert_eq!(reverse.distances.get("a.ts"), Some(&1));

        let _ = fs::remove_dir_all(&root);
    }
}
