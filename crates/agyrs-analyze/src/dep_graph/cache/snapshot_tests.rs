//! Exercise the production cache sinks at the point where the graph lock is released.

use super::tests::{DummyImportAnalyzer, make_dep_opts};
use super::{CachedRepoDepGraph, DepDirection, ResolvedFileEdges, try_execute_dep_graph_cached};
use crate::dep_graph::{FullDepGraphSnapshot, load_full_dep_graph, reverse_dependents};
use crate::tests::TempDirGuard;
use agyrs_core::paths::canonicalize_best_effort;
use agyrs_core::workspace::WorkspaceEngine;
use std::cell::Cell;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

thread_local! {
    pub(super) static TEST_FILTER_SCANS: Cell<usize> = const { Cell::new(0) };
    pub(super) static AFTER_RESOLVER_BUILD: Cell<Option<Box<dyn FnOnce()>>> = const { Cell::new(None) };
    pub(super) static BEFORE_RESOLVER_PUBLISH: Cell<Option<Box<dyn FnOnce()>>> = const { Cell::new(None) };
    static AFTER_SNAPSHOT: Cell<Option<Box<dyn FnOnce()>>> = const { Cell::new(None) };
}

pub(super) fn after_snapshot() {
    if let Some(hook) = AFTER_SNAPSHOT.take() {
        hook();
    }
}

fn load(root: &Path, engine: &WorkspaceEngine) -> Arc<FullDepGraphSnapshot> {
    load_full_dep_graph(
        root,
        &DummyImportAnalyzer,
        Some(engine),
        Instant::now() + Duration::from_secs(10),
    )
}

#[test]
fn full_snapshot_is_shared_until_lazy_edges_or_file_membership_change() {
    let ws = TempDirGuard::new("dep-graph-published");
    ws.write("z.ts", "import './b';\n");
    ws.write("b.ts", "export const b = 1;\n");
    ws.write("a.ts", "export const a = 2;\n");
    let root = canonicalize_best_effort(ws.path());
    let engine = WorkspaceEngine::new_default();
    let first = load(&root, &engine);
    assert!(Arc::ptr_eq(&first, &load(&root, &engine)));
    assert_eq!(first.all_files, ["a.ts", "b.ts", "z.ts"]);
    assert_eq!(first.scanned_files, 3);
    assert!(!first.scan_truncated);

    ws.write("z.ts", "import './a';\n// changed\n");
    engine.invalidate_paths(&[root.join("z.ts")]);
    let deps = make_dep_opts(&root, "z.ts", DepDirection::Deps);
    let out = try_execute_dep_graph_cached(&deps, &DummyImportAnalyzer, &engine).unwrap();
    assert!(
        out.text.contains("a.ts") && !out.text.contains("b.ts"),
        "{}",
        out.text
    );
    let second = load(&root, &engine);
    assert!(!Arc::ptr_eq(&first, &second));
    assert!(first.forward_edges["z.ts"].contains("b.ts"));
    assert!(first.reverse_edges["b.ts"].contains("z.ts"));
    assert!(second.forward_edges["z.ts"].contains("a.ts"));
    assert!(!second.reverse_edges.contains_key("b.ts"));
    assert!(Arc::ptr_eq(&second, &load(&root, &engine)));

    // Equal file counts must not hide a stale sorted file list.
    std::fs::rename(root.join("b.ts"), root.join("c.ts")).unwrap();
    engine.invalidate_paths(&[root.join("b.ts"), root.join("c.ts")]);
    let third = load(&root, &engine);
    assert_eq!(third.all_files, ["a.ts", "c.ts", "z.ts"]);
    assert_eq!(second.all_files, ["a.ts", "b.ts", "z.ts"]);
    assert!(Arc::ptr_eq(&third, &load(&root, &engine)));
}

