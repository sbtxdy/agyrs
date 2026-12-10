//! AST `enclosing`, `enclosing_role`, and comment/string noise-filtering tests.

use super::{MockAstAnalyzer, TempWorkspace};
use crate::run_batch_search;
use agyrs_core::{AstAnalyzer, NoopAstAnalyzer, ToolRuntimeConfig};
use serde_json::json;
use std::sync::Arc;

#[tokio::test]
async fn exclude_tests_checks_the_same_path_for_external_directory_file_and_nested_cwd() {
    let ws = TempWorkspace::new("test-path-bases");
    let external = TempWorkspace::new("external-test-paths");
    let test_file = external.write_file("tests/fixtures.rs", "fn sentinel() {}\n");
    let tests_dir = test_file.parent().unwrap();
    let engine = agyrs_core::workspace::WorkspaceEngine::global();
    engine
        .get_or_create_repo(&external.root)
        .sync_if_needed(true);
    for (cwd, path) in [
        (ws.root.as_path(), tests_dir),
        (ws.root.as_path(), test_file.as_path()),
        (tests_dir, std::path::Path::new(".")),
        (tests_dir, std::path::Path::new("fixtures.rs")),
    ] {
        for cfg in [
            ToolRuntimeConfig::default(),
            ToolRuntimeConfig::default().with_workspace_engine(Some(engine)),
        ] {
            let output = run_batch_search(
                json!({"queries": [
                    {"type":"text","path":path,"pattern":"sentinel","exclude_tests":true},
                    {"type":"text","path":path,"pattern":"sentinel"},
                    {"type":"glob","path":path,"pattern":"*.rs","exclude_tests":true},
                    {"type":"glob","path":path,"pattern":"*.rs"}
                ]}),
                cwd,
                cfg,
                Arc::new(NoopAstAnalyzer),
            )
            .await;
            assert!(!output.is_error, "{}", output.text);
            let bodies: Vec<_> = output
                .text
                .split("## Query ")
                .skip(1)
                .map(|part| part.split_once('\n').unwrap().1)
                .collect();
            assert!(!bodies[0].contains("fn sentinel"), "{}", output.text);
            assert!(bodies[1].contains("fn sentinel"), "{}", output.text);
            assert!(!bodies[2].contains("fixtures.rs"), "{}", output.text);
            assert!(bodies[3].contains("fixtures.rs"), "{}", output.text);
        }
    }
}

#[tokio::test]
async fn enclosing_uses_outline_provider_and_caches_per_file() {
    let ws = TempWorkspace::new("enclosing");
    ws.write_file(
        "src/lib.rs",
        "const MAGIC: usize = 42;\nfn helper() {\n    let x = MAGIC;\n}\nfn caller() {\n    helper();\n}\n",
    );

    let analyzer = Arc::new(MockAstAnalyzer::new());
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "helper", "enclosing": true },
                { "type": "text", "pattern": "MAGIC", "enclosing": true }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer) as Arc<dyn AstAnalyzer>,
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    assert!(out.text.contains("## Query 1 [text] helper (1 def, 1 ref)"));
    assert!(out.text.contains("[def fn helper L2-L4]"));
    assert!(out.text.contains("[ref in fn caller L5-L7]"));
    assert!(out.text.contains("## Query 2 [text] MAGIC (1 def, 1 ref)"));
    assert!(out.text.contains("[def const MAGIC]"));
    assert!(out.text.contains("[ref in fn helper L2-L4]"));
    assert_eq!(
        analyzer.call_count(),
        1,
        "expected symbol cache reuse across queries"
    );
}

