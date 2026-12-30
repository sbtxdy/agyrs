use super::*;
use crate::dep_graph::call_cache::ScanStats;
use crate::tests::TempDirGuard;
use agyrs_outline::TreeSitterAstAnalyzer;
use std::time::Duration;

fn run(ws: &TempDirGuard, engine: &WorkspaceEngine) -> (Graph, ScanStats) {
    let scan = Scan::prepare(
        &[ws.path().to_owned()],
        &TreeSitterAstAnalyzer,
        Some(engine),
        ScanOptions::default(),
        Instant::now() + Duration::from_secs(30),
        &|| false,
    )
    .unwrap();
    assert!(scan.inputs.indexed_bytes < FULL_TEXT_BUDGET);
    let stats = Arc::clone(&scan.inputs.contexts[0].cache.as_ref().unwrap().stats);
    let graph = scan.finish(None).unwrap();
    let stats = stats.lock().clone();
    (graph, stats)
}

#[test]
fn same_root_io_path_aliases_keep_module_calls_ambiguous() {
    let ws = TempDirGuard::new("trace-path-alias");
    for file in ["a.rs", "b.rs"] {
        ws.write(
            file,
            "mod inner { fn helper() {} fn local() { helper(); } }",
        );
    }
    let mut scan = Scan::prepare(
        &[ws.path().to_owned()],
        &TreeSitterAstAnalyzer,
        None,
        ScanOptions::default(),
        Instant::now() + Duration::from_secs(5),
        &|| false,
    )
    .unwrap();
    // Model a Windows long-path conversion collision without requiring
    // unpaired UTF-16 surrogates on the test filesystem.
    scan.graph.sources[1].path = scan.graph.sources[0].path.clone();
    let graph = scan.finish(None).unwrap();
    assert!(graph.reverse_issues.contains("ambiguous calls skipped"));
    assert!(graph.functions.iter().all(|f| f.outgoing.is_empty()));
}

#[test]
fn small_sources_with_dense_calls_stop_thrashing() {
    let ws = TempDirGuard::new("call-pressure");
    let calls = "missing_target();".repeat(9_300);
    for i in 0..12 {
        ws.write(&format!("f{i}.rs"), &format!("fn f{i}(){{{calls}}}"));
    }
    let engine = WorkspaceEngine::new_default();
    let rounds = [(); 3].map(|_| {
        let (graph, stats) = run(&ws, &engine);
        assert!(!graph.partial);
        assert_eq!(graph.functions.len(), 12);
        stats
    });
    assert!(rounds[0].full_bytes > 12 * 1024 * 1024);
    assert!(rounds[0].evicted > 0);
    assert_eq!(rounds[2].parses, 0);
    assert_eq!(rounds[2].restored, 1);
    assert_eq!(rounds[2].bound_hits, 12);
    assert_eq!(rounds[2].evicted, 0);
}

// Compare the complete graph in slot order, including facts hidden by the
// public output limit. Timings and deferred storage are intentionally private.
fn same_graph(actual: &Graph, expected: &Graph) {
    assert_eq!(actual.partial, expected.partial);
    assert_eq!(actual.missing_grammars, expected.missing_grammars);
    assert_eq!(actual.reverse_issues, expected.reverse_issues);
    assert_eq!(actual.sources.len(), expected.sources.len());
    for (a, b) in actual.sources.iter().zip(&expected.sources) {
        assert_eq!(a.id, b.id);
        assert_eq!(a.relative(), b.relative());
        assert_eq!(a.path, b.path);
        assert_eq!(a.root, b.root);
        assert_eq!(a.display, b.display);
        assert_eq!(a.revision, b.revision);
        assert_eq!(a.bindings, b.bindings);
        assert_eq!(a.forwarders, b.forwarders);
        assert_eq!(a.family, b.family);
    }
    assert_eq!(actual.functions.len(), expected.functions.len());
    for (a, b) in actual.functions.iter().zip(&expected.functions) {
        assert_eq!(a.file, b.file);
        assert_eq!(a.has_calls, b.has_calls);
        assert_eq!(
            serde_json::to_value(&a.definition).unwrap(),
            serde_json::to_value(&b.definition).unwrap()
        );
        assert_eq!(a.utf16_column0, b.utf16_column0);
        assert_eq!(a.incoming, b.incoming);
        assert_eq!(a.outgoing, b.outgoing);
        assert_eq!(a.issues, b.issues);
    }
}

