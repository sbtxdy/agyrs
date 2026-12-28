//! AST `enclosing`, `enclosing_role`, and comment/string noise-filtering tests.

use super::{MockAstAnalyzer, TempWorkspace};
use crate::run_batch_search;
use agyrs_core::{AstAnalyzer, NoopAstAnalyzer, ToolRuntimeConfig};
use serde_json::json;
use std::sync::Arc;

#[tokio::test]
async fn oversized_ast_requires_an_explicit_single_file_snapshot() {
    use crate::ast::AstCaches;
    use crate::parse::types::DIR_SEARCH_MAX_FILE_BYTES;
    use agyrs_core::encoding::RequestedEncoding;

    let ws = TempWorkspace::new("unseeded-oversized");
    let source = format!(
        "fn needle() {{}}\n//{}",
        "x".repeat(DIR_SEARCH_MAX_FILE_BYTES)
    );
    let path = ws.write_file("huge.rs", &source);
    let encoding = RequestedEncoding::Auto;
    let entry = AstCaches::new().entry(&path, encoding);
    assert!(
        entry
            .symbols(&path, encoding, &MockAstAnalyzer::new())
            .is_none()
    );
    assert!(entry.snapshot().is_none());

    let out = run_batch_search(
        json!({"queries": [
            {"type":"text", "pattern":"needle", "enclosing":true},
            {"type":"text", "pattern":"needle", "path":"huge.rs", "enclosing":true},
            {"type":"text", "pattern":"needle", "path":"huge.rs", "enclosing_role":"def"}
        ]}),
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::new(MockAstAnalyzer::new()),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.contains("1 oversized"), "{}", out.text);
    assert_eq!(
        out.text.matches("[def fn needle").count(),
        2,
        "{}",
        out.text
    );
}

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
    // Workspace-relative `tests/` paths are excluded, whereas ancestor `tests/` directories
    // at or above `cwd` / external `search_root` do not exclude files inside them.
    for (cwd, path, should_exclude) in [
        (external.root.as_path(), std::path::Path::new("tests"), true),
        (
            external.root.as_path(),
            std::path::Path::new("tests/fixtures.rs"),
            true,
        ),
        (ws.root.as_path(), external.root.as_path(), true),
        (ws.root.as_path(), test_file.as_path(), true),
        (ws.root.as_path(), tests_dir, false),
        (tests_dir, std::path::Path::new("."), false),
        (tests_dir, std::path::Path::new("fixtures.rs"), false),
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
                    {"type":"glob","path":path,"pattern":"*.rs"},
                    {"type":"fuzzy","path":path,"pattern":"fixtures","exclude_tests":true}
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
            if should_exclude {
                assert!(!bodies[0].contains("fn sentinel"), "{}", output.text);
                assert!(!bodies[2].contains("fixtures.rs"), "{}", output.text);
                assert!(!bodies[4].contains("fixtures.rs"), "{}", output.text);
            } else {
                assert!(bodies[0].contains("fn sentinel"), "{}", output.text);
                assert!(bodies[2].contains("fixtures.rs"), "{}", output.text);
                assert!(bodies[4].contains("fixtures.rs"), "{}", output.text);
            }
            assert!(bodies[1].contains("fn sentinel"), "{}", output.text);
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
async fn powershell_exclude_strings_keeps_interpolated_code_only() {
    let ws = TempWorkspace::new("ps-interpolation");
    ws.write_file(
        "sync.ps1",
        r#"$stage = "$Path.new.$($Plan.Id)"
$name = "前缀 $Plan"
$root = "${Plan}/child"
$escaped = "`$Plan"
$single = '$($Plan.Id)'
$literal = "Plan $other Plan"
$nested = "$($other.Format('Plan'))"
$here = @"
item $($Plan.Id) / $other
text `$Plan
"@
$raw = @'
item $Plan
'@
$note = "$($other <# Plan #>)"
"#,
    );
    let out = run_batch_search(
        json!({"queries": [
            {"type":"text", "path":"sync.ps1", "pattern":"Plan", "exclude_strings":true},
            {"type":"text", "path":"sync.ps1", "pattern":"Plan", "exclude_strings":true, "exclude_comments":true}
        ]}),
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::new(agyrs_outline::TreeSitterAstAnalyzer),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    let hits = |section: &str| {
        section
            .lines()
            .filter_map(|line| line.trim_start().split_once(':')?.0.parse::<usize>().ok())
            .collect::<Vec<_>>()
    };
    let (strings, both) = out.text.split_once("## Query 2 ").unwrap();
    assert_eq!(hits(strings), [1, 2, 3, 9, 15], "{}", out.text);
    assert_eq!(hits(both), [1, 2, 3, 9], "{}", out.text);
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
    for (index, actual) in [(0, "string"), (1, "number")] {
        assert!(
            out.text
                .contains(&format!("queries[{index}].enclosing_role")),
            "{}",
            out.text
        );
        assert!(
            out.text.contains(&format!(
                "Invalid enclosing_role (supported: all, def, ref). Got {actual}."
            )),
            "{}",
            out.text
        );
    }
    assert!(!out.text.contains("'invalid'"), "{}", out.text);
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
        text: "fn target_fn() {}".into(),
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
        "// 中文 body included\r\n".repeat(80)
    );
    ws.write_file("src/module.rs", &source);
    ws.write_file("tests/integration.rs", "fn short() {\n}\n");
    let rev = agyrs_core::rev::content_rev(&source.replace("\r\n", "\n"));
    let cases = json!([
        {"type":"text","pattern":"short","definition_body":true,"exclude_tests":true},
        {"type":"regex","pattern":"long","path":"src/module.rs","definition_body":true},
        {"type":"text","pattern":"short","exclude_tests":false},
        {"type":"glob","pattern":"*.rs","exclude_tests":true},
        {"type":"text","pattern":"short","enclosing":true,"context_lines":1,"exclude_tests":true},
        {"type":"regex","pattern":"short","enclosing":true,"context_lines":1,"max_results":200},
        {"type":"text","pattern":"short","enclosing":true}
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
        sections[1].contains(&format!("[rev:{rev}]\nfn long() {{"))
            && sections[1].matches("// 中文 body included").count() == 80,
        "{}",
        sections[1]
    );
    assert!(!sections[1].contains("read_slices {"));
    assert!(sections[2].contains("integration.rs") && !sections[2].contains("[rev:"));
    assert!(!sections[3].contains("integration.rs") && sections[3].contains("module.rs"));
    // The file revision already used by paging is valid for contextual hits.
    assert!(
        sections[4].contains(&format!("module.rs [rev:{rev}]")),
        "{}",
        sections[4]
    );
    assert!(
        !sections[5].contains("[rev:"),
        "unpaged query must not invent a rev"
    );
    assert!(!sections[6].contains("[rev:"), "labels alone stay compact");
}

#[tokio::test]
async fn definition_body_honors_remaining_bytes_and_chars_without_partial_bodies() {
    let workspace = TempWorkspace::new("definition-preview-budget");
    let source = format!(
        "fn first() {{\n    // {}\n}}\nfn second() {{\n    // {}\n}}\nfn last() {{\n    // tiny\n}}\n",
        "甲".repeat(400),
        "乙".repeat(400)
    );
    workspace.write_file("lib.rs", &source);
    for (inline_max_bytes, max_chars, expanded) in [
        (1_950, 1_950, false),
        (4_096, 850, false),
        (4_096, 1_400, true),
    ] {
        let output = run_batch_search(
            json!({"max_chars":max_chars, "queries":[{
                "type":"regex", "pattern":"first|second|last", "definition_body":true
            }]}),
            &workspace.root,
            ToolRuntimeConfig {
                inline_max_bytes,
                ..ToolRuntimeConfig::default()
            },
            Arc::new(MockAstAnalyzer::new()),
        )
        .await;
        assert!(!output.is_error, "{}", output.text);
        assert!(output.text.len() <= inline_max_bytes, "{}", output.text);
        assert!(output.text.chars().count() <= max_chars, "{}", output.text);
        assert_eq!(output.text.matches('甲').count(), 400, "{}", output.text);
        assert_eq!(
            output.text.matches('乙').count(),
            if expanded { 400 } else { 0 }
        );
        assert_eq!(
            output.text.contains("read_slices {"),
            !expanded,
            "{}",
            output.text
        );
        assert!(output.text.contains("// tiny"), "{}", output.text);
        if !expanded {
            assert!(output.text.contains("\"start_line\":4"), "{}", output.text);
            assert!(output.text.contains("\"end_line\":6"), "{}", output.text);
        }
    }
}

#[test]
fn batch_ast_pins_each_read_when_equal_fingerprints_have_different_text() {
    use crate::ast::AstCaches;
    use crate::scan::engine::{RawReadResult, read_file_bytes_bounded};
    use agyrs_core::encoding::RequestedEncoding;

    let ws = TempWorkspace::new("ast-shared-versions");
    let path = ws.write_file("same.rs", "fn old() {\n//target();\n  target();\n}\n");
    let mtime = path.metadata().unwrap().modified().unwrap();
    let encoding = RequestedEncoding::Auto;
    let analyzer = MockAstAnalyzer::new();
    let seed = |caches: &AstCaches| {
        // Cold reads without a persistent cache have no change stamp.
        let RawReadResult::Bytes(bytes, version) =
            read_file_bytes_bounded(&path, "same.rs", 1024, None)
        else {
            panic!("read source snapshot");
        };
        let text = String::from_utf8(bytes).unwrap();
        caches.seed_snapshot(&path, encoding, version, Arc::from(text));
        let entry = caches.entry(&path, encoding);
        entry.prefetch_noise_and_symbols(&path, encoding, &analyzer);
        version.fingerprint
    };
    let old = AstCaches::new();
    let peer = old.clone();
    let latest = old.clone();
    let fp = seed(&old);
    assert_eq!(seed(&peer), fp);
    assert_eq!(analyzer.call_count(), 1);
    assert_eq!(analyzer.noise_call_count(), 1);

    ws.write_file("same.rs", "fn new() {\n  target();\n//target();\n}\n");
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    assert_eq!(seed(&latest), fp);
    for (scan, name, comment_line) in [(&latest, "new", 3), (&old, "old", 2), (&peer, "old", 2)] {
        let entry = scan.entry(&path, encoding);
        assert_eq!(
            entry.symbols(&path, encoding, &analyzer).unwrap()[0].name,
            name
        );
        assert_eq!(
            entry.noise_spans(&path, encoding, &analyzer)[0].line,
            comment_line
        );
    }
    assert_eq!(analyzer.call_count(), 2);
    assert_eq!(analyzer.noise_call_count(), 2);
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
            if canonicalize_best_effort(path) == self.target_abs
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

    // Part A: bind the read token, fingerprint and stamp to exactly the same snapshot.
    let ws_direct = TempWorkspace::new("toctou-direct-seed");
    let direct_abs = ws_direct.write_file("src/direct.rs", "fn old_direct() {}\n");
    let canon_direct = canonicalize_best_effort(&direct_abs);
    let (raw_bytes, version) = match read_file_bytes_bounded(
        &canon_direct,
        "src/direct.rs",
        1024 * 1024,
        Some(direct_engine.ast_cache()),
    ) {
        RawReadResult::Bytes(b, version) => (b, version),
        _ => panic!("expected RawReadResult::Bytes"),
    };
    let read_fp = version.fingerprint;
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
    caches.seed_snapshot(&canon_direct, RequestedEncoding::Auto, version, old_arc);
    let syms = caches
        .entry(&canon_direct, RequestedEncoding::Auto)
        .symbols(&canon_direct, RequestedEncoding::Auto, &mock_analyzer)
        .expect("extracted symbols for old_fp");
    assert!(
        syms.iter().any(|sym| sym.name == "old_direct"),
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
    assert!(
        direct_engine
            .ast_cache()
            .get_cached_bundle(&canon_direct, read_fp, req)
            .is_none(),
        "a superseded direct read must stay local to this query"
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
    assert!(
        engine
            .ast_cache()
            .get_cached_bundle(&canon_target, old_fp, req)
            .is_none(),
        "a superseded cold read must stay local to this query"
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

#[tokio::test]
async fn exclude_tests_ignores_ancestor_tests_dir_outside_workspace_across_routes() {
    use agyrs_core::workspace::WorkspaceEngine;
    use std::sync::OnceLock;

    static ANCESTOR_ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
    let engine = ANCESTOR_ENGINE.get_or_init(WorkspaceEngine::new_default);

    let parent = TempWorkspace::new("ancestor-tests-parent");
    parent.write_file(
        "tests/my-app/src/lib.rs",
        "pub fn ancestor_prod_needle() {}\n",
    );
    parent.write_file(
        "tests/my-app/src/app.ts",
        "export function ancestor_prod_needle() {}\n",
    );
    parent.write_file(
        "tests/my-app/tests/unit.rs",
        "fn ancestor_prod_needle() {}\n",
    );
    let app_root = parent.root.join("tests/my-app");

    // Pre-warm the parent repo so `file.rel_posix` starts with `tests/my-app/...` while `cwd` is `app_root`.
    engine.get_or_create_repo(&parent.root).sync_if_needed(true);

    let queries = json!({
        "queries": [
            { "type": "text", "pattern": "ancestor_prod_needle", "exclude_tests": true },
            { "type": "regex", "pattern": "ancestor_prod_\\w+", "exclude_tests": true },
            { "type": "text", "path": "src/lib.rs", "pattern": "ancestor_prod_needle", "exclude_tests": true },
            { "type": "text", "path": "src/app.ts", "pattern": "ancestor_prod_needle", "exclude_tests": true },
            { "type": "text", "path": "tests/unit.rs", "pattern": "ancestor_prod_needle", "exclude_tests": true },
            { "type": "glob", "pattern": "**/*", "exclude_tests": true },
            { "type": "fuzzy", "pattern": "lib", "exclude_tests": true },
            { "type": "fuzzy", "pattern": "app", "exclude_tests": true },
            { "type": "fuzzy", "pattern": "unit", "exclude_tests": true },
            { "type": "fuzzy", "path": "src/lib.rs", "pattern": "lib", "exclude_tests": true },
            { "type": "fuzzy", "path": "tests/unit.rs", "pattern": "unit", "exclude_tests": true }
        ]
    });

    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(NoopAstAnalyzer);
    let cold = run_batch_search(
        queries.clone(),
        &app_root,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    let hot = run_batch_search(
        queries,
        &app_root,
        ToolRuntimeConfig::default().with_workspace_engine(Some(engine)),
        analyzer,
    )
    .await;

    assert!(!cold.is_error, "cold error:\n{}", cold.text);
    assert!(!hot.is_error, "hot error:\n{}", hot.text);
    assert_eq!(
        cold.text, hot.text,
        "cold/hot mismatch under ancestor tests/"
    );

    let bodies: Vec<_> = hot
        .text
        .split("## Query ")
        .skip(1)
        .map(|part| part.split_once('\n').unwrap().1)
        .collect();
    for idx in [0, 1, 5] {
        assert!(
            bodies[idx].contains("src/lib.rs") && bodies[idx].contains("src/app.ts"),
            "query {} missed prod files:\n{}",
            idx + 1,
            bodies[idx]
        );
        assert!(
            !bodies[idx].contains("tests/unit.rs"),
            "query {} leaked repo test file:\n{}",
            idx + 1,
            bodies[idx]
        );
    }
    assert!(bodies[2].contains("src/lib.rs") && bodies[2].contains("ancestor_prod_needle"));
    assert!(bodies[3].contains("src/app.ts") && bodies[3].contains("ancestor_prod_needle"));
    assert!(!bodies[4].contains("ancestor_prod_needle"), "{}", bodies[4]);
    assert!(bodies[6].contains("src/lib.rs"), "{}", bodies[6]);
    assert!(bodies[7].contains("src/app.ts"), "{}", bodies[7]);
    assert!(!bodies[8].contains("tests/unit.rs"), "{}", bodies[8]);
    assert!(bodies[9].contains("src/lib.rs"), "{}", bodies[9]);
    assert!(!bodies[10].contains("tests/unit.rs"), "{}", bodies[10]);

    // Explicitly verify direct `indexed_fuzzy` hits the warm repo and uses `rel_from_search`.
    let budget = crate::parse::types::QueryBudget::from_timeout_secs(10);
    for (pat, expect_hit) in [("lib", true), ("app", true), ("unit", false)] {
        let mut q = crate::SearchQuery::new(crate::SearchQueryType::Fuzzy, pat);
        q.exclude_tests = true;
        let out = crate::scan::indexed::try_run_indexed_fuzzy(
            &q, &app_root, &app_root, &budget, engine, None, None,
        )
        .expect("indexed_fuzzy should hit pre-warmed parent repo")
        .expect("indexed_fuzzy ok")
        .text;
        if expect_hit {
            assert!(out.contains("src/"), "expected prod hit for {pat}: {out}");
        } else {
            assert!(!out.contains("unit.rs"), "expected unit.rs excluded: {out}");
        }
    }
}

#[tokio::test]
async fn definition_body_dedups_same_definition_and_preserves_large_match_snippet() {
    use crate::ast::AstCaches;
    use crate::ast::enclosing::attach_definition_previews;
    use crate::parse::types::{
        EnclosingTag, FileMatches, SearchLine, SearchQuery, SearchQueryType, TextCost,
        TextSearchResult,
    };
    use crate::render::format::format_annotated_line;
    use agyrs_core::encoding::RequestedEncoding;

    let ws = TempWorkspace::new("definition-body-dedup");
    let short_src = concat!(
        "fn short_fn() {\n",
        "    let a = short_fn;\n",
        "    let b = short_fn;\n",
        "    let c = short_fn;\n",
        "}\n",
    );
    let large_sig = "fn large_fn_with_long_signature(param_0123456789_abcdefghijklmnopqrstuvwxyz_padding: usize) {";
    let large_body = format!(
        "{large_sig}\n{}    let hit = large_fn_with_long_signature;\n}}\n",
        format!("    // pad line{}\n", "x".repeat(1_000)).repeat(14)
    );
    let full_src = format!("{short_src}{large_body}");
    ws.write_file("src/dedup.rs", &full_src);

    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(MockAstAnalyzer::new());
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "short_fn", "definition_body": true },
                { "type": "text", "pattern": "large_fn_with_long_signature", "definition_body": true, "max_line_chars": 80 }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    let sections: Vec<_> = out.text.split("## Query ").skip(1).collect();

    // Short function with 4 hits expands body once; the 3 subsequent hits render normally.
    assert_eq!(
        sections[0].matches("[rev:").count(),
        1,
        "expected single definition body expansion:\n{}",
        sections[0]
    );
    assert!(
        sections[0].contains("  2: [ref in fn short_fn L1-L5]     let a = short_fn;")
            && sections[0].contains("  3: [ref in fn short_fn L1-L5]     let b = short_fn;")
            && sections[0].contains("  4: [ref in fn short_fn L1-L5]     let c = short_fn;"),
        "expected remaining 3 hits as normal lines:\n{}",
        sections[0]
    );

    // Large function preserves matched line snippet alongside `read_slices {...}` once.
    assert_eq!(
        sections[1].matches("read_slices {").count(),
        1,
        "expected single read_slices pointer for large fn:\n{}",
        sections[1]
    );
    assert!(
        sections[1].contains("fn large_fn_with_long_signature")
            && sections[1].contains(" — read_slices {")
            && !sections[1].contains("// pad line"),
        "expected matched line snippet + read_slices pointer without body dump:\n{}",
        sections[1]
    );
    assert!(
        sections[1].contains("[ref in fn large_fn_with_long_signature"),
        "expected second match inside large fn as normal ref line:\n{}",
        sections[1]
    );

    // Direct dedup verification when multiple matched lines share the exact same `Def` span.
    let direct_abs = ws.root.join("src/dedup.rs");
    let caches = AstCaches::new();
    caches.seed_source(&direct_abs, RequestedEncoding::Auto, &full_src);
    let make_def_line = |ln: usize, text: &str, name: &str, start: usize, end: usize| {
        let mut line =
            SearchLine::matched(ln, text.into(), Some((0, text.len().min(8))), Vec::new());
        line.annotation = Some(EnclosingTag::Def {
            kind: "fn".to_string(),
            name: name.to_string(),
            start_line: start,
            end_line: end,
            signature: None,
        });
        line
    };
    let mut res = TextSearchResult {
        files: vec![FileMatches {
            file: "src/dedup.rs".to_string(),
            source_rev: String::new(),
            abs_path: direct_abs,
            lines: vec![
                make_def_line(4, "    let c = short_fn;", "short_fn", 1, 5),
                make_def_line(1, "fn short_fn() {", "short_fn", 1, 5),
                make_def_line(3, "    let b = short_fn;", "short_fn", 1, 5),
                make_def_line(2, "    let a = short_fn;", "short_fn", 1, 5),
                make_def_line(
                    20,
                    "    let hit = large_fn_with_long_signature_0123456789;",
                    "large_fn",
                    6,
                    21,
                ),
                make_def_line(6, large_sig, "large_fn", 6, 21),
                make_def_line(10, "    // hit inside large", "large_fn", 6, 21),
            ],
            count: 7,
        }],
        total_matches: 7,
        ..TextSearchResult::default()
    };
    let mut query = SearchQuery::new(SearchQueryType::Text, "fn");
    query.definition_body = true;
    attach_definition_previews(
        &query,
        &mut res,
        &caches,
        "",
        TextCost {
            chars: 1_024,
            bytes: 1_024,
        },
    );

    let file = &res.files[0];
    let def_lines: Vec<usize> = file
        .lines
        .iter()
        .filter(|l| l.definition.is_some())
        .map(|l| l.line_number)
        .collect();
    assert_eq!(
        def_lines,
        vec![1, 6],
        "only first matched line per definition span should attach preview"
    );

    let rendered: Vec<String> = file
        .lines
        .iter()
        .map(|l| format_annotated_line(l, 80))
        .collect();
    let joined = rendered.join("\n");
    assert_eq!(joined.matches("[rev:").count(), 1, "{joined}");
    assert_eq!(joined.matches("read_slices {").count(), 1, "{joined}");
    assert!(
        !rendered[0].contains("[rev:") && rendered[0].contains("let c = short_fn;"),
        "{}",
        rendered[0]
    );
    assert!(
        !rendered[2].contains("[rev:") && rendered[2].contains("let b = short_fn;"),
        "{}",
        rendered[2]
    );
    assert!(
        !rendered[3].contains("[rev:") && rendered[3].contains("let a = short_fn;"),
        "{}",
        rendered[3]
    );
    assert!(
        rendered[5].contains("fn large_fn_with_long_signature")
            && rendered[5].contains(" — read_slices {"),
        "{}",
        rendered[5]
    );
    assert!(
        !rendered[4].contains("read_slices {") && !rendered[6].contains("read_slices {"),
        "{joined}"
    );
}
