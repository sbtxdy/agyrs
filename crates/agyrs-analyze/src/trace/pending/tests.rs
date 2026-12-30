mod source;

use super::*;
use crate::tests::TempDirGuard;
use agyrs_outline::TreeSitterAstAnalyzer;
use std::time::Duration;

const ALL: AstBundleRequest = AstBundleRequest {
    symbols: true,
    noise_spans: true,
    imports: true,
};

const IMPORTS_ONLY: AstBundleRequest = AstBundleRequest {
    symbols: false,
    noise_spans: false,
    imports: true,
};

fn for_fixture<'a>(
    engine: &'a WorkspaceEngine,
    root: &'a Path,
    target: &Path,
    request: &'a tokio::sync::oneshot::Sender<()>,
) -> ImpactAnalyzer<'a> {
    ImpactAnalyzer::for_target(
        &TreeSitterAstAnalyzer,
        Some(engine),
        root,
        target,
        Instant::now() + Duration::from_secs(10),
        request,
    )
    .unwrap()
}

#[test]
fn unavailable_optional_grammar_does_not_plan_a_walk() {
    struct NoGrammar;
    impl AstAnalyzer for NoGrammar {
        fn call_graph_abi(&self) -> Option<&'static str> {
            Some("stub")
        }
        fn is_supported_path(&self, _: &Path) -> bool {
            false
        }
        fn extract_symbols(&self, _: &Path, _: &[&str]) -> Vec<OutlineSymbol> {
            unreachable!()
        }
    }
    let ws = TempDirGuard::new("pending-grammar");
    let engine = WorkspaceEngine::new_default();
    let (tx, _rx) = tokio::sync::oneshot::channel();
    assert!(
        ImpactAnalyzer::for_target(
            &NoGrammar,
            Some(&engine),
            ws.path(),
            Path::new("owner.cs"),
            Instant::now() + Duration::from_secs(10),
            &tx,
        )
        .is_none()
    );
}

#[test]
fn overlapping_cold_scan_keeps_its_pending_calls_until_links_exist() {
    use crate::dep_graph::call_cache::FULL_TEXT_BUDGET;
    use crate::trace::{Scan, ScanOptions};

    let ws = TempDirGuard::new("pending-overlap");
    let source = "fn caller() { run(); } fn run() {}";
    let original = "fn choose() { old(); } fn old() {} fn new() {}";
    ws.write("app.rs", source);
    ws.write("changed.rs", original);
    ws.write("untouched.rs", "fn other() {}");
    let padding = " ".repeat(FULL_TEXT_BUDGET as usize / 4);
    for n in 0..4 {
        ws.write(&format!("pad{n}.rs"), &padding);
    }
    let engine = WorkspaceEngine::new_default();
    let repo = engine.get_or_create_repo(ws.path());
    repo.sync_if_needed(false);
    let root = repo.root();
    let path = root.join("app.rs");
    let changed = root.join("changed.rs");
    let (tx, _rx) = tokio::sync::oneshot::channel();
    let shared = for_fixture(&engine, root, &path, &tx);
    let late = for_fixture(&engine, root, &path, &tx);
    for query in [&shared, &late] {
        query.analyze_shared_bundle(&path, source, ALL, source.len() as u64);
        assert_eq!(query.stats.lock().saved, 1);
    }
    shared.analyze_shared_bundle(&changed, original, ALL, original.len() as u64);
    // The cached declarations will describe the edit, but the handoff is stale.
    ws.write("changed.rs", &original.replace("old();", "new();"));
    engine.invalidate_paths(&[changed]);
    let prepare = |pending| {
        Scan::prepare_with_pending(
            &[root.to_owned()],
            &TreeSitterAstAnalyzer,
            Some(&engine),
            ScanOptions::default(),
            Instant::now() + Duration::from_secs(30),
            &|| false,
            pending,
        )
        .unwrap()
    };
    // The first scan has cached declarations but hasn't published links.
    let first = prepare(None);
    let second = prepare(shared.pending());
    assert_eq!(shared.stats.lock().taken, 1);
    assert_eq!(shared.stats.lock().mismatches[&Skip::Digest], 1);
    let untouched = &second.graph().sources[2];
    assert_eq!(untouched.display, "untouched.rs");
    assert!(untouched.deferred, "no pending calls for this declaration");
    let check = |graph: crate::trace::Graph| {
        assert!(!graph.partial);
        assert_eq!(graph.functions[0].outgoing[0].target, 1);
        assert_eq!(graph.functions[2].outgoing[0].target, 4);
        assert!(graph.functions[3].incoming.is_empty());
    };
    check(first.finish(None).unwrap());
    check(second.finish(None).unwrap());
    // Once links exist, even a saved handoff can be released unused.
    let third = prepare(late.pending());
    assert_eq!(late.stats.lock().taken, 0);
    assert!(third.graph().sources[0].deferred);
    check(third.finish(None).unwrap());
}

