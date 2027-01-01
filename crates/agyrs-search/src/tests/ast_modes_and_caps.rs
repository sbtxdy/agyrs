//! AST filter recounting across output modes, candidate pool expansion, and scan caps.

use super::{MockAstAnalyzer, TempWorkspace};
use crate::parse::types::{SearchQuery, SearchQueryType, TextSearchResult};
use crate::render::format::format_text_or_regex_section;
use crate::run_batch_search;
use agyrs_core::workspace::WorkspaceEngine;
use agyrs_core::{AstAnalyzer, ToolRuntimeConfig};
use serde_json::json;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

#[tokio::test]
async fn code_only_reports_lexical_fallback_for_unavailable_filters() {
    let ws = TempWorkspace::new("noise-filter-gap");
    ws.write_file("query.sql", "-- token_for_search\n");
    ws.write_file("unknown.txt", "// token_for_search\n");
    ws.write_file(
        "large.rs",
        &format!("// token_for_search\n{}", " ".repeat(2 << 20)),
    );
    ws.write_file("ok.rs", "fn token_for_search() {}\n");
    for indexed in [false, true] {
        for (path, definition) in [
            ("query.sql", false),
            ("query.sql", true),
            ("unknown.txt", false),
            ("unknown.txt", true),
            ("large.rs", false),
            ("ok.rs", false),
        ] {
            let output = run_batch_search(
                json!({"queries":[{"type":"text", "pattern":"token_for_search", "path":path,
                    "exclude_comments":true, "exclude_strings":true, "definition_body":definition}]}),
                &ws.root,
                ToolRuntimeConfig::default().with_workspace_engine(indexed.then(WorkspaceEngine::global)),
                if path == "unknown.txt" {
                    Arc::new(agyrs_core::NoopAstAnalyzer)
                } else {
                    Arc::new(agyrs_outline::TreeSitterAstAnalyzer)
                },
            ).await;
            assert!(!output.is_error, "{}", output.text);
            let state = output.structured_content.expect("coverage");
            if path == "ok.rs" {
                assert_eq!(state["scan_complete"], true, "{state}");
                assert!(output.text.contains("[static]"), "{}", output.text);
            } else {
                assert_eq!(state["scan_complete"], false, "{state}");
                assert_eq!(state["reasons"], json!(["noise_filter_unavailable"]));
                assert!(
                    output.text.contains("[lexical]") && output.text.contains("filter unavailable"),
                    "{}",
                    output.text
                );
                assert!(!output.text.contains("[static]"), "{}", output.text);
            }
        }
    }
}

#[tokio::test]
async fn ast_filters_recount_in_count_files_with_matches_and_summary_modes() {
    let ws = TempWorkspace::new("ast-summary-modes");
    ws.write_file(
        "src/only_comment.rs",
        "// target in comment only\nlet clean = 1;\n",
    );
    ws.write_file(
        "src/def_and_ref.rs",
        concat!(
            "fn target() {\n",
            "    // target note\n",
            "}\n",
            "fn run() {\n",
            "    target();\n",
            "}\n",
        ),
    );
    ws.write_file(
        "src/only_ref.rs",
        concat!(
            "fn use_it() {\n",
            "    let s = \"target\";\n",
            "    target();\n",
            "}\n",
        ),
    );

    let analyzer = Arc::new(MockAstAnalyzer::new());
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "target", "output_mode": "count", "exclude_comments": true, "exclude_strings": true },
                { "type": "text", "pattern": "target", "output_mode": "files_with_matches", "exclude_comments": true, "exclude_strings": true, "enclosing_role": "def" },
                { "type": "text", "pattern": "target", "output_mode": "summary", "exclude_comments": true, "exclude_strings": true }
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
    let q1 = &out.text[q1_start..q2_start];
    let q2 = &out.text[q2_start..q3_start];
    let q3 = &out.text[q3_start..];

    assert!(q1.contains("(filtered 3 noise)"), "q1:\n{q1}");
    assert!(!q1.contains("only_comment.rs"), "q1:\n{q1}");
    assert!(
        q1.contains("src/def_and_ref.rs: 2 matching lines"),
        "q1:\n{q1}"
    );
    assert!(
        q1.contains("src/only_ref.rs: 1 matching lines"),
        "q1:\n{q1}"
    );

    assert!(
        q2.contains("(1 def, 0 ref; filtered 2 ref, 3 noise)"),
        "q2:\n{q2}"
    );
    assert!(q2.contains("src/def_and_ref.rs"), "q2:\n{q2}");
    assert!(!q2.contains("only_comment.rs"), "q2:\n{q2}");
    assert!(!q2.contains("only_ref.rs"), "q2:\n{q2}");

    assert!(q3.contains("(filtered 3 noise)"), "q3:\n{q3}");
    assert!(q3.contains("Total: 3 matches across 2 files"), "q3:\n{q3}");
}