#[test]
fn detached_render_keeps_matching_auxiliary_edges_and_rejects_same_generation_writeback() {
    let ws = TempDirGuard::new("dep-graph-detached-render");
    ws.write("a.ts", "import './b';\nimport 'old-package';\n");
    ws.write("b.ts", "import './a';\n");
    ws.write("c.ts", "export const c = 1;\n");
    ws.write("a.test.ts", "import './a';\n");
    let root = canonicalize_best_effort(ws.path());
    let engine = WorkspaceEngine::new_default();
    let repo = engine.get_or_create_repo(&root);
    let cache = repo.dep_graph_extension(CachedRepoDepGraph::new);
    let mut opts = make_dep_opts(&root, "a.ts", DepDirection::Both);
    opts.include_external = true;
    opts.exclude_tests = true;

    // Emulate an intervening live edge replacement while all generations and
    // the resolver epoch stay fixed. The detached reader must retain its cycle.
    let writer = Arc::clone(&cache);
    AFTER_SNAPSHOT.set(Some(Box::new(move || {
        let mut state = writer
            .inner
            .try_lock()
            .expect("render must release the graph lock");
        state.apply_recomputed_edges(
            "a.ts",
            ResolvedFileEdges {
                locals: BTreeSet::from(["c.ts".into()]),
                cycle_locals: BTreeSet::from(["c.ts".into()]),
                externals: BTreeSet::from(["new-package".into()]),
            },
        );
    })));
    let old = try_execute_dep_graph_cached(&opts, &DummyImportAnalyzer, &engine).unwrap();
    assert!(AFTER_SNAPSHOT.take().is_none());
    assert!(
        old.text.contains("Cycles: 1") && old.text.contains("old-package"),
        "{}",
        old.text
    );
    assert!(!old.text.contains("a.test.ts") && !old.text.contains("new-package"));
    assert!(
        cache.inner.lock().rendered_cache.is_empty(),
        "a late render repopulated the cache"
    );

    let new = try_execute_dep_graph_cached(&opts, &DummyImportAnalyzer, &engine).unwrap();
    assert!(
        new.text.contains("Cycles: 0") && new.text.contains("new-package"),
        "{}",
        new.text
    );
    assert!(new.text.contains("c.ts") && !new.text.contains("old-package"));
    assert_eq!(cache.inner.lock().rendered_cache.len(), 1);
    assert_eq!(
        new,
        try_execute_dep_graph_cached(&opts, &DummyImportAnalyzer, &engine).unwrap()
    );
}

#[test]
fn ambiguous_graph_entry_rechecks_imports_even_with_identical_metadata() {
    use agyrs_core::AstAnalyzer;

    let ws = TempDirGuard::new("dep-graph-same-tick");
    ws.write("a.ts", "import './b';\n");
    ws.write("b.ts", "export const b = 1;\n");
    ws.write("c.ts", "export const c = 1;\n");
    let root = canonicalize_best_effort(ws.path());
    let engine = WorkspaceEngine::new_default();
    let repo = engine.get_or_create_repo(&root);
    let cache = repo.dep_graph_extension(CachedRepoDepGraph::new);
    assert!(load(&root, &engine).forward_edges["a.ts"].contains("b.ts"));

    // Simulate an earlier, equal-size revision within this clock tick,
    // including its reverse edges. Keep both clocks and generation unchanged.
    for direction in [DepDirection::Deps, DepDirection::Both] {
        {
            let mut state = cache.inner.lock();
            let file = state.files.get_mut("a.ts").unwrap();
            file.stamp_stable_at_read = false;
            file.imports = DummyImportAnalyzer
                .extract_imports(Path::new("a.ts"), "import './c';\n")
                .into();
            state.apply_recomputed_edges(
                "a.ts",
                ResolvedFileEdges {
                    locals: BTreeSet::from(["c.ts".into()]),
                    ..Default::default()
                },
            );
        }
        let opts = make_dep_opts(&root, "a.ts", direction);
        let out = try_execute_dep_graph_cached(&opts, &DummyImportAnalyzer, &engine).unwrap();
        assert!(
            out.text.contains("b.ts") && !out.text.contains("c.ts"),
            "{}",
            out.text
        );
        let graph = &cache.inner.lock().graph;
        assert!(graph.reverse_edges["b.ts"].contains("a.ts"));
        assert!(!graph.reverse_edges.contains_key("c.ts"));
    }
}

#[test]
fn warm_direct_checks_skip_non_test_sources_until_they_change() {
    let ws = TempDirGuard::new("dep-graph-test-filter");
    ws.write("Cargo.toml", "[package]\nname='demo'\nversion='0.1.0'\n");
    ws.write("src/lib.rs", "pub mod leaf;\n");
    ws.write("src/leaf.rs", "pub fn work() {}\n");
    ws.write("src/main.rs", "fn main() {}\n");
    let engine = WorkspaceEngine::new_default();
    let repo = engine.get_or_create_repo(ws.path());
    repo.sync_if_needed(true);
    let checks = || {
        crate::affected_tests::tier_one_checks(
            ws.path(),
            "src/leaf.rs".into(),
            &agyrs_outline::TreeSitterAstAnalyzer,
            Some(&engine),
            Instant::now() + Duration::from_secs(10),
        )
    };
    assert_eq!(checks(), ["cargo test -p demo --lib"]);
    assert_eq!(TEST_FILTER_SCANS.take(), 3);
    assert_eq!(checks(), ["cargo test -p demo --lib"]);
    assert_eq!(TEST_FILTER_SCANS.take(), 0);
    ws.write(
        "src/main.rs",
        "use demo::leaf::work;\n#[test] fn runs() { work(); }\nfn main() {}\n",
    );
    assert_eq!(checks(), ["cargo test -p demo"]);
    assert_eq!(TEST_FILTER_SCANS.take(), 1);
}