#[test]
fn an_early_dense_sample_preserves_the_endpoint_and_never_filters_the_scan() {
    use crate::trace::{Scan, ScanOptions};

    let ws = TempDirGuard::new("pending-order");
    let dense = format!("fn dense() {{ {} }}", "target();".repeat(100));
    let late = "fn late() { target(); }";
    let endpoint = "/* 😀 */ pub fn target() {}";
    ws.write("a.rs", &dense);
    ws.write("b.rs", &" ".repeat(2_000_000));
    ws.write("late.rs", late);
    ws.write("z.rs", endpoint);
    let engine = WorkspaceEngine::new_default();
    let repo = engine.get_or_create_repo(ws.path());
    repo.sync_if_needed(false);
    let root = repo.root();
    let start = root.join("z.rs");
    let provider = TreeSitterAstAnalyzer;
    let (tx, _rx) = tokio::sync::oneshot::channel();
    let deadline = Instant::now() + Duration::from_secs(30);
    let share = || {
        ImpactAnalyzer::for_target(
            &provider,
            Some(&engine),
            root,
            Path::new("z.rs"),
            deadline,
            &tx,
        )
        .unwrap()
    };
    let shared = share();
    let analyze = |path: &str, text: &str| {
        shared.analyze_shared_bundle(&root.join(path), text, ALL, text.len() as u64)
    };
    // The first pass sees the tail before the endpoint. A pessimistic
    // projection skips its call walk but still returns the required bundle.
    analyze("a.rs", &dense);
    assert_eq!(analyze("late.rs", late).symbols.unwrap()[0].name, "late");
    analyze("z.rs", endpoint);
    let pending = shared.pending().unwrap();
    {
        let stats = shared.stats.lock();
        assert_eq!(stats.skipped[&Skip::EstimatedCutoff], 1);
        assert_eq!((stats.candidates, stats.saved), (3, 2));
    }
    let scan = Scan::prepare_with_pending(
        &[root.to_owned()],
        &provider,
        Some(&engine),
        ScanOptions {
            start_path: Some(&start),
            ..Default::default()
        },
        deadline,
        &|| false,
        Some(pending),
    )
    .unwrap();
    let graph = scan.finish(None).unwrap();
    assert!(!graph.partial);
    assert_eq!(graph.functions.len(), 3);
    let target = &graph.functions[2];
    assert_eq!(target.definition.name, "target");
    assert_eq!(
        target.utf16_column0,
        "/* 😀 */ pub fn ".encode_utf16().count()
    );
    assert!(
        target
            .incoming
            .iter()
            .any(|edge| graph.functions[edge.target].definition.name == "late")
    );
    {
        let stats = shared.stats.lock();
        assert_eq!(
            (stats.taken, stats.unused(), stats.resident_bytes),
            (2, 0, 0)
        );
    }
    let warm = share();
    let bundle = warm.analyze_shared_bundle(&start, endpoint, ALL, endpoint.len() as u64);
    assert_eq!(bundle.symbols.unwrap()[0].name, "target");
    assert!(warm.pending().is_none());
    assert_eq!(warm.stats.lock().skipped[&Skip::Cached], 1);
}