fn cold(ws: &TempDirGuard) -> Graph {
    Graph::scan(
        &[ws.path().to_owned()],
        &TreeSitterAstAnalyzer,
        Instant::now() + Duration::from_secs(30),
        || false,
    )
    .unwrap()
}

fn oversized_file(ws: &TempDirGuard) {
    // One complete parse exceeds the LRU's per-file cap even without indexed
    // text. Neither the 2 MiB file limit nor the per-file call limit is hit.
    let calls = format!("{}();", "x".repeat(132)).repeat(15_000);
    ws.write("dense.rs", &format!("fn dense(){{{calls}}}"));
}

#[test]
fn compact_rust_edits_recheck_lookup_dependencies_and_shift_both_edge_ends() {
    use crate::trace::links::RELINKED;

    let ws = TempDirGuard::new("compact-rust-edits");
    oversized_file(&ws);
    ws.write("src/api.rs", "pub fn old() {}\npub fn stable() {}");
    ws.write(
        "src/lib.rs",
        "mod api;\nuse crate::api::old as alias;\nfn entry() { alias(); }",
    );
    ws.write("src/pending.rs", "fn pending() { missing(); }");
    ws.write("src/other.rs", "fn other() {}");
    ws.write(
        "src/z.rs",
        "use crate::api::stable;\nfn untouched() { stable(); local(); extra!(); }\nfn local() {}",
    );
    ws.write("zz.ts", "function a(){ b() } function b(){}");
    let engine = WorkspaceEngine::new_default();
    run(&ws, &engine);
    let (initial, _) = run(&ws, &engine);
    assert_eq!(run(&ws, &engine).1.restored, 1);
    let edges = |g: &Graph, name: &str| {
        g.functions
            .iter()
            .find(|f| f.definition.name == name)
            .unwrap()
            .outgoing
            .len()
    };
    assert_eq!(edges(&initial, "entry"), 1);
    assert_eq!(edges(&initial, "pending"), 0);
    assert_eq!(edges(&initial, "untouched"), 2);
    let edit = |file: &str, text: &str, relinked| {
        ws.write(file, text);
        engine.invalidate_paths(&[ws.path().join(file)]);
        RELINKED.set(0);
        let (graph, stats) = run(&ws, &engine);
        assert_eq!(RELINKED.get(), relinked);
        assert_eq!(stats.restored, 0);
        same_graph(&graph, &cold(&ws));
        let (warm, stats) = run(&ws, &engine);
        assert_eq!(stats.restored, 1);
        same_graph(&warm, &graph);
        graph
    };
    // Refresh this caller's keys and carry over the deferred alias in lib.rs.
    edit("src/pending.rs", "fn pending() { new_name(); }", 1);
    let renamed = edit("src/api.rs", "pub fn new_name() {}\npub fn stable() {}", 2);
    assert_eq!(edges(&renamed, "entry"), 0);
    assert_eq!(edges(&renamed, "pending"), 1);
    let ambiguous = edit("src/other.rs", "fn other() {}\nfn new_name() {}", 1);
    assert!(ambiguous.reverse_issues.contains("ambiguous calls skipped"));
    let unique = edit("src/other.rs", "fn other() {}", 1);
    assert_eq!(edges(&unique, "pending"), 1);
    // A same-named macro never consults the function index.
    edit(
        "src/api.rs",
        "pub fn new_name() {}\nfn extra() {}\npub fn stable() {}",
        0,
    );
    let restored = edit("src/api.rs", "pub fn old() {}\npub fn stable() {}", 2);
    assert_eq!(edges(&restored, "entry"), 1);
    assert_eq!(edges(&restored, "pending"), 0);
    // Removing the last declaration drops a source slot, forcing a rebuild.
    edit("src/other.rs", "// no declarations", 5);
}