#[test]
fn reverse_bfs_uses_the_captured_graph_while_a_new_generation_is_published() {
    let ws = TempDirGuard::new("dep-graph-detached-reverse");
    ws.write("a.ts", "import './b';\n");
    ws.write("b.ts", "export const b = 1;\n");
    ws.write("c.ts", "import './a';\n");
    let root = canonicalize_best_effort(ws.path());
    let engine = Arc::new(WorkspaceEngine::new_default());
    let cache = engine
        .get_or_create_repo(&root)
        .dep_graph_extension(CachedRepoDepGraph::new);
    let writer = Arc::clone(&engine);
    let writer_root = root.clone();
    AFTER_SNAPSHOT.set(Some(Box::new(move || {
        assert!(
            cache.inner.try_lock().is_some(),
            "reverse BFS must release the graph lock"
        );
        let changed = writer_root.join("a.ts");
        std::fs::write(&changed, "export const a = 1;\n").unwrap();
        writer.invalidate_paths(&[changed]);
        let current = load(&writer_root, &writer);
        assert!(!current.reverse_edges.contains_key("b.ts"));
    })));
    let repo = engine.get_or_create_repo(&root);
    let reverse = || {
        repo.sync_if_needed(false);
        reverse_dependents(
            &root,
            &["b.ts".into()],
            &DummyImportAnalyzer,
            Some((&engine, &repo)),
            Instant::now() + Duration::from_secs(10),
            false,
        )
    };
    let old = reverse();
    assert!(AFTER_SNAPSHOT.take().is_none());
    assert!(!old.scan_truncated);
    assert_eq!(old.distances["a.ts"], 1);
    assert_eq!(old.distances["c.ts"], 2);
    let current = reverse();
    assert!(!current.scan_truncated);
    assert_eq!(current.distances.len(), 1);
    assert_eq!(current.distances["b.ts"], 0);
}

#[test]
fn full_snapshot_tracks_scan_limits_and_recovers_without_caching_partial_render() {
    let ws = TempDirGuard::new("dep-graph-snapshot-cap");
    ws.write("a.ts", "import './b';\n");
    ws.write_bytes(
        "b.ts",
        &vec![b' '; super::MAX_SOURCE_FILE_BYTES as usize + 1],
    );
    let root = canonicalize_best_effort(ws.path());
    let engine = WorkspaceEngine::new_default();
    let opts = make_dep_opts(&root, "a.ts", DepDirection::Both);
    let cache = engine
        .get_or_create_repo(&root)
        .dep_graph_extension(CachedRepoDepGraph::new);
    let capped = load(&root, &engine);
    assert!(capped.scan_truncated);
    assert_eq!(capped.scanned_files, 2);
    let partial = try_execute_dep_graph_cached(&opts, &DummyImportAnalyzer, &engine).unwrap();
    assert_eq!(partial.structured_content.unwrap()["scan_complete"], false);
    assert!(cache.inner.lock().rendered_cache.is_empty());

    ws.write("b.ts", "export const b = 1;\n");
    engine.invalidate_paths(&[root.join("b.ts")]);
    let current = load(&root, &engine);
    assert!(!current.scan_truncated);
    assert!(capped.scan_truncated);
    assert_eq!(current.all_files, capped.all_files);
    let complete = try_execute_dep_graph_cached(&opts, &DummyImportAnalyzer, &engine).unwrap();
    assert_eq!(complete.structured_content.unwrap()["complete"], true);
    assert_eq!(cache.inner.lock().rendered_cache.len(), 1);
}