#[test]
fn long_endpoint_uses_the_catalog_io_key_for_priority() {
    let ws = TempDirGuard::new("pending-long");
    let dir = format!("{}/{}", "deep".repeat(30), "nested".repeat(20));
    let target = format!("{dir}/z.rs");
    let dense = format!("fn f() {{ {} }}", "g();".repeat(100));
    let first = format!("{dir}/a.rs");
    ws.write(&first, &dense);
    ws.write(&format!("{dir}/b.rs"), &" ".repeat(1_000_000));
    let text = "fn g() {}";
    ws.write(&target, text);
    let engine = WorkspaceEngine::new_default();
    let repo = engine.get_or_create_repo(ws.path());
    repo.sync_if_needed(false);
    let root = repo.root();
    let key = to_windows_io_path(&root.join(&target)).into_owned();
    assert_ne!(key, root.join(&target));
    let (tx, _rx) = tokio::sync::oneshot::channel();
    let shared = for_fixture(&engine, root, Path::new(&target), &tx);
    shared.analyze_shared_bundle(&root.join(first), &dense, ALL, dense.len() as u64);
    let pending = shared.pending().unwrap();
    let state = pending.state.lock();
    assert!(state.restrict_to_plan);
    assert_eq!(state.entries, 101);
    let Some(Slot::Candidate(prefix)) = state.files.get(&key) else {
        panic!("catalog did not contain the target");
    };
    assert_eq!(*prefix, 0);
    drop(state);
    shared.analyze_shared_bundle(&key, text, ALL, text.len() as u64);
    assert!(
        pending
            .take(&key, text.len(), &sha256_hex(text.as_bytes()))
            .is_some()
    );
}

#[test]
fn a_full_syntax_budget_prevents_further_walks_but_exact_fits_are_allowed() {
    let minimum = syntax_bytes(&Vec::new(), import_bytes(&[]));
    let mut pending = Pending::default();
    pending.charge(1, MAX_BYTES - minimum, 1).unwrap();
    pending.reserve(Path::new("fit.rs"), 1).unwrap();
    pending.charge(0, minimum, 1).unwrap();
    assert_eq!(
        pending.reserve(Path::new("full.rs"), 1),
        Err(Skip::SyntaxLimit)
    );
    assert_eq!((pending.reserved, pending.source_bytes), (1, 1));

    let mut short = Pending::default();
    short.charge(1, MAX_BYTES - minimum + 1, 1).unwrap();
    assert_eq!(
        short.reserve(Path::new("short.rs"), 1),
        Err(Skip::SyntaxLimit)
    );
    assert_eq!((short.reserved, short.source_bytes), (0, 0));
}

#[test]
fn a_bundle_without_a_call_walk_accounts_for_the_candidate() {
    let ws = TempDirGuard::new("pending-fast");
    let engine = WorkspaceEngine::new_default();
    let repo = engine.get_or_create_repo(ws.path());
    let path = repo.root().join("lib.rs");
    let (tx, _rx) = tokio::sync::oneshot::channel();
    let shared = for_fixture(&engine, repo.root(), &path, &tx);
    let req = IMPORTS_ONLY;
    for text in ["", "fn empty() {}"] {
        let result = shared.analyze_shared_bundle(&path, text, req, text.len() as u64);
        assert!(result.imports.unwrap().is_empty());
    }
    let stats = shared.stats.lock();
    assert_eq!(
        (stats.candidates, stats.reservations, stats.traversals),
        (2, 0, 0)
    );
    assert_eq!(stats.skipped.values().sum::<usize>(), 2);
    assert_eq!(stats.skipped[&Skip::NoCallWalk], 2);
}

