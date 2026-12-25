//! Text/regex search semantics, encodings, JSON parsing resilience, and typed request tests.

use super::{MockAstAnalyzer, TempWorkspace};
use crate::{
    BatchSearchRequest, EnclosingRole, MAX_QUERIES_PER_CALL, SearchQuery, SearchQueryType,
    run_batch_search, run_batch_search_request,
};
use agyrs_core::encoding::{DetectedEncoding, encode_text_buffer};
use agyrs_core::{AstAnalyzer, NoopAstAnalyzer, ToolRuntimeConfig};
use serde_json::json;
use std::sync::Arc;

#[tokio::test]
async fn text_regex_modes_context_and_file_type() {
    let ws = TempWorkspace::new("text-regex");
    ws.write_file(
        "src/app.ts",
        "line1\nconst Target = 1;\nline3\nline4\nconst target = 2;\nline6\n",
    );
    ws.write_file("src/readme.md", "Target in markdown\n");

    let analyzer = Arc::new(NoopAstAnalyzer);
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "Target", "file_type": "ts", "context_lines": 1 },
                { "type": "text", "pattern": "Target", "case_sensitive": false, "output_mode": "count", "file_type": "ts" },
                { "type": "regex", "pattern": "const\\s+[Tt]arget", "output_mode": "files_with_matches" },
                { "type": "regex", "pattern": "[Tt]arget", "output_mode": "summary" }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    assert!(out.text.contains("## Query 1 [text] Target"));
    assert!(out.text.contains("[lexical]"));
    assert!(out.text.contains("src/app.ts"));
    assert!(out.text.contains("  1- line1"));
    assert!(out.text.contains("  2: const Target = 1;"));
    assert!(out.text.contains("  3- line3"));
    assert!(!out.text.contains("  5: const target = 2;"));
    assert!(out.text.contains("src/app.ts: 2 matching lines"));
    assert!(out.text.contains("Total: 3 matches across 2 files"));
    assert!(out.text.contains("Top dirs:"));
    assert!(out.text.contains("Top files:"));
}

#[tokio::test]
async fn multiline_and_word_boundary_semantics() {
    let ws = TempWorkspace::new("multi-wb");
    ws.write_file(
        "src/code.js",
        "const foobar = 1;\nconst $foo = 2;\nconst x = foo + 3;\nfn_start(\n  arg_val\n);\nbar\nfoo_end\nfn_start(\n  arg_value_suffix\n);\n",
    );

    let analyzer = Arc::new(NoopAstAnalyzer);
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "foo", "word_boundary": true },
                { "type": "regex", "pattern": "fn_start\\(\\s*arg_val", "multiline": true, "word_boundary": true },
                { "type": "regex", "pattern": "fo|foo|^bar$", "word_boundary": true }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;

    assert!(
        !out.is_error && !out.text.contains("[partial"),
        "{}",
        out.text
    );
    assert!(out.text.contains("  3: const x = foo + 3;"));
    assert!(!out.text.contains("foobar"));
    assert!(!out.text.contains("$foo"));
    assert!(out.text.contains("  4: fn_start("));
    assert!(out.text.contains("  5:   arg_val"));
    let regex_section = out.text.split("## Query 3 ").nth(1).expect("third query");
    assert!(
        regex_section.contains("  3: const x = foo + 3;"),
        "{regex_section}"
    );
    assert!(regex_section.contains("  7: bar"), "{regex_section}");
    assert!(!out.text.contains("foo_end") && !out.text.contains("arg_value_suffix"));
}

#[test]
fn regex_words_reuse_delimiters_and_advance_empty_utf8_matches() {
    use crate::pattern::SpanRegex;
    for (pattern, text, expected) in [
        (r"foo|foobar", "foo,foobar;$foo", vec![(0, 3), (4, 10)]),
        (r"\+", "+++", vec![(0, 1), (1, 2), (2, 3)]),
        (r"(?:)", "字+", vec![(0, 0), (3, 3), (4, 4)]),
        (r"^K$", "K", vec![(0, 3)]),
        ("foo", "Kfoo", vec![(3, 6)]),
    ] {
        let mut query = SearchQuery::new(SearchQueryType::Regex, pattern);
        query.word_boundary = true;
        query.case_sensitive = false;
        let re = SpanRegex::compile(&query).expect("compile word pattern");
        assert_eq!(
            re.spans(text).collect::<Vec<_>>(),
            expected,
            "{pattern:?} in {text:?}"
        );
    }
}

