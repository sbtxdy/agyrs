use super::*;
use crate::trace::{ParsedImports, Scan, ScanOptions, parse_file};
use agyrs_core::encoding::{DetectedEncoding, encode_text_buffer_strict, normalize_crlf_cow};
use agyrs_core::rev::content_rev;

#[test]
fn source_imports_match_lf_while_trace_uses_exact_decoded_bytes() {
    use DetectedEncoding::{Gb18030, Utf8, Utf16Be, Utf16Le};

    let lf = "use crate::api::{\n    run as exec,\n};\n/* 🦀 */ fn call() {\n    exec();\n}\n";
    let crlf = lf.replace('\n', "\r\n");
    let mixed = lf.replacen('\n', "\r\n", 2);
    let bare = lf.replace("fn call", "\rfn call");
    let ambiguous = crlf.replace("fn call", "\rfn call");
    // A four-byte GB18030 scalar can leave the decoded UTF-8 length unchanged.
    let cases = [
        ("lf.rs", lf, Utf8, false, true),
        ("crlf.rs", &crlf, Utf8, false, true),
        ("mixed.rs", &mixed, Utf8, false, true),
        ("bare.rs", &bare, Utf8, false, true),
        ("both.rs", &ambiguous, Utf8, false, false),
        ("bom.rs", &crlf, Utf8, true, false),
        ("gb.rs", &crlf, Gb18030, false, false),
        ("le.rs", &crlf, Utf16Le, true, false),
        ("be.rs", &crlf, Utf16Be, true, false),
    ];
    let ws = TempDirGuard::new("source-views");
    let engine = WorkspaceEngine::new_default();
    let repo = engine.get_or_create_repo(ws.path());
    let root = repo.root();
    let (tx, _rx) = tokio::sync::oneshot::channel();
    let shared = for_fixture(&engine, root, Path::new("lf.rs"), &tx);
    let plain = TreeSitterAstAnalyzer;
    for (name, raw, encoding, bom, reusable) in cases {
        let bytes = encode_text_buffer_strict(raw, encoding, bom, name).unwrap();
        ws.write_bytes(name, &bytes);
        let path = root.join(name);
        let source = engine
            .ast_cache()
            .read_source_canonical(&path, MAX_FILE_BYTES)
            .unwrap();
        assert_eq!(source.raw(), raw);
        assert_eq!(source.version().0.len, bytes.len() as u64);
        assert_eq!(source.normalized(), normalize_crlf_cow(raw));
        if encoding == Gb18030 {
            assert_eq!(bytes.len(), raw.len());
        }
        let imports = source.imports(&shared);
        assert_eq!(&*imports, plain.extract_imports(&path, source.normalized()));
        assert_eq!((imports[0].line, imports[0].end_line), (1, 3));

        let (expected, expected_imports) = plain.extract_calls_and_imports(&path, raw).unwrap();
        let lines = raw.lines().collect::<Vec<_>>();
        let (rev, actual) = parse_file(
            &plain,
            None,
            &path,
            name,
            (raw, None),
            &lines,
            shared.pending(),
        )
        .unwrap();
        assert_eq!(rev, content_rev(raw));
        assert_eq!(actual.digest, sha256_hex(raw.as_bytes()));
        assert_eq!(actual.source_bytes, raw.len());
        assert_eq!(actual.partial, expected.partial);
        assert_eq!(
            serde_json::to_vec(&*actual.functions).unwrap(),
            serde_json::to_vec(&expected.functions).unwrap()
        );
        assert_eq!(&*actual.imports, expected_imports);
        let prefix = lines[3].split_once("call").unwrap().0;
        assert_eq!(actual.utf16_columns[0], Some(prefix.encode_utf16().count()));
        match &actual.imports {
            ParsedImports::Shared(saved) => {
                assert!(reusable && Arc::ptr_eq(saved, &imports), "{name}")
            }
            ParsedImports::Owned(_) => assert!(!reusable, "{name}"),
        }
    }
    let pending = shared.pending().unwrap();
    assert_eq!(
        pending.state.lock().source_bytes,
        lf.len() + crlf.len() + mixed.len() + bare.len()
    );
    let stats = shared.stats.lock();
    assert_eq!((stats.saved, stats.taken, stats.resident_bytes), (4, 4, 0));
}