#[test]
fn concurrent_handoffs_share_one_import_slice_and_never_refund_work() {
    let ws = TempDirGuard::new("pending-concurrent");
    let engine = WorkspaceEngine::new_default();
    let repo = engine.get_or_create_repo(ws.path());
    let root = repo.root();
    let path = root.join("a.rs");
    let (tx, _rx) = tokio::sync::oneshot::channel();
    let shared = for_fixture(&engine, root, &path, &tx);
    let source = "use crate::lib::{one, two, three};\nfn f() { one(); }";
    let produce = || {
        shared
            .analyze_shared_bundle(&path, source, ALL, source.len() as u64)
            .imports
            .unwrap()
    };
    let (a, b) = rayon::join(produce, produce);
    assert_eq!(a, b);
    assert!(a.len() >= 3);
    let pending = shared.pending().unwrap();
    let digest = sha256_hex(source.as_bytes());
    let consume = || pending.take(&path, source.len(), &digest);
    let pair = rayon::join(consume, consume);
    assert_ne!(pair.0.is_some(), pair.1.is_some());
    let (_, _, saved) = pair.0.or(pair.1).unwrap();
    assert!(Arc::ptr_eq(&a, &saved) || Arc::ptr_eq(&b, &saved));
    assert_eq!(produce(), saved);
    let state = pending.state.lock();
    assert_eq!(
        (state.reserved, state.entries, state.source_bytes),
        (1, 2, source.len())
    );
    let stats = shared.stats.lock();
    assert_eq!(
        (
            stats.reservations,
            stats.traversals,
            stats.saved,
            stats.taken
        ),
        (1, 1, 1, 1)
    );
    assert_eq!(stats.skipped[&Skip::Duplicate], 2);
    assert_eq!(
        (stats.functions, stats.calls, stats.imports),
        (1, 1, saved.len())
    );
    assert_eq!(stats.import_bytes, import_bytes(&saved));
    assert_eq!(
        (stats.resident_bytes, stats.peak_bytes),
        (0, state.syntax_bytes)
    );
}

#[test]
fn cancellation_after_the_walk_preserves_the_bundle_and_charges_the_work() {
    struct CancelAfterWalk(Mutex<Option<tokio::sync::oneshot::Receiver<()>>>);
    impl AstAnalyzer for CancelAfterWalk {
        fn is_supported_path(&self, path: &Path) -> bool {
            TreeSitterAstAnalyzer.is_supported_path(path)
        }
        fn extract_symbols(&self, path: &Path, lines: &[&str]) -> Vec<OutlineSymbol> {
            TreeSitterAstAnalyzer.extract_symbols(path, lines)
        }
        fn call_graph_abi(&self) -> Option<&'static str> {
            TreeSitterAstAnalyzer.call_graph_abi()
        }
        fn analyze_bundle_with_calls(
            &self,
            path: &Path,
            source: &str,
            req: AstBundleRequest,
            reserve: &dyn Fn() -> bool,
        ) -> (AstBundle, Option<CallGraphFile>) {
            let result =
                TreeSitterAstAnalyzer.analyze_bundle_with_calls(path, source, req, reserve);
            drop(self.0.lock().take().unwrap());
            result
        }
    }

    let ws = TempDirGuard::new("pending-cancel");
    let engine = WorkspaceEngine::new_default();
    let repo = engine.get_or_create_repo(ws.path());
    let path = repo.root().join("lib.rs");
    let (tx, rx) = tokio::sync::oneshot::channel();
    let provider = CancelAfterWalk(Mutex::new(Some(rx)));
    let shared = ImpactAnalyzer::for_target(
        &provider,
        Some(&engine),
        repo.root(),
        &path,
        Instant::now() + Duration::from_secs(10),
        &tx,
    )
    .unwrap();
    let source = "use crate::api::run;\nfn f() { run(); }";
    let result = shared.analyze_shared_bundle(&path, source, ALL, source.len() as u64);
    assert_eq!(result.symbols.unwrap()[0].name, "f");
    assert_eq!(result.imports.unwrap().len(), 1);
    let pending = shared.pending().unwrap();
    assert_eq!(pending.state.lock().entries, 2);
    assert!(
        pending
            .take(&path, source.len(), &sha256_hex(source.as_bytes()))
            .is_none()
    );
    let stats = shared.stats.lock();
    assert_eq!(
        (stats.traversals, stats.walked_entries, stats.saved),
        (1, 2, 0)
    );
    assert_eq!(
        (stats.functions, stats.calls, stats.resident_bytes),
        (0, 0, 0)
    );
    assert!(stats.skipped.is_empty());
    assert_eq!(stats.discarded[&Skip::Cancelled], 1);
}