#[test]
fn compact_hits_borrow_only_a_verified_parse_still_owned_by_a_scan() {
    use crate::dep_graph::call_cache::Observation;

    let ws = TempDirGuard::new("call-overlap");
    ws.write("app.rs", "fn entry() { run(); } fn run() {}");
    let engine = WorkspaceEngine::new_default();
    let scan = Scan::prepare(
        &[ws.path().to_owned()],
        &TreeSitterAstAnalyzer,
        Some(&engine),
        ScanOptions::default(),
        Instant::now() + Duration::from_secs(30),
        &|| false,
    )
    .unwrap();
    let cx = &scan.inputs.contexts[0];
    let cache = cx.cache.as_ref().unwrap();
    let Some(Loaded::Ready((file, _), version)) = scan.inputs.files[0].read(cx, false) else {
        panic!("expected the initial full parse");
    };
    let live = Observation {
        version,
        stable_at_read: false,
    };
    let key = "app.rs";
    let digest = file.parsed.digest.clone();
    let owner = Arc::downgrade(&file.parsed);
    let other = Arc::new(ImportResolver::build(
        ws.path(),
        cx.resolver.known_files().clone(),
    ));
    let mut calls = cache.graph.calls.lock();
    calls.insert(
        key,
        None,
        Some(live),
        &cx.resolver,
        file.declarations(),
        &cache.stats,
    );
    let mut lookup = |digest: &str, resolver: &Arc<ImportResolver>, compact| {
        calls
            .get_bound(key, live, Some(digest), resolver, compact, &cache.stats)
            .map(|(hit, _)| hit.parsed)
    };
    assert!(lookup("stale", &cx.resolver, true).is_none());
    assert!(lookup(&digest, &other, true).is_none());
    assert!(lookup(&digest, &cx.resolver, false).is_none());
    let hit = lookup(&digest, &cx.resolver, true).unwrap();
    assert!(Arc::ptr_eq(&hit, &file.parsed));
    assert_eq!(hit.functions[0].calls.len(), 1);

    drop(hit);
    drop(file);
    assert!(owner.upgrade().is_none());
    let deferred = lookup(&digest, &cx.resolver, true).unwrap();
    assert!(deferred.functions[0].calls.is_empty());
    assert_eq!(deferred.call_count(0), 1);
}