#[test]
fn crlf_literal_paths_recovery_and_other_grammars_keep_separate_parses() {
    let ws = TempDirGuard::new("source-fallback");
    let engine = WorkspaceEngine::new_default();
    let repo = engine.get_or_create_repo(ws.path());
    let (tx, _rx) = tokio::sync::oneshot::channel();
    for (name, raw) in [
        (
            "path.rs",
            "#[path = \"first\r\nsecond.rs\"]\r\nmod other;\r\n",
        ),
        (
            "parent.rs",
            "#[path = \"first\r\nsecond\"]\r\nmod outer { mod inner; }\r\n",
        ),
        (
            "broken.rs",
            "use crate::lib::run;\r\nfn broken() { run( \r\n",
        ),
        (
            "script.ts",
            "import { run } from './lib';\r\nfunction f() { run(); }\r\n",
        ),
    ] {
        ws.write(name, raw);
        let path = repo.root().join(name);
        let shared = for_fixture(&engine, repo.root(), &path, &tx);
        let source = engine
            .ast_cache()
            .read_source_canonical(&path, MAX_FILE_BYTES)
            .unwrap();
        let imports = source.imports(&shared);
        let plain = TreeSitterAstAnalyzer;
        assert_eq!(&*imports, plain.extract_imports(&path, source.normalized()));
        let (graph, raw_imports) = plain.extract_calls_and_imports(&path, raw).unwrap();
        if matches!(name, "path.rs" | "parent.rs") {
            assert_ne!(&*imports, raw_imports);
        }
        let (_, actual) = parse_file(
            &plain,
            None,
            &path,
            name,
            (raw, None),
            &raw.lines().collect::<Vec<_>>(),
            shared.pending(),
        )
        .unwrap();
        assert_eq!(actual.partial, graph.partial);
        assert_eq!(&*actual.imports, raw_imports);
        assert!(matches!(actual.imports, ParsedImports::Owned(_)));
        assert_eq!(shared.stats.lock().reservations, 0);
    }
}

#[test]
fn indexed_sources_share_only_plain_utf8_and_preserve_multiline_rust_imports() {
    use DetectedEncoding::{Gb18030, Utf8};
    use agyrs_core::workspace::FileChangeStamp;

    let ws = TempDirGuard::new("source-indexed");
    let raw = "pub use crate::\r\n api::{run as exec};\r\n#[core::\r\ntest]\r\nfn skip() { hidden::call(); }\r\n/* 🦀 */ fn f() { exec(); }\r\n";
    let cases = [
        ("regular.rs", Utf8, false, true),
        ("bom.rs", Utf8, true, false),
        ("gb.rs", Gb18030, false, false),
    ];
    for (name, encoding, bom, _) in cases {
        let bytes = encode_text_buffer_strict(raw, encoding, bom, name).unwrap();
        ws.write_bytes(name, &bytes);
    }
    let engine = WorkspaceEngine::new_default();
    let repo = engine.get_or_create_repo(ws.path());
    repo.sync_if_needed(true);
    let cache = engine.ast_cache();
    let (tx, _rx) = tokio::sync::oneshot::channel();
    let shared = for_fixture(&engine, repo.root(), Path::new("regular.rs"), &tx);
    let plain = TreeSitterAstAnalyzer;
    for (name, _, _, reusable) in cases {
        let token = cache.read_token();
        let mut file = {
            let state = repo.read_state();
            state.files[state.path_to_idx[name]].clone()
        };
        // Model an aged read without a wall-clock sleep. The text, decode
        // kind, fingerprint and live handle stamp all come from the fixture.
        file.stamp_stable_at_read = true;
        let live = FileChangeStamp::probe_regular_file(&file.abs_path).unwrap();
        let source = cache.indexed_source(&file, token, live).unwrap();
        assert_eq!(source.raw(), raw);
        assert_eq!(source.is_plain_utf8(), reusable, "{name}");
        let imports = source.imports(&shared);
        assert_eq!(
            &*imports,
            plain.extract_imports(source.path(), source.normalized())
        );
        assert_eq!(imports[0].specifier, "crate::api::run");
        assert_eq!(imports[0].alias.as_deref(), Some("exec"));
        assert_eq!((imports[0].line, imports[0].end_line), (1, 2));
        let taken =
            shared
                .pending()
                .unwrap()
                .take(source.path(), raw.len(), &sha256_hex(raw.as_bytes()));
        assert_eq!(taken.is_some(), reusable, "{name}");
        if let Some((_, _, saved)) = taken {
            assert!(Arc::ptr_eq(&saved, &imports));
        }
    }
}