#[test]
fn module_calls_cost_work_but_do_not_enter_trace() {
    let ws = TempDirGuard::new("pending-script");
    let engine = WorkspaceEngine::new_default();
    let repo = engine.get_or_create_repo(ws.path());
    let root = repo.root();
    let path = root.join("script.ps1");
    let (tx, _rx) = tokio::sync::oneshot::channel();
    let shared = for_fixture(&engine, root, &path, &tx);
    let source = "Get-Item top\nfunction Invoke-Test { Get-ChildItem local }\n";
    shared.analyze_shared_bundle(&path, source, ALL, source.len() as u64);
    let pending = shared.pending().unwrap();
    let (functions, _, _) = pending
        .take(&path, source.len(), &sha256_hex(source.as_bytes()))
        .unwrap();
    assert_eq!(functions.len(), 1);
    assert_eq!(functions[0].calls.len(), 1);
    assert_eq!(shared.stats.lock().module_calls, 1);
    assert_eq!(pending.state.lock().entries, 3);
}

#[test]
fn only_eligible_bundles_spend_the_optional_work_budget() {
    let ws = TempDirGuard::new("pending-gates");
    let engine = WorkspaceEngine::new_default();
    let repo = engine.get_or_create_repo(ws.path());
    let root = repo.root();
    let path = root.join("lib.rs");
    let provider = TreeSitterAstAnalyzer;
    let (tx, rx) = tokio::sync::oneshot::channel();
    let create = |time| {
        ImpactAnalyzer::for_target(&provider, Some(&engine), root, &path, time, &tx).unwrap()
    };
    let other = root.join("api.py");
    let text = "use crate::api::run;\nfn f() { run(); }";
    let len = text.len() as u64;
    let near = create(Instant::now() + Duration::from_millis(100));
    let result = near.analyze_shared_bundle(&path, text, ALL, len);
    assert_eq!(
        result.imports.as_deref(),
        Some(provider.extract_imports(&path, text).as_slice())
    );
    assert_eq!(near.stats.lock().skipped[&Skip::Deadline], 1);
    assert!(near.pending().is_none());

    let shared = create(Instant::now() + Duration::from_secs(10));
    shared.analyze_shared_bundle(
        &path,
        text,
        AstBundleRequest {
            imports: false,
            ..ALL
        },
        len,
    );
    shared.analyze_shared_bundle(&other, text, ALL, len);
    shared.analyze_shared_bundle(&path, text, ALL, len + 1);
    let bom = format!("\u{feff}{text}");
    shared.analyze_shared_bundle(&path, &bom, ALL, bom.len() as u64);
    let large = " ".repeat(MAX_FILE_BYTES as usize + 1);
    shared.analyze_shared_bundle(&path, &large, IMPORTS_ONLY, large.len() as u64);
    drop(rx);
    shared.analyze_shared_bundle(&path, text, ALL, len);
    assert!(shared.pending().is_none());
    let stats = shared.stats.lock();
    assert_eq!(stats.skipped[&Skip::InputView], 2);
    for why in [
        Skip::NoImports,
        Skip::Language,
        Skip::Oversized,
        Skip::Cancelled,
    ] {
        assert_eq!(stats.skipped[&why], 1);
    }
    assert_eq!(
        (stats.candidates, stats.reservations, stats.traversals),
        (6, 0, 0)
    );
}