#[test]
fn concurrent_cold_fills_merge_only_compatible_entries_and_reject_delete_reinsert() {
    use crate::dep_graph::cache_state::{
        CachedFileEntry, DepGraphCacheState, ExtractedOutcome, GenerationSnapshot,
    };
    use agyrs_core::workspace::FileFingerprint;

    let entry = |len| CachedFileEntry {
        fingerprint: FileFingerprint { len, mtime_ns: 1 },
        stamp: Default::default(),
        stamp_stable_at_read: false,
        catalog_version: 1,
        imports: Arc::from([]),
        edges: Arc::default(),
    };
    let batch = |rel: &str, len| [(rel.to_string(), ExtractedOutcome::Entry(entry(len)))];
    let mut state = DepGraphCacheState::default();
    let generations = GenerationSnapshot {
        catalog: 0,
        manifest: 0,
        content: 0,
    };
    let before = state.version(generations);
    state.insert_file_edges("a.ts".into(), entry(10));
    assert!(state.accepts_batch(before, &batch("a.ts", 10)));
    assert!(state.accepts_batch(before, &batch("b.ts", 20)));
    assert!(!state.accepts_batch(before, &batch("a.ts", 9)));
    let populated = state.version(generations);
    state.remove_file_edges("a.ts");
    state.insert_file_edges("a.ts".into(), entry(10));
    assert!(!state.accepts_batch(populated, &batch("a.ts", 10)));
}

