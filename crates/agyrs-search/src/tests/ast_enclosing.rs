//! AST `enclosing`, `enclosing_role`, and comment/string noise-filtering tests.

use super::{MockAstAnalyzer, TempWorkspace};
use crate::{SearchRuntimeConfig, run_batch_search};
use agyrs_core::{AstAnalyzer, NoopAstAnalyzer};
use serde_json::json;
use std::sync::Arc;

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
        SearchRuntimeConfig::default(),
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
        SearchRuntimeConfig::default(),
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
        SearchRuntimeConfig::default(),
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
        SearchRuntimeConfig::default(),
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
        SearchRuntimeConfig::default(),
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
    }];

    let analyzer = MockAstAnalyzer::new();
    let caches = AstCaches::new();
    let filter = AstBatchFilter::new(&query, &analyzer, &caches);
    let (_f_noise, _f_defs, f_refs) = filter.filter_file_lines(&missing_rs, &mut lines);

    assert_eq!(
        lines.len(),
        1,
        "unreadable AST source must not drop matches"
    );
    assert_eq!(f_refs, 0);
}