#[tokio::test]
async fn ast_filter_candidate_pool_expansion_prevents_premature_truncation() {
    let ws = TempWorkspace::new("ast-pool-expand");
    ws.write_file(
        "src/pool.rs",
        concat!(
            "// target_tok 1\n",
            "// target_tok 2\n",
            "// target_tok 3\n",
            "// target_tok 4\n",
            "let first_code = target_tok;\n",
            "let second_code = target_tok;\n",
        ),
    );

    let analyzer = Arc::new(MockAstAnalyzer::new());
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "target_tok", "max_results": 2, "exclude_comments": true }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer) as Arc<dyn AstAnalyzer>,
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    assert!(out.text.contains("(filtered 4 noise)"), "{}", out.text);
    assert!(out.text.contains("first_code"), "{}", out.text);
    assert!(out.text.contains("second_code"), "{}", out.text);
    assert!(!out.text.contains("[truncated"), "{}", out.text);
}

#[tokio::test]
async fn ast_filter_in_loop_reaches_code_past_many_comments_and_rejects_bad_bools() {
    let ws = TempWorkspace::new("ast-cap-and-strict-bool");
    // 6 leading comment matches exceed the old 4x candidate cap when max_results=1;
    // in-loop AST filtering must keep scanning and find the real code match.
    ws.write_file(
        "src/capped.rs",
        concat!(
            "// needle 1\n",
            "// needle 2\n",
            "// needle 3\n",
            "// needle 4\n",
            "// needle 5\n",
            "// needle 6\n",
            "let real = needle;\n",
        ),
    );

    let analyzer = Arc::new(MockAstAnalyzer::new());
    let found = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "needle", "max_results": 1, "exclude_comments": true },
                { "type": "text", "pattern": "needle", "max_results": 1, "output_mode": "summary", "exclude_comments": true }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer) as Arc<dyn AstAnalyzer>,
    )
    .await;
    assert!(!found.is_error, "unexpected error: {}", found.text);
    let mut parts = found.text.split("## Query 2 ");
    let q1 = parts.next().expect("q1");
    let q2 = parts.next().expect("q2");
    assert!(q1.contains("(filtered 6 noise)"), "q1:\n{q1}");
    assert!(q1.contains("let real = needle;"), "q1:\n{q1}");
    assert!(!q1.contains("[truncated"), "q1:\n{q1}");
    assert!(q2.contains("(filtered 6 noise)"), "q2:\n{q2}");
    assert!(q2.contains("Total: 1 matches across 1 files"), "q2:\n{q2}");

    // Discovery-truncated empty result still reports the scan cap notice cleanly.
    let mut q_stub = SearchQuery::new(SearchQueryType::Text, "needle");
    q_stub.exclude_comments = true;
    let section = format_text_or_regex_section(
        &q_stub,
        "## Query 1 [text] needle".to_string(),
        TextSearchResult {
            truncated: true,
            discovery_truncated: true,
            ..TextSearchResult::default()
        },
    );
    assert!(
        section
            .text
            .contains("no matches among scanned candidates before scan cap reached"),
        "expected scan cap notice on truncated empty result:\n{}",
        section.text
    );

    let bad_bool = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "needle", "exclude_comments": 123 },
                { "type": "text", "pattern": "needle", "exclude_strings": "yes" }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(
        bad_bool.is_error,
        "expected strict bool rejection:\n{}",
        bad_bool.text
    );
    assert!(
        bad_bool.text.contains("exclude_comments"),
        "{}",
        bad_bool.text
    );
    assert!(
        bad_bool.text.contains("exclude_strings"),
        "{}",
        bad_bool.text
    );
}