#[test]
fn impact_hands_off_only_identical_bundle_inputs_once() {
    use crate::trace::{ParsedImports, parse_file};

    let ws = TempDirGuard::new("impact-bundle");
    let engine = WorkspaceEngine::new_default();
    let repo = engine.get_or_create_repo(ws.path());
    let root = repo.root();
    let trace_path = |rel: &str| to_windows_io_path(&root.join(rel)).into_owned();
    let path = trace_path("src/lib.rs");
    let provider = TreeSitterAstAnalyzer;
    let (tx, rx) = tokio::sync::oneshot::channel();
    let shared = ImpactAnalyzer::for_target(
        &provider,
        Some(&engine),
        root,
        &path,
        Instant::now() + Duration::from_secs(5),
        &tx,
    )
    .unwrap();
    let source = "use crate::api::run;\nfn main() { run(); }\n";
    let req = ALL;
    assert_eq!(shared.snapshot_abi(), provider.snapshot_abi());
    assert_eq!(shared.call_graph_abi(), provider.call_graph_abi());
    assert!(shared.check_syntax(&path, source).supported);
    let analyze =
        |file: &Path| shared.analyze_shared_bundle(file, source, req, source.len() as u64);
    let outside = root.with_file_name("other.rs");
    analyze(&outside);
    assert!(shared.pending().is_none());
    let crlf = source.replace('\n', "\r\n");
    let normalized = engine.ast_cache().get_or_compute_bundle_canonical(
        &trace_path("normalized.rs"),
        agyrs_core::workspace::FileFingerprint {
            len: crlf.len() as u64,
            mtime_ns: 1,
        },
        source,
        &shared,
        req,
    );
    assert!(shared.pending().is_none());
    let bundle = analyze(&path);
    let pending = shared.pending().unwrap();
    let (expected, imports) = provider.extract_calls_and_imports(&path, source).unwrap();
    let digest = sha256_hex(source.as_bytes());
    let len = source.len();
    assert!(pending.take(&outside, len, &digest).is_none());
    let (functions, partial, saved) = pending.take(&path, len, &digest).unwrap();
    assert_eq!(functions[0].calls, expected.functions[0].calls);
    assert_eq!(partial, expected.partial);
    assert_eq!(bundle.imports.as_deref(), Some(imports.as_slice()));
    assert!(Arc::ptr_eq(bundle.imports.as_ref().unwrap(), &saved));
    assert_eq!(normalized.imports.as_deref(), Some(imports.as_slice()));
    assert_eq!(&*saved, imports.as_slice());
    assert!(pending.take(&path, len, &digest).is_none());

    // Isolate both checks, including a matching 12-character revision.
    let mut wrong = sha256_hex(b"other");
    wrong.replace_range(..12, &digest[..12]);
    for (name, bytes, hash) in [
        ("length.rs", len + 1, digest.clone()),
        ("hash.rs", len, wrong),
        ("lines.rs", crlf.len(), sha256_hex(crlf.as_bytes())),
    ] {
        let file = trace_path(name);
        analyze(&file);
        assert!(pending.take(&file, bytes, &hash).is_none());
    }
    let file = trace_path("changed.rs");
    analyze(&file);
    let changed = source.replace("run", "new");
    let (_, parsed) = parse_file(
        &provider,
        None,
        &file,
        "",
        (&changed, None),
        &changed.lines().collect::<Vec<_>>(),
        Some(pending),
    )
    .unwrap();
    assert_eq!(parsed.functions[0].calls[0].name, "new");
    assert!(matches!(parsed.imports, ParsedImports::Owned(_)));
    assert!(pending.take(&file, len, &digest).is_none());

    let reused = trace_path("reused.rs");
    let shared_imports = analyze(&reused).imports.unwrap();
    let (_, parsed) = parse_file(
        &provider,
        None,
        &reused,
        "",
        (source, None),
        &source.lines().collect::<Vec<_>>(),
        Some(pending),
    )
    .unwrap();
    let ParsedImports::Shared(cached_imports) = &parsed.imports else {
        panic!("identical inputs must hand off their original import allocation");
    };
    assert!(Arc::ptr_eq(cached_imports, &shared_imports));
    assert!(pending.take(&reused, len, &digest).is_none());
    let bom = format!("\u{feff}{source}");
    let (_, graph) = shared.analyze_bundle_with_calls(&path, &bom, req, &|| true);
    assert!(graph.is_none());
    let deep = root.join("long".repeat(60)).join("lib.rs");
    let plain = strip_windows_verbatim(deep.clone());
    let io = to_windows_io_path(&plain);
    assert_ne!(io.as_ref(), plain);
    analyze(&deep);
    assert!(pending.take(&io, len, &digest).is_some());
    let prefixed = io.with_file_name("other.rs");
    analyze(&prefixed);
    assert!(pending.take(&prefixed, len, &digest).is_some());
    analyze(&trace_path("unused.rs"));
    assert!(
        pending
            .state
            .lock()
            .files
            .values()
            .any(|slot| matches!(slot, Slot::Reserved(Some(_))))
    );
    pending.release_unused();
    assert!(pending.state.lock().files.is_empty());
    {
        let stats = shared.stats.lock();
        assert_eq!(stats.mismatches[&Skip::Digest], 2);
        assert_eq!(stats.mismatches[&Skip::InputView], 2);
        assert_eq!(stats.skipped[&Skip::InputView], 1);
        assert_eq!(
            stats.candidates,
            stats.reservations + stats.skipped.values().sum::<usize>()
        );
        // Two length mismatches, two digest mismatches, and one never requested.
        assert_eq!(stats.unused(), 5);
        assert_eq!(stats.resident_bytes, 0);
    }
    drop(rx);
    let file = trace_path("cancelled.rs");
    assert_eq!(analyze(&file).imports.as_deref(), Some(imports.as_slice()));
    assert!(pending.take(&file, len, &digest).is_none());
}