#[tokio::test]
async fn enclosing_role_def_and_ref_filter_with_orphan_context_cleanup() {
    let ws = TempWorkspace::new("enclosing-role");
    ws.write_file(
        "src/lib.rs",
        concat!(
            "let before_def = 1;\n",
            "fn helper() {\n",
            "    let in_def = 2;\n",
            "}\n",
            "let spacer_a = 3;\n",
            "let spacer_b = 4;\n",
            "fn caller() {\n",
            "    let before_ref = 5;\n",
            "    helper();\n",
            "    let after_ref = 6;\n",
            "}\n",
        ),
    );

    let analyzer = Arc::new(MockAstAnalyzer::new());
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "helper", "enclosing_role": "def", "context_lines": 1 },
                { "type": "text", "pattern": "helper", "enclosing_role": "REF", "context_lines": 1 }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer) as Arc<dyn AstAnalyzer>,
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    let mut sections = out.text.split("## Query 2 ");
    let q1 = sections.next().expect("q1 section");
    let q2 = sections.next().expect("q2 section");

    assert!(
        q1.contains("## Query 1 [text] helper (1 def, 0 ref; filtered 1 ref)"),
        "unexpected q1 header:\n{q1}"
    );
    assert!(q1.contains("  1- let before_def = 1;"));
    assert!(q1.contains("  2: [def fn helper L2-L4] fn helper() {"));
    assert!(q1.contains("  3-     let in_def = 2;"));
    assert!(
        !q1.contains("before_ref"),
        "orphan ref context leaked:\n{q1}"
    );
    assert!(!q1.contains("helper();"), "ref line leaked:\n{q1}");
    assert!(
        !q1.contains("after_ref"),
        "orphan ref context leaked:\n{q1}"
    );

    assert!(
        q2.contains("[text] helper (0 def, 1 ref; filtered 1 def)"),
        "unexpected q2 header:\n{q2}"
    );
    assert!(q2.contains("  8-     let before_ref = 5;"));
    assert!(q2.contains("  9: [ref in fn caller L7-L11]     helper();"));
    assert!(q2.contains("  10-     let after_ref = 6;"));
    assert!(
        !q2.contains("before_def"),
        "orphan def context leaked:\n{q2}"
    );
    assert!(!q2.contains("fn helper()"), "def line leaked:\n{q2}");
    assert!(!q2.contains("in_def"), "orphan def context leaked:\n{q2}");
    assert_eq!(analyzer.call_count(), 1, "expected shared symbol cache");
}

#[tokio::test]
async fn exclude_comments_and_strings_independent_and_mixed_lines() {
    let ws = TempWorkspace::new("ast-noise");
    ws.write_file(
        "src/noise.rs",
        concat!(
            "// pure comment foo\n",
            "let msg = \"pure string foo\";\n",
            "let both = \"foo\"; // foo\n",
            "let x = foo(); // foo\n",
            "let s = \"foo\"; foo();\n",
        ),
    );
    ws.write_file(
        "src/mixed_def.rs",
        concat!(
            "/* foo_comment */ fn foo_real() {\n",
            "    let y = 1;\n",
            "}\n",
        ),
    );

    let analyzer = Arc::new(MockAstAnalyzer::new());
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "foo", "path": "src/noise.rs", "exclude_comments": true },
                { "type": "text", "pattern": "foo", "path": "src/noise.rs", "exclude_strings": true },
                { "type": "text", "pattern": "foo", "path": "src/noise.rs", "exclude_comments": true, "exclude_strings": true },
                { "type": "regex", "pattern": "foo_\\w+", "path": "src/mixed_def.rs", "exclude_comments": true, "enclosing_role": "def" }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer) as Arc<dyn AstAnalyzer>,
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    let q1_start = out.text.find("## Query 1 ").expect("q1");
    let q2_start = out.text.find("## Query 2 ").expect("q2");
    let q3_start = out.text.find("## Query 3 ").expect("q3");
    let q4_start = out.text.find("## Query 4 ").expect("q4");
    let q1 = &out.text[q1_start..q2_start];
    let q2 = &out.text[q2_start..q3_start];
    let q3 = &out.text[q3_start..q4_start];
    let q4 = &out.text[q4_start..];

    assert!(q1.contains("(filtered 1 noise)"), "q1:\n{q1}");
    assert!(!q1.contains("pure comment foo"), "q1:\n{q1}");
    assert!(q1.contains("pure string foo"), "q1:\n{q1}");
    assert!(q1.contains("let both = \"foo\"; // foo"), "q1:\n{q1}");
    assert!(q1.contains("let x = foo(); // foo"), "q1:\n{q1}");
    assert!(q1.contains("let s = \"foo\"; foo();"), "q1:\n{q1}");

    assert!(q2.contains("(filtered 1 noise)"), "q2:\n{q2}");
    assert!(q2.contains("pure comment foo"), "q2:\n{q2}");
    assert!(!q2.contains("pure string foo"), "q2:\n{q2}");
    assert!(q2.contains("let both = \"foo\"; // foo"), "q2:\n{q2}");
    assert!(q2.contains("let x = foo(); // foo"), "q2:\n{q2}");
    assert!(q2.contains("let s = \"foo\"; foo();"), "q2:\n{q2}");

    assert!(q3.contains("(filtered 3 noise)"), "q3:\n{q3}");
    assert!(!q3.contains("pure comment foo"), "q3:\n{q3}");
    assert!(!q3.contains("pure string foo"), "q3:\n{q3}");
    assert!(!q3.contains("let both ="), "q3:\n{q3}");
    assert!(q3.contains("let x = foo(); // foo"), "q3:\n{q3}");
    assert!(q3.contains("let s = \"foo\"; foo();"), "q3:\n{q3}");

    assert!(
        q4.contains("(1 def, 0 ref)") && q4.contains("[def fn foo_real L1-L3]"),
        "expected match span to shift from comment to code token:\n{q4}"
    );
    assert_eq!(
        analyzer.noise_call_count(),
        2,
        "expected per-batch noise cache reuse (1 for noise.rs + 1 for mixed_def.rs)"
    );
}