#[test]
fn same_tick_rewrite_cannot_reuse_bound_calls_or_replay_old_edges() {
    use crate::dep_graph::call_cache::Observation;

    let ws = TempDirGuard::new("call-same-tick");
    oversized_file(&ws);
    let original = "fn one() {}\nfn two() {}\nfn entry() { one(); }";
    let edited = original.replace("one();", "two();");
    ws.write("main.rs", original);
    let engine = WorkspaceEngine::new_default();
    let prepare = || {
        Scan::prepare(
            &[ws.path().to_owned()],
            &TreeSitterAstAnalyzer,
            Some(&engine),
            ScanOptions::default(),
            Instant::now() + Duration::from_secs(30),
            &|| false,
        )
        .unwrap()
    };
    let (initial, _) = run(&ws, &engine);
    let first = prepare();
    let files = &first.exact.as_ref().unwrap().files;
    let slot = files
        .iter()
        .position(|(name, ..)| name == "main.rs")
        .unwrap();
    let (_, version, digest) = &files[slot];
    let version = *version;
    assert_eq!(digest, &agyrs_core::rev::sha256_hex(original.as_bytes()));
    {
        let cx = &first.inputs.contexts[0];
        let cache = cx.cache.as_ref().unwrap();
        let mut calls = cache.graph.calls.lock();
        let mut hit = |stable_at_read, checked| {
            calls
                .get_bound(
                    "main.rs",
                    Observation {
                        version,
                        stable_at_read,
                    },
                    checked,
                    &cx.resolver,
                    true,
                    &cache.stats,
                )
                .is_some()
        };
        // Age alone cannot upgrade a previous read. Verify the entire digest
        // even when a candidate shares its displayed 12-character revision.
        let mut wrong = digest.clone();
        wrong.replace_range(12..13, if &digest[12..13] == "0" { "1" } else { "0" });
        assert!(hit(false, Some(digest.as_str())));
        assert!(!hit(true, None));
        assert!(!hit(true, Some(wrong.as_str())));
        assert!(hit(true, Some(digest.as_str())));
        assert!(hit(true, None));
    }
    same_graph(&first.finish(None).unwrap(), &initial);

    ws.write("main.rs", &edited);
    engine.invalidate_paths(&[ws.path().join("main.rs")]);
    let mut changed = prepare();
    let stats = Arc::clone(&changed.inputs.contexts[0].cache.as_ref().unwrap().stats);
    // Emulate clock and catalog collisions at the exact replay boundary.
    let key = &mut changed.exact.as_mut().unwrap().files[slot];
    assert_eq!(key.0, "main.rs");
    assert_eq!(key.2, agyrs_core::rev::sha256_hex(edited.as_bytes()));
    key.1 = version;
    same_graph(&changed.finish(None).unwrap(), &cold(&ws));
    assert_eq!(stats.lock().restored, 0);
}

#[test]
fn rejected_entry_replays_after_edits_and_remeasures_after_shrink() {
    let ws = TempDirGuard::new("call-reject");
    oversized_file(&ws);
    ws.write("main.rs", "fn one() {}\nfn two() {}\nfn entry() { one(); }");
    let engine = WorkspaceEngine::new_default();
    let query = || run(&ws, &engine);
    let (initial, stats) = query();
    assert_eq!(stats.rejected, 1);
    assert_eq!(stats.evicted, 0);
    same_graph(&query().0, &initial);
    let (warm, stats) = query();
    same_graph(&warm, &initial);
    assert_eq!((stats.parses, stats.restored), (0, 1));
    let edit = |name: &str, text: &str| {
        ws.write(name, text);
        engine.invalidate_paths(&[ws.path().join(name)]);
    };
    edit("main.rs", "fn one() {}\nfn two() {}\nfn entry() { two(); }");
    let (changed, stats) = query();
    assert_eq!(
        (stats.version_misses, stats.parses, stats.restored),
        (1, 1, 0)
    );
    same_graph(&changed, &cold(&ws));
    let (replay, stats) = query();
    same_graph(&replay, &changed);
    assert_eq!(stats.restored, 1);

    edit("dense.rs", "fn dense() {}");
    let (small, stats) = query();
    assert_eq!(stats.restored, 0);
    same_graph(&small, &cold(&ws));
    let (_, stats) = query();
    assert_eq!((stats.bound_hits, stats.parses, stats.restored), (2, 0, 0));
    // Regrowing only the text must not resurrect a superseded hint.
    edit(
        "dense.rs",
        &format!("fn dense() {{}}//{}", " ".repeat(1_900_000)),
    );
    assert_eq!(query().1.restored, 0);
    assert_eq!(query().1.restored, 0);
}