#[test]
fn reservations_are_cumulative_and_exclude_in_flight_duplicates() {
    let mut pending = Pending::default();
    pending.reserve(Path::new("a.rs"), 1).unwrap();
    assert_eq!(pending.reserve(Path::new("a.rs"), 1), Err(Skip::Duplicate));
    pending.reserve(Path::new("b.rs"), MAX_BYTES - 1).unwrap();
    assert_eq!(
        pending.reserve(Path::new("c.rs"), 1),
        Err(Skip::SourceLimit)
    );
    pending.charge(MAX_ENTRIES - 1, 1, 1).unwrap();
    assert_eq!(pending.charge(2, 0, 1), Err(Skip::EntryLimit));
    assert_eq!(pending.reserve(Path::new("d.rs"), 0), Err(Skip::EntryLimit));
    let mut expanded = Pending::default();
    assert_eq!(expanded.charge(1, MAX_BYTES + 1, 1), Err(Skip::SyntaxLimit));
    expanded.charge(1, MAX_BYTES, 1).unwrap();
    assert_eq!(expanded.charge(1, 1, 1), Err(Skip::SyntaxLimit));
    assert_eq!(expanded.entries, 3);
    let mut full = Pending {
        reserved: MAX_FILES,
        ..Pending::default()
    };
    assert_eq!(full.reserve(Path::new("x.rs"), 0), Err(Skip::FileLimit));
    let mut planned = Pending {
        restrict_to_plan: true,
        ..Pending::default()
    };
    assert_eq!(
        planned.reserve(Path::new("x.rs"), 0),
        Err(Skip::OutsideScan)
    );
}