#[tokio::test]
async fn regex_words_keep_inner_spans_for_counts_and_ast_filters() {
    let ws = TempWorkspace::new("regex-word-spans");
    ws.write_file(
        "src/app.rs",
        "/* foobar */ $foo;\n/* foobar */ foobar();\nfn foobar() {}\n",
    );
    let out = run_batch_search(json!({ "queries": [
        { "type": "regex", "pattern": "(?x) foo | foobar # choices", "word_boundary": true, "exclude_comments": true, "output_mode":"summary" },
        { "type": "regex", "pattern": "foo|foobar", "word_boundary": true, "enclosing_role":"def" },
        { "type": "regex", "pattern": "foo|foobar", "word_boundary": true, "output_mode":"count", "multiline":true }
    ]}), &ws.root, ToolRuntimeConfig::default(), Arc::new(MockAstAnalyzer::new())).await;
    assert!(
        !out.is_error && !out.text.contains("[partial"),
        "{}",
        out.text
    );
    assert!(
        out.text.contains("Total: 2 matches across 1 files"),
        "{}",
        out.text
    );
    assert!(
        out.text.contains("[def fn foobar] fn foobar() {}"),
        "{}",
        out.text
    );
    let multiline = out.text.split("## Query 3 ").nth(1).expect("third query");
    assert!(multiline.contains("app.rs: 4"), "{multiline}");
}

#[tokio::test]
async fn encoding_utf16_bom_and_gb18030() {
    let ws = TempWorkspace::new("encodings");
    let utf16_text = "alpha\n你好 UTF16LE 命中\nomega\n";
    let utf16_bytes = encode_text_buffer(utf16_text, DetectedEncoding::Utf16Le, true);
    ws.write_bytes("docs/utf16.txt", &utf16_bytes);

    let gb_text = "GB18030 中文关键字\n第二行\n";
    let gb_bytes = encode_text_buffer(gb_text, DetectedEncoding::Gb18030, false);
    ws.write_bytes("docs/legacy.txt", &gb_bytes);

    let analyzer = Arc::new(NoopAstAnalyzer);
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "UTF16LE" },
                { "type": "text", "pattern": "中文关键字" },
                { "type": "text", "pattern": "中文关键字", "encoding": "gb18030" },
                { "type": "text", "pattern": "UTF16LE", "encoding": "utf-8" },
                { "type": "glob", "pattern": "docs/utf16.txt", "with_stats": true }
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
    let q5_start = out.text.find("## Query 5 ").expect("q5");
    let q1 = &out.text[q1_start..q2_start];
    let q2 = &out.text[q2_start..q3_start];
    let q3 = &out.text[q3_start..q4_start];
    let q4 = &out.text[q4_start..q5_start];
    let q5 = &out.text[q5_start..];

    assert!(
        q1.contains("docs/utf16.txt") && q1.contains("你好 UTF16LE 命中"),
        "q1:\n{q1}"
    );
    assert!(
        !q1.contains("skipped 1 non-UTF-8 file") && !q1.contains("[incomplete scan:"),
        "auto mode should decode GB18030 without skipping:\n{q1}"
    );
    assert!(
        q2.contains("docs/legacy.txt") && q2.contains("GB18030 中文关键字"),
        "auto mode should match GB18030 Chinese directly:\n{q2}"
    );
    assert!(
        q3.contains("docs/legacy.txt") && q3.contains("GB18030 中文关键字"),
        "explicit gb18030 should match legacy file:\n{q3}"
    );
    assert!(
        q4.contains("docs/utf16.txt") && q4.contains("skipped 1 non-UTF-8 file"),
        "explicit utf-8 should still report non-UTF-8 skip:\n{q4}"
    );
    assert!(q5.contains("docs/utf16.txt (3 lines, "), "q5:\n{q5}");
}