#[tokio::test]
async fn ast_filter_in_loop_finds_definition_past_many_ref_files_across_batches() {
    let ws = TempWorkspace::new("ast-in-loop-batches");
    for i in 0..75 {
        ws.write_file(
            &format!("src/ref_{i:03}.rs"),
            &format!("fn caller_{i:03}() {{\n    target_symbol();\n    target_symbol();\n}}\n"),
        );
    }
    ws.write_file(
        "src/zzz_def.rs",
        concat!(
            "// target_symbol comment\n",
            "fn target_symbol() {\n",
            "    let ok = 1;\n",
            "}\n",
        ),
    );

    let analyzer = Arc::new(MockAstAnalyzer::new());
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "target_symbol", "enclosing_role": "def", "max_results": 2 },
                { "type": "text", "pattern": "target_symbol", "output_mode": "files_with_matches", "enclosing_role": "def", "exclude_comments": true, "max_results": 2 },
                { "type": "text", "pattern": "target_symbol", "output_mode": "count", "enclosing_role": "def", "exclude_comments": true, "max_results": 2 },
                { "type": "text", "pattern": "target_symbol", "output_mode": "summary", "enclosing_role": "def", "exclude_comments": true }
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

    assert!(
        q1.contains("(1 def, 0 ref; filtered 151 ref)"),
        "q1 header:\n{q1}"
    );
    assert!(q1.contains("src/zzz_def.rs"), "q1:\n{q1}");
    assert!(q1.contains("[def fn target_symbol L2-L4]"), "q1:\n{q1}");
    assert!(!q1.contains("ref_000.rs"), "q1 leaked ref:\n{q1}");
    assert!(
        !q1.contains("[truncated"),
        "q1 prematurely truncated:\n{q1}"
    );

    assert!(
        q2.contains("(1 def, 0 ref; filtered 150 ref, 1 noise)"),
        "q2 header:\n{q2}"
    );
    assert!(q2.contains("src/zzz_def.rs"), "q2:\n{q2}");
    assert!(!q2.contains("ref_000.rs"), "q2 leaked ref:\n{q2}");
    assert!(!q2.contains("[truncated"), "q2:\n{q2}");

    assert!(
        q3.contains("(1 def, 0 ref; filtered 150 ref, 1 noise)"),
        "q3 header:\n{q3}"
    );
    assert!(
        q3.contains("src/zzz_def.rs: 1 matching lines [fn target_symbol (1, def)]"),
        "q3:\n{q3}"
    );
    assert!(!q3.contains("[truncated"), "q3:\n{q3}");

    assert!(
        q4.contains("(1 def, 0 ref; filtered 150 ref, 1 noise)"),
        "q4 header:\n{q4}"
    );
    assert!(q4.contains("Total: 1 matches across 1 files"), "q4:\n{q4}");
}