#[test]
fn pressure_is_local_to_a_complete_scan_and_the_current_resolver() {
    let ws = TempDirGuard::new("pressure-scope");
    oversized_file(&ws);
    ws.write("main.rs", "fn start() { target(); }");
    let engine = WorkspaceEngine::new_default();
    let prepare = |cancelled| {
        Scan::prepare(
            &[ws.path().to_owned()],
            &TreeSitterAstAnalyzer,
            Some(&engine),
            ScanOptions::default(),
            Instant::now() + Duration::from_secs(30),
            cancelled,
        )
        .unwrap()
    };
    let cancel = std::cell::Cell::new(false);
    let cancelled = || cancel.get();
    let abandoned = prepare(&cancelled);
    cancel.set(true);
    assert!(abandoned.finish(None).unwrap_err().contains("Cancelled"));
    let first = prepare(&|| false);
    assert!(first.exact.is_none());
    first.finish(None).unwrap();
    let transition = prepare(&|| false);
    assert!(transition.exact.is_some());
    transition.finish(None).unwrap();
    let other = TempDirGuard::new("pressure-other");
    other.write("sibling.rs", "fn sibling() {}");
    let multi = Scan::prepare(
        &[ws.path().to_owned(), other.path().to_owned()],
        &TreeSitterAstAnalyzer,
        Some(&engine),
        ScanOptions::default(),
        Instant::now() + Duration::from_secs(30),
        &|| false,
    )
    .unwrap();
    assert!(multi.measurement.is_none() && multi.exact.is_none());
    assert_eq!(multi.finish(None).unwrap().functions.len(), 3);
    let change = |name: &str, text: Option<&str>| {
        let path = ws.path().join(name);
        if let Some(text) = text {
            ws.write(name, text);
        } else {
            std::fs::remove_file(&path).unwrap();
        }
        engine.invalidate_paths(&[path]);
        let (graph, stats) = run(&ws, &engine);
        assert_eq!(stats.restored, 0);
        assert!(stats.resolver_misses > 0, "{stats:?}");
        assert_eq!(stats.rejected, 1);
        same_graph(&graph, &cold(&ws));
        let (next, _) = run(&ws, &engine);
        same_graph(&next, &graph);
        assert_eq!(run(&ws, &engine).1.restored, 1);
    };
    change("other.rs", Some("fn target() {}"));
    change(
        "Cargo.toml",
        Some("[package]\nname = 'demo'\nversion = '1.0.0'\n"),
    );
    change(
        "Cargo.toml",
        Some("[package]\nname = 'changed'\nversion = '1.0.0'\n"),
    );
    change("other.rs", None);
}

#[test]
fn exact_replay_and_measurement_require_a_live_stamp_and_catalog_version() {
    use agyrs_core::workspace::{FileChangeStamp, FileFingerprint};
    let fp = FileFingerprint {
        len: 0,
        mtime_ns: 1,
    };
    let unstamped = crate::dep_graph::call_cache::Observation {
        version: (fp, FileChangeStamp::default(), 1),
        stable_at_read: false,
    };
    for version in [None, Some(unstamped)] {
        let input = Loaded::Text {
            source: Arc::from(""),
            indexed: false,
            version,
            digest: None,
        };
        assert!(input.reliable_version().is_none());
    }
}

#[test]
fn truncated_and_empty_scans_do_not_teach_a_retention_mode() {
    let ws = TempDirGuard::new("pressure-cutoff");
    let engine = WorkspaceEngine::new_default();
    ws.write("empty.rs", "// no definitions");
    let (empty, _) = run(&ws, &engine);
    assert!(empty.functions.is_empty());
    same_graph(&empty, &cold(&ws));
    oversized_file(&ws);
    let calls = "f();".repeat(MAX_ENTRIES / 10);
    let mut paths = vec![ws.path().join("dense.rs")];
    for i in 0..10 {
        let path = format!("z{i}.rs");
        ws.write(&path, &format!("fn caller{i}(){{{calls}}}"));
        paths.push(ws.path().join(path));
    }
    engine.invalidate_paths(&paths);
    let expected = cold(&ws);
    assert!(expected.partial);
    for _ in 0..2 {
        let (graph, stats) = run(&ws, &engine);
        assert!(stats.rejected > 0);
        assert_eq!(stats.restored, 0);
        same_graph(&graph, &expected);
    }
}