#[tokio::test]
async fn invalid_enclosing_role_returns_clear_error() {
    let ws = TempWorkspace::new("invalid-role");
    ws.write_file("src/a.rs", "fn foo() {}\n");

    let analyzer = Arc::new(NoopAstAnalyzer);
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "foo", "enclosing_role": "invalid" },
                { "type": "text", "pattern": "foo", "enclosing_role": 123 }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;

    assert!(out.is_error, "expected all queries to fail:\n{}", out.text);
    assert!(
        out.text.contains("Invalid enclosing_role 'invalid'"),
        "{}",
        out.text
    );
    assert!(
        out.text
            .contains("Invalid enclosing_role (supported: all, def, ref)"),
        "{}",
        out.text
    );
}

#[tokio::test]
async fn regex_enclosing_role_def_handles_multiple_matches_on_decl_line() {
    let ws = TempWorkspace::new("regex-multi-def");
    ws.write_file(
        "src/multi.rs",
        concat!(
            "/* foo_prefix */ fn foo_target() {\n",
            "    foo_other();\n",
            "}\n",
        ),
    );

    let analyzer = Arc::new(MockAstAnalyzer::new());
    let out = run_batch_search(
        json!({
            "queries": [
                {
                    "type": "regex",
                    "pattern": "foo_\\w+",
                    "path": "src/multi.rs",
                    "enclosing_role": "def"
                }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    assert!(
        out.text.contains("(1 def, 0 ref; filtered 1 ref)"),
        "expected declaration line recognized as def despite earlier regex match:\n{}",
        out.text
    );
    assert!(
        out.text.contains("[def fn foo_target L1-L3]"),
        "{}",
        out.text
    );
}

#[test]
fn ast_filter_preserves_matches_when_supported_source_is_unreadable() {
    use crate::ast::ast_filter::{AstBatchFilter, AstCaches};
    use crate::parse::types::{EnclosingRole, SearchLine, SearchQuery, SearchQueryType};

    let ws = TempWorkspace::new("ast-unreadable-def");
    let missing_rs = ws.root.join("src/vanished.rs");

    let mut query = SearchQuery::new(SearchQueryType::Text, "target_fn");
    query.enclosing = true;
    query.enclosing_role = EnclosingRole::Def;

    let mut lines = vec![SearchLine {
        line_number: 1,
        text: "fn target_fn() {}".to_string(),
        is_match: true,
        match_start: Some(3),
        match_end: Some(12),
        extra_match_spans: Vec::new(),
        annotation: None,
        definition: None,
    }];

    let analyzer = MockAstAnalyzer::new();
    let caches = AstCaches::new();
    let filter = AstBatchFilter::new(&query, &analyzer, &caches);
    let (_f_noise, _f_defs, f_refs) = filter.filter_file_lines(&missing_rs, &mut lines, false);

    assert_eq!(
        lines.len(),
        1,
        "unreadable AST source must not drop matches"
    );
    assert_eq!(f_refs, 0);
}

#[tokio::test]
async fn definition_body_uses_matching_revision_and_excludes_test_files_on_all_routes() {
    use agyrs_core::workspace::WorkspaceEngine;
    use std::sync::OnceLock;
    static ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
    let ws = TempWorkspace::new("definition-body");
    let source = format!(
        "fn short() {{\r\n    // 中文\r\n}}\r\nfn long() {{\r\n{}\r\n}}\r\n",
        "// ignored as body\r\n".repeat(16)
    );
    ws.write_file("src/module.rs", &source);
    ws.write_file("tests/integration.rs", "fn short() {\n}\n");
    let rev = agyrs_core::rev::content_rev(&source.replace("\r\n", "\n"));
    let cases = json!([
        {"type":"text","pattern":"short","definition_body":true,"exclude_tests":true},
        {"type":"regex","pattern":"long","path":"src/module.rs","definition_body":true},
        {"type":"text","pattern":"short","exclude_tests":false},
        {"type":"glob","pattern":"*.rs","exclude_tests":true}
    ]);
    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(MockAstAnalyzer::new());
    let cold = run_batch_search(
        json!({"queries":cases}),
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    let hot = run_batch_search(
        json!({"queries":cases}),
        &ws.root,
        ToolRuntimeConfig::default()
            .with_workspace_engine(Some(ENGINE.get_or_init(WorkspaceEngine::new_default))),
        analyzer,
    )
    .await;
    assert_eq!(cold.text, hot.text);
    assert!(!hot.is_error, "{}", hot.text);
    let sections: Vec<_> = hot.text.split("## Query ").skip(1).collect();
    assert!(
        sections[0].contains(&format!("[rev:{rev}]\nfn short() {{\n    // 中文\n}}")),
        "{}",
        sections[0]
    );
    assert!(!sections[0].contains("integration.rs"));
    assert!(
        sections[1].contains("read_slices {") && sections[1].contains("\"path\":\"src/module.rs\"")
    );
    assert!(!sections[1].contains("ignored as body"));
    assert!(sections[2].contains("integration.rs") && !sections[2].contains("[rev:"));
    assert!(!sections[3].contains("integration.rs") && sections[3].contains("module.rs"));
}

#[tokio::test]
async fn cold_scan_seeds_handle_fingerprint_before_concurrent_disk_write_and_never_poisons_new_fp()
{
    use crate::ast::AstCaches;
    use crate::decode::decode_bytes_for_search;
    use crate::scan::engine::{RawReadResult, read_file_bytes_bounded};
    use agyrs_core::AstBundleRequest;
    use agyrs_core::encoding::RequestedEncoding;
    use agyrs_core::paths::canonicalize_best_effort;
    use agyrs_core::workspace::{FileFingerprint, WorkspaceEngine};
    use std::path::{Path, PathBuf};
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct MutatingColdAnalyzer {
        inner: MockAstAnalyzer,
        target_abs: PathBuf,
        mutated: AtomicBool,
        new_src: &'static str,
    }

    impl AstAnalyzer for MutatingColdAnalyzer {
        fn is_supported_path(&self, path: &Path) -> bool {
            if path == self.target_abs
                && self
                    .mutated
                    .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
            {
                std::fs::write(&self.target_abs, self.new_src).expect("overwrite target mid-scan");
            }
            self.inner.is_supported_path(path)
        }

        fn extract_symbols(&self, path: &Path, lines: &[&str]) -> Vec<agyrs_core::OutlineSymbol> {
            self.inner.extract_symbols(path, lines)
        }

        fn extract_noise_spans(&self, path: &Path, source: &str) -> Vec<agyrs_core::NoiseSpan> {
            self.inner.extract_noise_spans(path, source)
        }
    }

    static DIRECT_ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
    let direct_engine = DIRECT_ENGINE.get_or_init(WorkspaceEngine::new_default);

    // Part A: Direct read_file_bytes_bounded + seed_arc_and_fingerprint binding invariant.
    let ws_direct = TempWorkspace::new("toctou-direct-seed");
    let direct_abs = ws_direct.write_file("src/direct.rs", "fn old_direct() {}\n");
    let canon_direct = canonicalize_best_effort(&direct_abs);
    let (raw_bytes, read_fp) =
        match read_file_bytes_bounded(&canon_direct, "src/direct.rs", 1024 * 1024) {
            RawReadResult::Bytes(b, fp) => (b, fp),
            _ => panic!("expected RawReadResult::Bytes"),
        };
    let old_text = decode_bytes_for_search(&raw_bytes, "src/direct.rs", RequestedEncoding::Auto)
        .expect("decode old bytes")
        .expect("non-binary");
    let old_arc: Arc<str> = Arc::from(old_text.as_ref());

    // Overwrite on disk with a different length BEFORE seeding/extracting AST.
    let new_direct_src = "fn brand_new_direct_with_different_len() { let x = 42; }\n";
    ws_direct.write_file("src/direct.rs", new_direct_src);
    let new_direct_fp = FileFingerprint::from_path(&canon_direct).expect("new direct fingerprint");
    assert_ne!(read_fp, new_direct_fp);

    let caches = AstCaches::with_workspace_engine(Some(direct_engine));
    let mock_analyzer = MockAstAnalyzer::new();
    caches.seed_arc_and_fingerprint(&canon_direct, RequestedEncoding::Auto, read_fp, old_arc);
    let syms = caches
        .entry(&canon_direct, RequestedEncoding::Auto)
        .symbols(&canon_direct, RequestedEncoding::Auto, &mock_analyzer)
        .expect("extracted symbols for old_fp");
    assert!(
        !syms.is_empty(),
        "expected extracted symbols for old_fp: {syms:?}"
    );
    let req = AstBundleRequest {
        symbols: true,
        noise_spans: false,
        imports: false,
    };
    assert!(
        direct_engine
            .ast_cache()
            .get_cached_bundle(&canon_direct, new_direct_fp, req)
            .is_none(),
        "new fingerprint must never be poisoned by old content"
    );
    let direct_old_cached = direct_engine
        .ast_cache()
        .get_cached_bundle(&canon_direct, read_fp, req)
        .expect("old_fp entry should be cached");
    assert!(
        direct_old_cached
            .symbols
            .as_deref()
            .is_some_and(|s| s.iter().any(|sym| sym.name == "old_direct")),
        "old_fp should retain old_direct"
    );

    // Part B: Full cold/fallback `run_batch_search` (`include_ignored: true`) with mid-scan overwrite.
    static BATCH_ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
    let engine = BATCH_ENGINE.get_or_init(WorkspaceEngine::new_default);

    let ws = TempWorkspace::new("toctou-cold-batch");
    let old_src = "fn old_fn() {\n    let target_needle = 1;\n}\n";
    let new_src =
        "fn updated_fn_after_read() {\n    let target_needle = 999999;\n    let extra = 2;\n}\n";
    let target_abs = ws.write_file("src/target.rs", old_src);
    let canon_target = canonicalize_best_effort(&target_abs);
    let old_fp = FileFingerprint::from_path(&canon_target).expect("old fingerprint");

    let hook = Arc::new(MutatingColdAnalyzer {
        inner: MockAstAnalyzer::new(),
        target_abs: canon_target.clone(),
        mutated: AtomicBool::new(false),
        new_src,
    });
    let hook_analyzer = Arc::clone(&hook);
    let out = run_batch_search(
        json!({
            "queries": [{
                "type": "text",
                "pattern": "target_needle",
                "include_ignored": true,
                "enclosing": true
            }]
        }),
        &ws.root,
        ToolRuntimeConfig::default().with_workspace_engine(Some(engine)),
        hook_analyzer,
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    assert!(
        hook.mutated.load(Ordering::SeqCst),
        "test hook did not fire during cold/fallback scan"
    );
    assert!(
        out.text.contains("old_fn"),
        "cold scan should pair old content with old_fn:\n{}",
        out.text
    );

    let new_fp = FileFingerprint::from_path(&canon_target).expect("new fingerprint");
    assert_ne!(old_fp, new_fp);
    assert!(
        engine
            .ast_cache()
            .get_cached_bundle(&canon_target, new_fp, req)
            .is_none(),
        "cold/fallback scan must not poison new_fp in FileAstCache with old_fn"
    );
    let old_cached = engine
        .ast_cache()
        .get_cached_bundle(&canon_target, old_fp, req)
        .expect("old_fp entry should be cached");
    assert!(
        old_cached
            .symbols
            .as_deref()
            .is_some_and(|s| s.iter().any(|sym| sym.name == "old_fn")),
        "old_fp should retain old_fn"
    );

    // Subsequent search must observe the updated file and updated enclosing symbol.
    let follow_up = run_batch_search(
        json!({
            "queries": [{
                "type": "text",
                "pattern": "target_needle",
                "include_ignored": true,
                "enclosing": true
            }]
        }),
        &ws.root,
        ToolRuntimeConfig::default().with_workspace_engine(Some(engine)),
        Arc::new(MockAstAnalyzer::new()),
    )
    .await;
    assert!(!follow_up.is_error, "{}", follow_up.text);
    assert!(
        follow_up.text.contains("updated_fn_after_read") && !follow_up.text.contains("old_fn"),
        "follow-up search must see updated_fn_after_read:\n{}",
        follow_up.text
    );
}