#[tokio::test]
async fn ast_filter_in_loop_respects_mtime_order_and_truncates_on_surviving_matches() {
    let ws = TempWorkspace::new("ast-mtime-surviving");
    ws.write_file("src/a_old_def.rs", "fn probe_fn() {\n    let old = 1;\n}\n");
    std::thread::sleep(Duration::from_millis(30));
    for i in 0..5 {
        ws.write_file(
            &format!("src/m_ref_{i}.rs"),
            "fn caller() {\n    probe_fn();\n}\n",
        );
    }
    std::thread::sleep(Duration::from_millis(30));
    ws.write_file("src/z_new_def.rs", "fn probe_fn() {\n    let new = 2;\n}\n");

    let analyzer = Arc::new(MockAstAnalyzer::new());
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "probe_fn", "enclosing_role": "def", "sort_by": "mtime", "max_results": 1 }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    assert!(
        out.text.contains("src/z_new_def.rs"),
        "expected newest def first:\n{}",
        out.text
    );
    assert!(
        !out.text.contains("src/a_old_def.rs"),
        "older def should be truncated at max_results=1:\n{}",
        out.text
    );
    assert!(
        out.text.contains(
            "[truncated at 1 matches; 2 files total (1 omitted); omitted dirs: src/ (1)]"
        ),
        "expected truncation with total files and omitted dirs because a second surviving def exists:\n{}",
        out.text
    );
}

#[tokio::test]
async fn count_mode_with_enclosing_renders_per_symbol_breakdown() {
    let ws = TempWorkspace::new("count-enclosing");
    ws.write_file(
        "src/def_file.rs",
        concat!(
            "fn needle() {\n",
            "    let x = needle;\n",
            "}\n",
            "fn caller() {\n",
            "    needle();\n",
            "}\n",
        ),
    );
    ws.write_file(
        "src/parser.rs",
        concat!(
            "let top_use = needle;\n",
            "fn parse() {\n",
            "    // needle in comment\n",
            "    let a = needle;\n",
            "    let b = needle;\n",
            "}\n",
            "fn run() {\n",
            "    let c = needle;\n",
            "}\n",
        ),
    );

    let analyzer = Arc::new(MockAstAnalyzer::new());
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "needle", "output_mode": "count", "enclosing": true },
                { "type": "text", "pattern": "needle", "output_mode": "count", "enclosing": true, "exclude_comments": true },
                { "type": "text", "pattern": "needle", "output_mode": "count", "enclosing": true, "max_results": 1 },
                { "type": "text", "pattern": "needle", "output_mode": "count" }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        analyzer,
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

    assert!(
        q1.contains("## Query 1 [text] needle (1 def, 7 ref)"),
        "q1:\n{q1}"
    );
    assert!(
        q1.contains("src/def_file.rs: 3 matching lines [fn needle (2, def), fn caller (1)]"),
        "q1:\n{q1}"
    );
    assert!(
        q1.contains("src/parser.rs: 5 matching lines [fn parse (3), (top-level) (1), fn run (1)]"),
        "q1:\n{q1}"
    );

    assert!(
        q2.contains("## Query 2 [text] needle (1 def, 6 ref; filtered 1 noise)"),
        "q2:\n{q2}"
    );
    assert!(
        q2.contains("src/def_file.rs: 3 matching lines [fn needle (2, def), fn caller (1)]"),
        "q2:\n{q2}"
    );
    assert!(
        q2.contains("src/parser.rs: 4 matching lines [fn parse (2), (top-level) (1), fn run (1)]"),
        "q2:\n{q2}"
    );

    assert!(
        q3.contains("## Query 3 [text] needle (1 def, 2 ref)"),
        "q3:\n{q3}"
    );
    assert!(
        q3.contains("src/def_file.rs: 3 matching lines [fn needle (2, def), fn caller (1)]"),
        "q3:\n{q3}"
    );
    assert!(q3.contains("showing 1 of 2 files"), "q3:\n{q3}");

    assert!(
        q4.contains("src/def_file.rs: 3 matching lines\n"),
        "q4:\n{q4}"
    );
    assert!(
        !q4.contains("[fn needle"),
        "q4 without enclosing should omit symbols:\n{q4}"
    );
}