#[test]
fn project_dependent_traces_keep_their_fallback_under_pressure() {
    let ws = TempDirGuard::new("pressure-projects");
    oversized_file(&ws);
    ws.write(
        "tsconfig.json",
        r#"{"files":[],"references":[{"path":"./a.json"},{"path":"./b.json"}]}"#,
    );
    for project in ["a", "b"] {
        ws.write(
            &format!("{project}.json"),
            &serde_json::json!({
                "files": [format!("{project}.ts"), "worker.ts"],
                "compilerOptions": {"paths": {"@app/*": [format!("./{project}/*")]}}
            })
            .to_string(),
        );
        ws.write(
            &format!("{project}.ts"),
            &format!("import {{worker}} from './worker';\nfunction {project}(){{worker()}}"),
        );
        ws.write(&format!("{project}/item.ts"), "export function item(){}");
    }
    ws.write(
        "worker.ts",
        "import {item} from '@app/item';\nexport function worker(){item()}",
    );
    let engine = WorkspaceEngine::new_default();
    for project in ["a", "b", "a"] {
        let scan = Scan::prepare(
            &[ws.path().to_owned()],
            &TreeSitterAstAnalyzer,
            Some(&engine),
            ScanOptions::default(),
            Instant::now() + Duration::from_secs(30),
            &|| false,
        )
        .unwrap();
        assert!(scan.exact.is_none() && scan.measurement.is_none());
        let start = scan
            .graph
            .functions
            .iter()
            .position(|f| f.definition.name == project)
            .unwrap();
        let graph = scan.finish_with_start(None, Some(start)).unwrap();
        let worker = graph
            .functions
            .iter()
            .find(|f| f.definition.name == "worker")
            .unwrap();
        assert_eq!(worker.outgoing.len(), 1);
        let target = &graph.functions[worker.outgoing[0].target];
        assert_eq!(
            graph.sources[target.file].relative(),
            format!("{project}/item.ts")
        );
    }
}

#[test]
fn overlapping_queries_use_their_own_measurement_and_graph() {
    let ws = TempDirGuard::new("pressure-overlap");
    oversized_file(&ws);
    ws.write("main.rs", "fn target() {}\nfn first() { target(); }");
    let engine = WorkspaceEngine::new_default();
    let expected = cold(&ws);
    // Share the resolver but do not publish a measurement yet.
    let prepare = || {
        Scan::prepare(
            &[ws.path().to_owned()],
            &TreeSitterAstAnalyzer,
            Some(&engine),
            ScanOptions::default(),
            Instant::now() + Duration::from_secs(30),
            &|| false,
        )
    };
    drop(prepare().unwrap());
    for compact in [false, true] {
        let barrier = std::sync::Barrier::new(2);
        let query = || {
            let scan = prepare();
            // Neither query can publish until both have chosen their mode.
            barrier.wait();
            let scan = scan.unwrap();
            assert_eq!(scan.exact.is_some(), compact);
            scan.finish(None).unwrap()
        };
        std::thread::scope(|scope| {
            let other = scope.spawn(query);
            same_graph(&query(), &expected);
            same_graph(&other.join().unwrap(), &expected);
        });
    }
    let (warm, stats) = run(&ws, &engine);
    same_graph(&warm, &expected);
    assert_eq!((stats.parses, stats.restored), (0, 1));
}