#[test]
fn crlf_imports_survive_cancellation_deadline_and_exhausted_call_budgets() {
    let ws = TempDirGuard::new("source-budget");
    let raw = "use crate::api::run;\r\nfn f() { run(); }\r\n";
    ws.write("lib.rs", raw);
    let engine = WorkspaceEngine::new_default();
    let repo = engine.get_or_create_repo(ws.path());
    let path = repo.root().join("lib.rs");
    let cache = engine.ast_cache();
    let expected = TreeSitterAstAnalyzer.extract_imports(&path, &normalize_crlf_cow(raw));
    assert_eq!(expected.len(), 1);
    for why in [
        Skip::Deadline,
        Skip::Cancelled,
        Skip::SourceLimit,
        Skip::EntryLimit,
        Skip::SyntaxLimit,
    ] {
        cache.invalidate_path(&path);
        let source = cache.read_source_canonical(&path, MAX_FILE_BYTES).unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut shared = for_fixture(&engine, repo.root(), &path, &tx);
        match why {
            Skip::Deadline => shared.deadline = Instant::now(),
            Skip::Cancelled => drop(rx),
            _ => {
                let pending = shared
                    .eligible(&path, raw, AstBundleRequest::IMPORTS, raw.len() as u64)
                    .unwrap();
                let mut state = pending.state.lock();
                match why {
                    Skip::SourceLimit => state.source_bytes = MAX_BYTES - raw.len() + 1,
                    Skip::EntryLimit => state.entries = MAX_ENTRIES,
                    Skip::SyntaxLimit => state.syntax_bytes = MAX_BYTES,
                    _ => unreachable!(),
                }
            }
        }
        let imports = source.imports(&shared);
        assert_eq!(&*imports, expected);
        let stats = shared.stats.lock();
        assert_eq!(stats.skipped[&why], 1);
        assert_eq!(
            (stats.reservations, stats.traversals, stats.saved),
            (0, 0, 0)
        );
    }
}

#[test]
fn normalized_size_cannot_admit_an_oversized_raw_call_input() {
    let ws = TempDirGuard::new("source-size");
    let mut raw = "mod api;\r\n".to_owned();
    raw.push_str(&" ".repeat(MAX_FILE_BYTES as usize + 1 - raw.len()));
    ws.write("lib.rs", &raw);
    let engine = WorkspaceEngine::new_default();
    let repo = engine.get_or_create_repo(ws.path());
    let path = repo.root().join("lib.rs");
    let (tx, _rx) = tokio::sync::oneshot::channel();
    let shared = for_fixture(&engine, repo.root(), &path, &tx);
    let cache = engine.ast_cache();
    assert!(cache.read_source_canonical(&path, MAX_FILE_BYTES).is_none());
    let source = cache
        .read_source_canonical(&path, MAX_FILE_BYTES + 1)
        .unwrap();
    assert_eq!(source.normalized().len() as u64, MAX_FILE_BYTES);
    assert_eq!(source.imports(&shared)[0].specifier, "api");
    assert_eq!(shared.stats.lock().skipped[&Skip::Oversized], 1);
    assert!(shared.pending().is_none());
}