#[tokio::test]
async fn orphan_context_prevented_and_utf16be_supported() {
    let ws = TempWorkspace::new("orphan-utf16be");
    ws.write_file(
        "src/ctx.txt",
        "l1\nl2\nhit_one\nl4\nl5\nl6\nl7\nl8\nhit_two\nl10\n",
    );
    let be_bytes = encode_text_buffer(
        "first\nUTF16BE_TOKEN\nlast\n",
        DetectedEncoding::Utf16Be,
        true,
    );
    ws.write_bytes("src/be.txt", &be_bytes);

    let analyzer = Arc::new(NoopAstAnalyzer);
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "hit_", "path": "src/ctx.txt", "context_lines": 1, "max_results": 1 },
                { "type": "text", "pattern": "UTF16BE_TOKEN" }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;

    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.contains("  2- l2"));
    assert!(out.text.contains("  3: hit_one"));
    assert!(out.text.contains("  4- l4"));
    assert!(
        !out.text.contains("  8- l8"),
        "orphan before-context leaked:\n{}",
        out.text
    );
    assert!(!out.text.contains("hit_two"));
    assert!(out.text.contains("src/be.txt"));
    assert!(out.text.contains("UTF16BE_TOKEN"));
}

#[tokio::test]
async fn corrupted_args_and_stringified_queries() {
    let ws = TempWorkspace::new("corrupted");
    ws.write_file("a.txt", "hello world\n");
    let analyzer = Arc::new(NoopAstAnalyzer);

    for bad in [
        json!({ "queries": true }),
        json!({ "queries": "null" }),
        json!({ "queries": [true] }),
        json!({ "queries": [null] }),
    ] {
        let out = run_batch_search(
            bad,
            &ws.root,
            ToolRuntimeConfig::default(),
            Arc::clone(&analyzer) as Arc<dyn AstAnalyzer>,
        )
        .await;
        assert!(out.is_error);
        assert!(
            out.text
                .contains("nested argument serialization corruption detected in call_mcp_tool"),
            "missing corruption diagnostic: {}",
            out.text
        );
    }

    let ok_stringified = run_batch_search(
        json!({ "queries": r#"[{"type":"text","pattern":"hello"}]"# }),
        &ws.root,
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(!ok_stringified.is_error, "{}", ok_stringified.text);
    assert!(ok_stringified.text.contains("hello world"));
}

#[tokio::test]
async fn typed_batch_search_request_executes_normalizes_and_clamps() {
    let ws = TempWorkspace::new("typed-req-ok");
    ws.write_file(
        "src/lib.rs",
        concat!(
            "// helper in comment\n",
            "fn helper() {\n",
            "    let a = 1;\n",
            "}\n",
            "fn caller() {\n",
            "    helper();\n",
            "    helper();\n",
            "}\n",
        ),
    );

    let mut q_def = SearchQuery::new(SearchQueryType::Text, "helper");
    q_def.enclosing_role = EnclosingRole::Def;
    q_def.exclude_comments = true;

    let mut q_clamped = SearchQuery::new(SearchQueryType::Text, "helper");
    q_clamped.path = Some(String::new());
    q_clamped.exclude_comments = true;
    q_clamped.max_results = 0; // clamps to MIN_MAX_RESULTS (1)
    q_clamped.context_lines = 99; // clamps to MAX_CONTEXT_LINES
    q_clamped.max_line_chars = 10; // clamps to MIN_MAX_LINE_CHARS

    let analyzer = Arc::new(MockAstAnalyzer::new());
    let out = run_batch_search_request(
        BatchSearchRequest {
            queries: vec![q_def, q_clamped],
            max_chars: Some(4_000),
        },
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer) as Arc<dyn AstAnalyzer>,
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    let mut parts = out.text.split("## Query 2 ");
    let q1 = parts.next().expect("q1");
    let q2 = parts.next().expect("q2");
    assert!(
        q1.contains("## Query 1 [text] helper (1 def, 0 ref; filtered 2 ref, 1 noise)"),
        "q1:\n{q1}"
    );
    assert!(q1.contains("[def fn helper L2-L4]"), "q1:\n{q1}");
    assert!(q2.contains("[truncated at 1 matches]"), "q2:\n{q2}");
    assert_eq!(analyzer.call_count(), 1);
    assert_eq!(analyzer.noise_call_count(), 1);
}

#[tokio::test]
async fn typed_batch_search_request_validates_limits_and_errors() {
    let ws = TempWorkspace::new("typed-req-err");
    ws.write_file("src/a.txt", "hello world\n");
    let analyzer = Arc::new(NoopAstAnalyzer);

    let empty = run_batch_search_request(
        BatchSearchRequest {
            queries: Vec::new(),
            max_chars: None,
        },
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer) as Arc<dyn AstAnalyzer>,
    )
    .await;
    assert!(empty.is_error);
    assert!(empty.text.contains("must be a non-empty array"));

    let too_many = run_batch_search_request(
        BatchSearchRequest {
            queries: vec![SearchQuery::new(SearchQueryType::Text, "x"); MAX_QUERIES_PER_CALL + 1],
            max_chars: None,
        },
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer) as Arc<dyn AstAnalyzer>,
    )
    .await;
    assert!(too_many.is_error);
    assert!(too_many.text.contains("supports at most"));

    let mut regex_word = SearchQuery::new(SearchQueryType::Regex, "hello");
    regex_word.word_boundary = true;
    let partial = run_batch_search_request(
        BatchSearchRequest {
            queries: vec![
                SearchQuery::new(SearchQueryType::Text, "hello"),
                SearchQuery::new(SearchQueryType::Text, ""),
                regex_word,
            ],
            max_chars: None,
        },
        &ws.root,
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(!partial.is_error, "expected partial ok:\n{}", partial.text);
    assert!(partial.text.contains("hello world"));
    assert!(
        partial
            .text
            .contains("Query 'pattern' must be a non-empty string")
    );
    assert!(partial.text.contains("[partial] 1/3 queries failed"));
}

#[tokio::test]
async fn invalid_query_number_preserves_valid_results_without_echoing_the_bad_query() {
    let ws = TempWorkspace::new("bad-query-number");
    ws.write_file("example.txt", "hello world\n");
    let out = run_batch_search(
        json!({
            "toolSummary":"PRIVATE_SUMMARY",
            "queries":[
                {"type":"text", "pattern":"hello", "context_lines":null},
                {"type":"text", "pattern":"PRIVATE_PATTERN", "context_lines":{"token":"PRIVATE_VALUE"}}
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::new(NoopAstAnalyzer),
    )
    .await;

    assert!(
        !out.is_error && out.text.contains("hello world"),
        "{}",
        out.text
    );
    for expected in [
        "[partial] 1/2 queries failed",
        "## Query 2 (queries[1].context_lines)",
        "'context_lines' must be a non-negative integer (got object)",
    ] {
        assert!(out.text.contains(expected), "{}", out.text);
    }
    assert!(!out.text.contains("PRIVATE_"), "{}", out.text);
}

#[test]
fn invalid_query_fields_do_not_echo_payloads() {
    for (key, value) in [
        ("type", json!({"token":"PRIVATE_TYPE"})),
        ("type", json!("PRIVATE_TYPE")),
        ("path", json!({"token":"PRIVATE_PATH"})),
        ("glob", json!(["PRIVATE_GLOB"])),
        ("case_sensitive", json!("PRIVATE_BOOL")),
        ("multiline", json!("PRIVATE_BOOL")),
        ("output_mode", json!("PRIVATE_MODE")),
        ("sort_by", json!("PRIVATE_ORDER")),
        ("encoding", json!("PRIVATE_ENCODING")),
    ] {
        let mut raw = json!({"type":"text", "pattern":"PRIVATE_PATTERN"});
        raw[key] = value;
        let (header, error) =
            crate::parse::parse_indexed_query(1, raw.as_object().unwrap()).unwrap_err();
        assert_eq!(header, format!("## Query 2 (queries[1].{key})"));
        assert!(!error.to_ascii_lowercase().contains("private_"), "{error}");
    }
}

#[tokio::test]
async fn context_lines_accepts_up_to_20_and_clamps_above() {
    let ws = TempWorkspace::new("context-lines-20");
    let mut body = String::new();
    for line_no in 1..=60 {
        if line_no == 30 {
            body.push_str("L30_NEEDLE\n");
        } else {
            body.push_str(&format!("L{line_no:02}_PAD\n"));
        }
    }
    ws.write_file("src/sample.txt", &body);

    let mut q15 = SearchQuery::new(SearchQueryType::Text, "L30_NEEDLE");
    q15.context_lines = 15;
    let mut q99 = SearchQuery::new(SearchQueryType::Text, "L30_NEEDLE");
    q99.context_lines = 99;

    let out = run_batch_search_request(
        BatchSearchRequest {
            queries: vec![q15, q99],
            max_chars: Some(8_000),
        },
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::new(NoopAstAnalyzer),
    )
    .await;
    assert!(!out.is_error, "unexpected error: {}", out.text);

    let mut parts = out.text.split("## Query 2 ");
    let r15 = parts.next().expect("q1");
    let r99 = parts.next().expect("q2");

    assert!(r15.contains("L15_PAD"), "r15:\n{r15}");
    assert!(r15.contains("L45_PAD"), "r15:\n{r15}");
    assert!(!r15.contains("L14_PAD"), "r15:\n{r15}");
    assert!(!r15.contains("L46_PAD"), "r15:\n{r15}");

    assert!(r99.contains("L10_PAD"), "r99:\n{r99}");
    assert!(r99.contains("L50_PAD"), "r99:\n{r99}");
    assert!(!r99.contains("L09_PAD"), "r99:\n{r99}");
    assert!(!r99.contains("L51_PAD"), "r99:\n{r99}");
}

#[tokio::test]
async fn with_stats_rejected_for_text_and_regex_on_json_and_typed_paths() {
    let ws = TempWorkspace::new("with-stats-invalid");
    ws.write_file("src/a.txt", "hello world\n");
    let analyzer = Arc::new(NoopAstAnalyzer);

    let json_err = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "hello", "with_stats": true },
                { "type": "regex", "pattern": "hel+o", "with_stats": true }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer) as Arc<dyn AstAnalyzer>,
    )
    .await;
    assert!(
        json_err.is_error,
        "expected JSON with_stats on text/regex to fail:\n{}",
        json_err.text
    );
    for section in json_err.text.split("## Query ").skip(1) {
        assert!(
            section.contains("with_stats is only supported for type: \"glob\" queries"),
            "missing explicit with_stats error:\n{section}"
        );
    }

    let mut typed_text = SearchQuery::new(SearchQueryType::Text, "hello");
    typed_text.with_stats = true;
    let mut typed_regex = SearchQuery::new(SearchQueryType::Regex, "hel+o");
    typed_regex.with_stats = true;
    let typed_err = run_batch_search_request(
        BatchSearchRequest {
            queries: vec![typed_text, typed_regex],
            max_chars: None,
        },
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer) as Arc<dyn AstAnalyzer>,
    )
    .await;
    assert!(
        typed_err.is_error,
        "expected typed with_stats on text/regex to fail:\n{}",
        typed_err.text
    );
    for section in typed_err.text.split("## Query ").skip(1) {
        assert!(
            section.contains("with_stats is only supported for type: \"glob\" queries"),
            "missing explicit typed with_stats error:\n{section}"
        );
    }

    let ok_glob = run_batch_search(
        json!({
            "queries": [
                { "type": "glob", "pattern": "**/*.txt", "with_stats": true }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(
        !ok_glob.is_error,
        "unexpected glob error:\n{}",
        ok_glob.text
    );
    assert!(
        ok_glob.text.contains("src/a.txt (1 line, "),
        "{}",
        ok_glob.text
    );
}