#[test]
fn filters_keep_separate_measurements_and_promotions_restore_the_same_order() {
    let ws = TempDirGuard::new("pressure-selection");
    oversized_file(&ws);
    ws.write("src/a.rs", "fn helper() {}");
    ws.write("src/z.rs", "fn root() { helper(); }");
    ws.write("tests/check.rs", "fn check() { root(); }");
    ws.write("other.ts", "function other() {}");
    let engine = WorkspaceEngine::new_default();
    let root = canonicalize_best_effort(ws.path());
    let a = root.join("src/a.rs");
    let z = root.join("src/z.rs");
    let prepare = |dir: &Path, start, target, all_languages, exclude_tests| {
        Scan::prepare(
            &[dir.to_owned()],
            &TreeSitterAstAnalyzer,
            Some(&engine),
            ScanOptions {
                start_path: Some(start),
                target_path: target,
                all_languages,
                exclude_tests,
                ..Default::default()
            },
            Instant::now() + Duration::from_secs(30),
            &|| false,
        )
        .unwrap()
    };
    let expected = prepare(&root, &a, None, true, false).finish(None).unwrap();
    let compact = prepare(&root, &z, Some(&a), true, false);
    assert!(compact.exact.is_some());
    same_graph(&compact.finish(None).unwrap(), &expected);
    let (replay, stats) = run(&ws, &engine);
    same_graph(&replay, &expected);
    assert_eq!(stats.restored, 1);

    for (all, exclude, omitted) in [(false, false, "other.ts"), (true, true, "tests/check.rs")] {
        let first = prepare(&root, &a, None, all, exclude);
        assert!(first.exact.is_none());
        let graph = first.finish(None).unwrap();
        assert!(!graph.sources.iter().any(|s| s.relative() == omitted));
        let second = prepare(&root, &z, None, all, exclude);
        assert!(second.exact.is_some());
        same_graph(&second.finish(None).unwrap(), &graph);
    }
    let scoped = prepare(&root.join("src"), &a, None, true, false);
    assert!(scoped.exact.is_none() && scoped.measurement.is_none());
    assert_eq!(scoped.finish(None).unwrap().sources.len(), 2);
    assert!(prepare(&root, &a, None, true, false).exact.is_some());
}

#[test]
fn late_scan_cannot_remove_a_newer_resolvers_hint() {
    let ws = TempDirGuard::new("pressure-late");
    ws.write("main.rs", "fn start() {}");
    let engine = WorkspaceEngine::new_default();
    let older = Scan::prepare(
        &[ws.path().to_owned()],
        &TreeSitterAstAnalyzer,
        Some(&engine),
        ScanOptions::default(),
        Instant::now() + Duration::from_secs(30),
        &|| false,
    )
    .unwrap();
    assert!(older.measurement.is_some());
    oversized_file(&ws);
    engine.invalidate_paths(&[ws.path().join("dense.rs")]);
    assert_eq!(run(&ws, &engine).1.rejected, 1);
    older.finish(None).unwrap();
    assert_eq!(run(&ws, &engine).1.rejected, 0);
}

#[test]
fn incomplete_reexports_cannot_teach_or_keep_compact_mode() {
    let ws = TempDirGuard::new("pressure-reexports");
    oversized_file(&ws);
    for i in 0..257 {
        ws.write(
            &format!("m{i}.ts"),
            &format!("export {{run}} from './m{}';", i + 1),
        );
    }
    ws.write("m257.ts", "export function run(){}");
    let engine = WorkspaceEngine::new_default();
    let select = |index| {
        ws.write(
            "entry.ts",
            &format!("import {{run}} from './m{index}';\nfunction entry(){{run()}}"),
        );
        engine.invalidate_paths(&[ws.path().join("entry.ts")]);
    };
    select(0);
    let (partial, stats) = run(&ws, &engine);
    assert!(partial.partial);
    assert_eq!(stats.rejected, 1);
    assert_eq!(run(&ws, &engine).1.rejected, 1);
    select(257);
    let (complete, stats) = run(&ws, &engine);
    assert!(!complete.partial);
    assert_eq!(stats.rejected, 1);
    assert_eq!(run(&ws, &engine).1.rejected, 0);
    select(0);
    assert!(run(&ws, &engine).0.partial);
    assert_eq!(run(&ws, &engine).1.rejected, 1);
}