#[tokio::test]
async fn multiline_ast_enclosing_and_role_count_summary_preserve_true_match_count() {
    let ws = TempWorkspace::new("multiline-ast-count");
    ws.write_file(
        "lib.rs",
        concat!(
            "fn target() {\n",
            "    target(); target();\n",
            "    fn_start(\n",
            "        arg_val\n",
            "    );\n",
            "    let a = \"target\"; let b = target();\n",
            "    let c = target(); let d = \"target\";\n",
            "}\n",
        ),
    );

    let analyzer = Arc::new(MockAstAnalyzer::new());
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "target", "multiline": true, "output_mode": "count" },
                { "type": "text", "pattern": "target", "multiline": true, "output_mode": "count", "enclosing": true },
                { "type": "text", "pattern": "target", "multiline": true, "output_mode": "count", "enclosing_role": "ref" },
                { "type": "text", "pattern": "target", "multiline": true, "output_mode": "summary", "enclosing_role": "ref" },
                { "type": "text", "pattern": "target", "multiline": true, "output_mode": "count", "exclude_strings": true },
                { "type": "regex", "pattern": "fn_start\\(\\s*arg_val", "multiline": true, "output_mode": "count", "enclosing": true },
                { "type": "regex", "pattern": "fn_start\\(\\s*arg_val", "multiline": true, "output_mode": "summary", "enclosing_role": "ref" }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    let mut sections = Vec::with_capacity(7);
    for idx in 1..=7 {
        let start = out
            .text
            .find(&format!("## Query {idx} "))
            .unwrap_or_else(|| panic!("missing Query {idx}:\n{}", out.text));
        let end = out
            .text
            .find(&format!("## Query {} ", idx + 1))
            .unwrap_or(out.text.len());
        sections.push(&out.text[start..end]);
    }

    assert!(
        sections[0].contains("lib.rs: 7 matches"),
        "q1:\n{}",
        sections[0]
    );
    assert!(
        sections[1].contains("(1 def, 6 ref)")
            && sections[1].contains("lib.rs: 7 matches [fn target (7, def)]"),
        "q2:\n{}",
        sections[1]
    );
    assert!(
        sections[2].contains("(0 def, 6 ref; filtered 1 def)")
            && sections[2].contains("lib.rs: 6 matches"),
        "q3:\n{}",
        sections[2]
    );
    assert!(
        sections[3].contains("(0 def, 6 ref; filtered 1 def)")
            && sections[3].contains("Total: 6 matches across 1 files"),
        "q4:\n{}",
        sections[3]
    );
    assert!(
        sections[4].contains("(filtered 2 noise)") && sections[4].contains("lib.rs: 5 matches"),
        "q5:\n{}",
        sections[4]
    );
    assert!(
        sections[5].contains("(0 def, 1 ref)")
            && sections[5].contains("lib.rs: 1 matches [fn target (1)]"),
        "q6:\n{}",
        sections[5]
    );
    assert!(
        sections[6].contains("(0 def, 1 ref)")
            && sections[6].contains("Total: 1 matches across 1 files"),
        "q7:\n{}",
        sections[6]
    );
}