#[test]
fn ignored_workspace_manifest_changes_refresh_both_graph_directions() {
    let ws = TempDirGuard::new("dep-graph-ignored-package");
    std::fs::create_dir(ws.path().join(".git")).unwrap();
    let manifest = "packages/ui/package.json";
    ws.write(".gitignore", "packages/ui/package.json\n");
    ws.write("package.json", r#"{"workspaces":["packages/*"]}"#);
    ws.write("app.ts", "import '@app/ui';\n");
    let root = canonicalize_best_effort(ws.path());
    let engine = WorkspaceEngine::new_default();
    let repo = engine.get_or_create_repo(&root);
    assert!(
        !load(&root, &engine)
            .reverse_edges
            .contains_key("packages/ui/v1.ts")
    );
    let v1 = r#"{"name":"@app/ui","main":"v1.ts"}"#;
    ws.write(manifest, v1);
    ws.write("packages/ui/v1.ts", "export const x = 1;\n");
    ws.write("packages/ui/v2.ts", "export const x = 2;\n");
    engine.invalidate_paths(&[
        root.join("packages/ui/v1.ts"),
        root.join("packages/ui/v2.ts"),
    ]);
    let first = load(&root, &engine);
    assert!(!repo.read_state().path_to_idx.contains_key(manifest));
    assert!(first.forward_edges["app.ts"].contains("packages/ui/v1.ts"));
    assert!(Arc::ptr_eq(&first, &load(&root, &engine)));

    ws.write(manifest, r#"{"name":"@app/ui","main":"v2.ts"}"#);
    let changed = load(&root, &engine);
    assert!(changed.forward_edges["app.ts"].contains("packages/ui/v2.ts"));
    assert!(changed.reverse_edges["packages/ui/v2.ts"].contains("app.ts"));
    assert!(!changed.reverse_edges.contains_key("packages/ui/v1.ts"));
    assert!(Arc::ptr_eq(&changed, &load(&root, &engine)));

    std::fs::remove_file(root.join(manifest)).unwrap();
    assert!(
        !load(&root, &engine)
            .reverse_edges
            .contains_key("packages/ui/v2.ts")
    );
    ws.write(manifest, v1);
    assert_eq!(load(&root, &engine).forward_edges, first.forward_edges);
}

#[test]
fn ignored_manifest_reappears_after_missing_probe_budget_is_exhausted() {
    let ws = TempDirGuard::new("dep-graph-ignored-package-limit");
    std::fs::create_dir(ws.path().join(".git")).unwrap();
    let manifest = "packages/ui/package.json";
    ws.write(".gitignore", "packages/ui/package.json\n");
    let mut patterns: Vec<_> = (0..512).map(|i| format!("packages/{i}")).collect();
    patterns.push("packages/ui".to_string());
    ws.write(
        "package.json",
        &serde_json::json!({"workspaces":patterns}).to_string(),
    );
    ws.write("app.ts", "import '@app/ui';\n");
    ws.write("packages/ui/index.ts", "export const x = 1;\n");
    let root = canonicalize_best_effort(ws.path());
    let engine = WorkspaceEngine::new_default();
    let package = r#"{"name":"@app/ui"}"#;
    let linked = || {
        load(&root, &engine)
            .reverse_edges
            .contains_key("packages/ui/index.ts")
    };
    ws.write(manifest, package);
    assert!(linked());
    std::fs::remove_file(root.join(manifest)).unwrap();
    assert!(!linked());
    ws.write(manifest, package);
    assert!(linked());
}

fn write_base(ws: &TempDirGuard, dir: &str) {
    let config = serde_json::json!({
        "compilerOptions": {"baseUrl": ".", "paths": {"@app/*": [format!("{dir}/*")]}}
    });
    ws.write("base.json", &config.to_string());
}

fn external_config_workspace() -> TempDirGuard {
    let ws = TempDirGuard::new("dep-graph-snapshot-extends");
    ws.write("repo/tsconfig.json", r#"{"extends":"../base.json"}"#);
    ws.write("repo/app.ts", "import '@app/target';\n");
    ws.write("repo/v1/target.ts", "export const value = 1;\n");
    ws.write("repo/new/target.ts", "export const value = 2;\n");
    write_base(&ws, "v1");
    ws
}

#[test]
fn full_snapshot_republishes_after_external_config_change_without_repo_generation_change() {
    let ws = external_config_workspace();
    let root = canonicalize_best_effort(&ws.path().join("repo"));
    let engine = WorkspaceEngine::new_default();
    let repo = engine.get_or_create_repo(&root);
    let before = load(&root, &engine);
    let generations = || {
        let state = repo.read_state();
        (
            state.catalog_generation,
            state.manifest_generation,
            state.content_generation,
        )
    };
    let first = generations();
    write_base(&ws, "new");
    let after = load(&root, &engine);
    assert_eq!(generations(), first);
    assert!(!Arc::ptr_eq(&before, &after));
    assert!(before.forward_edges["app.ts"].contains("v1/target.ts"));
    assert!(after.forward_edges["app.ts"].contains("new/target.ts"));
    assert!(!after.reverse_edges.contains_key("v1/target.ts"));
    assert!(after.reverse_edges["new/target.ts"].contains("app.ts"));
    assert!(Arc::ptr_eq(&after, &load(&root, &engine)));
}

#[test]
fn cold_build_rechecks_external_config_before_publication() {
    let ws = Arc::new(external_config_workspace());
    let root = canonicalize_best_effort(&ws.path().join("repo"));
    let engine = WorkspaceEngine::new_default();
    let repo = engine.get_or_create_repo(&root);
    let cache = repo.dep_graph_extension(CachedRepoDepGraph::new);
    let writer = Arc::clone(&ws);
    AFTER_RESOLVER_BUILD.set(Some(Box::new(move || {
        assert!(cache.inner.try_lock().unwrap().resolver.is_none());
        write_base(&writer, "new");
    })));
    let opts = make_dep_opts(&root, "app.ts", DepDirection::Both);
    let result = try_execute_dep_graph_cached(&opts, &DummyImportAnalyzer, &engine).unwrap();
    assert!(result.text.contains("new/target.ts"), "{}", result.text);
    assert!(!result.text.contains("v1/target.ts"), "{}", result.text);
}

#[test]
fn cold_read_rechecks_the_winning_resolver_at_both_publication_races() {
    use std::sync::mpsc;

    let timeout = Duration::from_secs(10);
    for checkpoint in [&AFTER_RESOLVER_BUILD, &BEFORE_RESOLVER_PUBLISH] {
        let ws = external_config_workspace();
        let root = canonicalize_best_effort(&ws.path().join("repo"));
        let engine = WorkspaceEngine::new_default();
        let repo = engine.get_or_create_repo(&root);
        let cache = repo.dep_graph_extension(CachedRepoDepGraph::new);
        let (ready_tx, ready_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let (published_tx, published_rx) = mpsc::channel();

        std::thread::scope(|scope| {
            // A finishes probing v1 but has not yet taken the publication lock.
            let first = scope.spawn(|| {
                BEFORE_RESOLVER_PUBLISH.set(Some(Box::new(move || {
                    ready_tx.send(()).unwrap();
                    resume_rx.recv_timeout(timeout).unwrap();
                })));
                let graph = load(&root, &engine);
                published_tx.send(()).unwrap();
                graph
            });
            ready_rx.recv_timeout(timeout).unwrap();
            let generations = super::GenerationSnapshot::from_state(&repo.read_state());
            assert!(cache.inner.try_lock().unwrap().resolver.is_none());
            write_base(&ws, "new");

            // B builds from the new config. Let A publish before B either
            // snapshots imports or commits its re-resolved edges.
            checkpoint.set(Some(Box::new(move || {
                resume_tx.send(()).unwrap();
                published_rx.recv_timeout(timeout).unwrap();
            })));
            let current = load(&root, &engine);
            let old = first.join().unwrap();
            assert!(generations.matches_state(&repo.read_state()));
            assert!(old.forward_edges["app.ts"].contains("v1/target.ts"));
            assert_eq!(
                current.forward_edges["app.ts"],
                BTreeSet::from(["new/target.ts".to_string()])
            );
            assert!(!current.reverse_edges.contains_key("v1/target.ts"));
            assert!(current.reverse_edges["new/target.ts"].contains("app.ts"));
            assert!(Arc::ptr_eq(&current, &load(&root, &engine)));
        });
    }
}