#[test]
fn equal_length_and_equal_lf_revision_do_not_authorize_a_different_raw_digest_or_root() {
    let ws = TempDirGuard::new("source-identity");
    let other = TempDirGuard::new("other-root");
    let old = "use crate::api::run;\r\nfn call() { run(); }\n";
    let new = "use crate::api::run;\nfn call() { run(); }\r\n";
    assert_eq!(old.len(), new.len());
    assert_eq!(normalize_crlf_cow(old), normalize_crlf_cow(new));
    ws.write("lib.rs", old);
    other.write("lib.rs", old);
    let engine = WorkspaceEngine::new_default();
    let repo = engine.get_or_create_repo(ws.path());
    let second = engine.get_or_create_repo(other.path());
    let path = repo.root().join("lib.rs");
    let (tx, _rx) = tokio::sync::oneshot::channel();
    let shared = for_fixture(&engine, repo.root(), &path, &tx);
    let source = engine
        .ast_cache()
        .read_source_canonical(&path, MAX_FILE_BYTES)
        .unwrap();
    source.imports(&shared);
    let pending = shared.pending().unwrap();
    assert!(
        pending
            .take(
                &second.root().join("lib.rs"),
                old.len(),
                &sha256_hex(old.as_bytes())
            )
            .is_none()
    );
    assert!(
        pending
            .take(&path, new.len(), &sha256_hex(new.as_bytes()))
            .is_none()
    );
    let stats = shared.stats.lock();
    assert_eq!(stats.mismatches[&Skip::Digest], 1);
    assert_eq!((stats.taken, stats.resident_bytes), (0, 0));
}

#[test]
fn dependency_extraction_hands_raw_rust_calls_to_the_ordered_scan() {
    let ws = TempDirGuard::new("source-graph");
    let raw = "mod api;\r\nuse crate::api::run;\r\n/* 🦀 */ fn entry() { run(); }\r\n";
    ws.write("src/lib.rs", raw);
    ws.write("src/api.rs", "pub fn run() {}\r\n");
    let engine = WorkspaceEngine::new_default();
    let repo = engine.get_or_create_repo(ws.path());
    let root = repo.root();
    let path = root.join("src/lib.rs");
    let (tx, _rx) = tokio::sync::oneshot::channel();
    let shared = for_fixture(&engine, root, &path, &tx);
    let deadline = Instant::now() + Duration::from_secs(10);
    let deps = crate::dep_graph::load_full_dep_graph(root, &shared, Some(&engine), deadline);
    assert!(!deps.scan_truncated);
    assert!(deps.forward_edges["src/lib.rs"].contains("src/api.rs"));
    let graph = Scan::prepare_with_pending(
        &[root.to_owned()],
        &TreeSitterAstAnalyzer,
        Some(&engine),
        ScanOptions {
            start_path: Some(&path),
            ..Default::default()
        },
        deadline,
        &|| false,
        shared.pending(),
    )
    .unwrap()
    .finish(None)
    .unwrap();
    assert!(!graph.partial);
    let caller = graph
        .functions
        .iter()
        .find(|f| f.definition.name == "entry")
        .unwrap();
    assert_eq!(graph.sources[caller.file].revision, content_rev(raw));
    assert_eq!(caller.utf16_column0, "/* 🦀 */ fn ".encode_utf16().count());
    let [edge] = caller.outgoing.as_slice() else {
        panic!("expected one call")
    };
    assert_eq!(graph.functions[edge.target].definition.name, "run");
    assert_eq!(edge.line, 3);
    let stats = shared.stats.lock();
    assert_eq!((stats.saved, stats.taken, stats.resident_bytes), (1, 1, 0));
}