#[tokio::test]
async fn summary_mode_with_enclosing_reports_def_and_ref_counts() {
    static ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();

    let ws = TempWorkspace::new("summary-enclosing");
    ws.write_file(
        "src/alpha.rs",
        concat!(
            "fn target_sym() {\n",
            "    // target_sym in comment\n",
            "    target_sym();\n",
            "}\n",
        ),
    );
    ws.write_file(
        "src/beta.rs",
        concat!(
            "fn caller() {\n",
            "    target_sym(); target_sym();\n",
            "}\n"
        ),
    );

    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(MockAstAnalyzer::new());
    let payload = json!({
        "queries": [
            { "type": "text", "pattern": "target_sym", "output_mode": "summary", "enclosing": true },
            { "type": "text", "pattern": "target_sym", "output_mode": "summary", "enclosing": true, "exclude_comments": true },
            { "type": "text", "pattern": "target_sym", "output_mode": "summary", "enclosing": true, "multiline": true },
            { "type": "text", "pattern": "target_sym", "output_mode": "summary", "enclosing": true, "exclude_comments": true, "multiline": true }
        ]
    });

    let cold = run_batch_search(
        payload.clone(),
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    let engine = ENGINE.get_or_init(WorkspaceEngine::new_default);
    let hot = run_batch_search(
        payload,
        &ws.root,
        ToolRuntimeConfig::default().with_workspace_engine(Some(engine)),
        analyzer,
    )
    .await;

    assert!(!cold.is_error, "cold err: {}", cold.text);
    assert!(!hot.is_error, "hot err: {}", hot.text);
    assert_eq!(hot.text, cold.text, "hot vs cold mismatch");

    let mut sections = Vec::with_capacity(4);
    for idx in 1..=4 {
        let start = cold
            .text
            .find(&format!("## Query {idx} "))
            .unwrap_or_else(|| panic!("missing Query {idx}:\n{}", cold.text));
        let end = cold
            .text
            .find(&format!("## Query {} ", idx + 1))
            .unwrap_or(cold.text.len());
        sections.push(&cold.text[start..end]);
    }

    assert!(
        sections[0].contains("## Query 1 [text] target_sym (1 def, 3 ref)")
            && sections[0].contains("Total: 4 matches across 2 files"),
        "q1:\n{}",
        sections[0]
    );
    assert!(
        sections[1].contains("## Query 2 [text] target_sym (1 def, 2 ref; filtered 1 noise)")
            && sections[1].contains("Total: 3 matches across 2 files"),
        "q2:\n{}",
        sections[1]
    );
    assert!(
        sections[2].contains("## Query 3 [text] target_sym (1 def, 4 ref)")
            && sections[2].contains("Total: 5 matches across 2 files"),
        "q3:\n{}",
        sections[2]
    );
    assert!(
        sections[3].contains("## Query 4 [text] target_sym (1 def, 3 ref; filtered 1 noise)")
            && sections[3].contains("Total: 4 matches across 2 files"),
        "q4:\n{}",
        sections[3]
    );
}

#[tokio::test]
async fn ast_filtered_matches_downgrade_to_context_lines_when_context_lines_nonzero() {
    static ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();

    let ws = TempWorkspace::new("ast-context-downgrade");
    ws.write_file(
        "src/lib.rs",
        concat!(
            "// target_sym in comment before def\n",
            "fn target_sym() {\n",
            "    target_sym();\n",
            "}\n",
            "// target_sym far away\n",
        ),
    );

    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(MockAstAnalyzer::new());
    let payload = json!({
        "queries": [
            { "type": "text", "pattern": "target_sym", "context_lines": 2, "enclosing_role": "def" },
            { "type": "text", "pattern": "target_sym", "context_lines": 2, "exclude_comments": true }
        ]
    });

    let cold = run_batch_search(
        payload.clone(),
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    let engine = ENGINE.get_or_init(WorkspaceEngine::new_default);
    let hot = run_batch_search(
        payload,
        &ws.root,
        ToolRuntimeConfig::default().with_workspace_engine(Some(engine)),
        analyzer,
    )
    .await;

    assert!(!cold.is_error, "cold err: {}", cold.text);
    assert!(!hot.is_error, "hot err: {}", hot.text);
    assert_eq!(hot.text, cold.text, "hot vs cold mismatch");

    let q2_idx = cold.text.find("## Query 2 ").expect("Query 2");
    let q1 = &cold.text[..q2_idx];
    let q2 = &cold.text[q2_idx..];

    assert!(q1.contains("(1 def, 0 ref; filtered 3 ref)"), "q1:\n{q1}");
    assert!(
        q1.contains("2: [def fn target_sym L2-L4] fn target_sym() {")
            && q1.contains("1- // target_sym in comment before def")
            && q1.contains("3-     target_sym();")
            && !q1.contains("5- // target_sym far away"),
        "filtered lines within context_lines must render with `-`, outside trimmed:\n{q1}"
    );

    assert!(q2.contains("(filtered 2 noise)"), "q2:\n{q2}");
    assert!(
        q2.contains("1- // target_sym in comment before def")
            && q2.contains("2: fn target_sym() {")
            && q2.contains("3:     target_sym();")
            && q2.contains("5- // target_sym far away"),
        "exclude_comments must downgrade adjacent comment lines to `-` context:\n{q2}"
    );
}
