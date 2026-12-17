use super::TempWorkspace;
use crate::{run_batch_search, run_batch_search_with_cancel};
use agyrs_core::rev::content_rev;
use agyrs_core::workspace::WorkspaceEngine;
use agyrs_core::{ToolOutput, ToolRuntimeConfig};
use agyrs_outline::TreeSitterAstAnalyzer;
use serde_json::{Value, json};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

async fn run(root: &TempWorkspace, args: Value) -> ToolOutput {
    run_batch_search(
        args,
        &root.root,
        ToolRuntimeConfig::default().with_workspace_engine(Some(WorkspaceEngine::global())),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await
}

fn rows(output: &ToolOutput) -> Vec<Value> {
    assert!(!output.is_error, "{}", output.text);
    assert!(output.text.contains("[static]"), "{}", output.text);
    output
        .text
        .lines()
        .filter(|line| line.starts_with('{'))
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[tokio::test]
async fn structural_ranges_captures_and_paging_bind_the_same_normalized_source() {
    let root = TempWorkspace::new("ast-paging");
    let source = "// pair(a,a)\nconst label = 'pair(b,b)';\npair(猫, 猫); pair(a,b); pair(1,1);\n";
    root.write_file(
        "main.js",
        &format!("\u{feff}{}", source.replace('\n', "\r\n")),
    );
    root.write_file("ignore.py", "pair(a,a)\n");
    root.write_file("main.test.js", "pair(test,test)\n");
    let query = json!({"type":"ast","language":"js","pattern":"pair($X,$X)","max_results":1,"exclude_tests":true});
    let out = run(&root, json!({"queries":[query]})).await;
    let first = rows(&out);
    assert_eq!(first.len(), 1);
    let start = source.find("pair(猫").unwrap();
    assert_eq!(first[0]["path"], "main.js");
    assert_eq!(first[0]["rev"], content_rev(source));
    let id =
        agyrs_core::structural::match_id(&content_rev(source), start..start + "pair(猫, 猫)".len());
    assert_eq!(first[0]["match_id"], id);
    assert_eq!(
        first[0]["range"],
        json!([start, start + "pair(猫, 猫)".len()])
    );
    assert_eq!(first[0]["line"], 3);
    assert_eq!(
        first[0]["captures"]["X"],
        json!({"range":[start+5,start+8],"text":"猫"})
    );
    let args = out.structured_content.unwrap()["cursor"]["arguments"].clone();
    let last = run(&root, args.clone()).await;
    assert_eq!(rows(&last)[0]["captures"]["X"]["text"], "1");
    assert_eq!(last.structured_content.unwrap()["complete"], true);
    root.write_file("main.js", &format!("{source}// stale"));
    let stale = run(&root, args).await;
    assert!(
        stale.is_error && stale.text.contains("expected_rev"),
        "{}",
        stale.text
    );
}

#[tokio::test]
async fn ordered_parallel_ast_pages_match_repeated_scans() {
    let root = TempWorkspace::new("ast-parallel");
    for i in (0..13).rev() {
        root.write_file(&format!("{i:02}.js"), &format!("pair ({i}, {i});\n"));
    }
    root.write_file("ignored.js", "other(1);\n");
    let args =
        json!({"queries":[{"type":"ast","language":"js","pattern":"pair($X,$X)","max_results":3}]});
    for _ in 0..2 {
        let mut page = args.clone();
        let mut all = Vec::new();
        for _ in 0..5 {
            let out = run(&root, page).await;
            all.extend(rows(&out));
            page = out.structured_content.unwrap()["cursor"]["arguments"].clone();
        }
        assert!(page.is_null());
        assert_eq!(all.len(), 13);
        for (index, hit) in all.iter().enumerate() {
            assert_eq!(hit["path"], format!("{index:02}.js"));
        }
    }
}

#[tokio::test]
async fn structural_rejects_invalid_language_syntax_and_non_ast_options() {
    let root = TempWorkspace::new("ast-invalid");
    root.write_file("broken.py", "call(\n");
    let missing = run(&root, json!({"queries":[{"type":"ast","pattern":"foo"}]})).await;
    assert!(missing.is_error && missing.text.contains("explicit language"));
    assert!(missing.text.contains("batch_search schema"));
    for query in [
        json!({"type":"text","language":"js","pattern":"foo"}),
        json!({"type":"ast","language":"xml","pattern":"foo"}),
        json!({"type":"ast","language":"js","pattern":"foo(","path":"."}),
        json!({"type":"ast","language":"js","pattern":"foo($A)","path":"broken.py"}),
        json!({"type":"ast","language":"py","pattern":"foo($A)","path":"broken.py"}),
        json!({"type":"ast","language":"py","pattern":"foo($A)","context_lines":2}),
    ] {
        let out = run(&root, json!({"queries":[query]})).await;
        assert!(out.is_error, "{query}: {}", out.text);
    }
    let query = json!({"type":"ast","language":"py","pattern":"foo($A)"});
    let out = run(&root, json!({"queries":[query]})).await;
    assert!(out.text.contains("[partial]") && out.text.contains("broken.py"));
    assert_eq!(out.structured_content.unwrap()["complete"], false);
    root.write_file("broken.py", "other(3)\n");
    let empty = run(&root, json!({"queries":[query]})).await;
    assert!(rows(&empty).is_empty());
    assert_eq!(empty.structured_content.unwrap()["complete"], true);
}

#[tokio::test]
async fn structural_preserves_hits_across_long_previews_and_invalid_suffixes() {
    let root = TempWorkspace::new("ast-suffix");
    root.write_file("a.py", &format!("test('{}')\ntest(2)\n", "猫".repeat(1000)));
    root.write_file("z.py", "test(\n");
    let args = json!({"queries":[{"type":"ast","language":"py","pattern":"test($V)","max_line_chars":2000,"max_results":1}],"max_chars":500});
    let first = run(&root, args).await;
    assert_eq!(rows(&first)[0]["captures"]["V"]["truncated"], true);
    let args = first.structured_content.unwrap()["cursor"]["arguments"].clone();
    let second = run(&root, args).await;
    assert_eq!(rows(&second)[0]["captures"]["V"]["text"], "2");
    assert!(second.text.contains("[partial]") && second.text.contains("z.py"));
    let state = second.structured_content.unwrap();
    assert_eq!(state["complete"], false);
    assert!(state["remaining"].is_null() && state["cursor"].is_null());
    assert_eq!(state["scan_complete"], false);
}

#[tokio::test]
async fn structural_cancellation_and_budget_page_at_whole_nodes() {
    let root = TempWorkspace::new("ast-budget");
    root.write_file("many.py", &"test('中文')\n".repeat(120));
    let args = json!({"queries":[{"type":"ast","language":"py","pattern":"test($V)","max_results":200}],"max_chars":1200});
    let cancel = CancellationToken::new();
    cancel.cancel();
    let cancelled = run_batch_search_with_cancel(
        args.clone(),
        &root.root,
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
        Some(cancel),
    )
    .await;
    assert!(cancelled.is_error && cancelled.text.contains("cancelled"));
    let out = run(&root, args).await;
    let records = rows(&out);
    assert!(!records.is_empty() && records.len() < 120);
    let args = out.structured_content.unwrap()["cursor"]["arguments"].clone();
    assert_eq!(args["result_offset"], records.len());
    let next = run(&root, args).await;
    assert_eq!(rows(&next)[0]["line"], records.len() + 1);
}

#[tokio::test]
async fn structural_modes_count_nodes_and_limit_files_without_paging_aggregates() {
    let root = TempWorkspace::new("ast-output-modes");
    root.write_file(
        "a.js",
        "collect(collect(1)); collect(2, 3); // collect(false)\n",
    );
    root.write_file("b.js", "collect();\n");
    root.write_file("c.js", "unrelated();\n");
    let args = |mode: &str, limit: usize| {
        json!({"queries":[{
            "type":"ast", "language":"js", "pattern":"collect($$$ARGS)",
            "output_mode":mode, "max_results":limit
        }]})
    };
    let content = run(&root, args("content", 10)).await;
    let records = rows(&content);
    assert_eq!(records.len(), 4);
    assert_eq!(records[2]["captures"]["ARGS"]["text"], "2, 3");
    assert_eq!(records[3]["captures"]["ARGS"]["text"], "");
    for (mode, expected) in [
        ("count", "a.js: 3 matches\nb.js: 1 matches"),
        ("files_with_matches", "a.js\nb.js"),
        ("summary", "Total: 4 matches across 2 files"),
        ("totals", "Total: 4 matches across 2 files"),
    ] {
        let limit = if matches!(mode, "summary" | "totals") {
            1
        } else {
            10
        };
        let query = args(mode, limit);
        let cold = run_batch_search(
            query.clone(),
            &root.root,
            ToolRuntimeConfig::default(),
            Arc::new(TreeSitterAstAnalyzer),
        )
        .await;
        let warm = run(&root, query).await;
        assert!(
            !warm.is_error && warm.text.contains(expected),
            "{}",
            warm.text
        );
        assert_eq!(warm.text, cold.text);
        assert_eq!(warm.text.contains("Top files:"), mode == "summary");
        assert!(!warm.text.contains("captures") && !warm.text.contains("c.js"));
        let state = warm.structured_content.unwrap();
        assert_eq!(state["complete"], true);
        assert!(state["cursor"].is_null());
    }
    for mode in ["count", "files_with_matches"] {
        let out = run(&root, args(mode, 1)).await;
        assert!(
            out.text.contains("a.js") && !out.text.contains("b.js"),
            "{}",
            out.text
        );
        assert!(out.text.contains("[partial]"));
        let state = out.structured_content.unwrap();
        assert_eq!(state["results_omitted"], true);
        assert!(state["cursor"].is_null());
    }
    let mut replay = args("count", 1);
    replay["expected_rev"] = json!("0123456789ab");
    replay["result_offset"] = json!(1);
    assert!(run(&root, replay).await.is_error);
}

#[tokio::test]
async fn structural_cold_group_and_indexed_group_preserve_count_caps_and_filters() {
    let root = TempWorkspace::new("ast-batch-limits");
    root.write_file("many.js", &"repeated(1);\n".repeat(10_001));
    root.write_file("other.js", "other(2);\n");
    let args = json!({"queries":[
        {"type":"ast", "language":"js", "pattern":"repeated($X)", "output_mode":"count"},
        {"type":"ast", "language":"js", "pattern":"repeated($X)", "output_mode":"totals"},
        {"type":"ast", "language":"js", "pattern":"other($_)", "output_mode":"files_with_matches"},
        {"type":"ast", "language":"js", "pattern":"other($_)", "glob":"many.js"}
    ]});
    let cold = run_batch_search(
        args.clone(),
        &root.root,
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    let indexed = run(&root, args).await;
    assert_eq!(cold.text, indexed.text);
    assert!(
        indexed.text.contains("many.js: 10000+ matches"),
        "{}",
        indexed.text
    );
    assert!(
        indexed.text.contains(
            "Total: 10000 matches across 1 file (truncated) (incomplete scan; lower bound)"
        ),
        "{}",
        indexed.text
    );
    assert!(indexed.text.contains("other.js") && indexed.text.contains("(no AST matches)"));
    let state = indexed.structured_content.unwrap();
    assert_eq!(state["scan_complete"], false);
    assert!(
        state["reasons"]
            .as_array()
            .unwrap()
            .contains(&json!("per_file_cap")),
        "{state}"
    );
}

#[tokio::test]
async fn structural_aggregate_limits_still_report_broken_suffixes() {
    let root = TempWorkspace::new("ast-aggregate-suffix");
    root.write_file("a.js", "needle(1);\n");
    root.write_file("b.js", "needle(2);\n");
    for extra in [0, 4] {
        // Cover errors later in the current batch and in subsequent batches.
        for i in 0..extra {
            root.write_file(&format!("c{i}.js"), "other(0);\n");
        }
        root.write_file("z.js", "unrelated(\n");
        for mode in ["count", "files_with_matches"] {
            let args = json!({"queries":[{
                "type":"ast", "language":"js", "pattern":"needle($X)",
                "output_mode":mode, "max_results":1
            }]});
            let out = run(&root, args).await;
            assert!(
                !out.is_error && out.text.contains("[partial]"),
                "{}",
                out.text
            );
            assert!(
                out.text.contains("a.js") && !out.text.contains("b.js"),
                "{}",
                out.text
            );
            assert!(
                out.text.contains("z.js: AST source syntax error"),
                "{}",
                out.text
            );
            let state = out.structured_content.unwrap();
            assert_eq!(state["scan_complete"], false);
            assert_eq!(state["results_omitted"], true);
            let reasons = state["reasons"].as_array().unwrap();
            assert!(reasons.contains(&json!("skipped_files")), "{state}");
            assert!(reasons.contains(&json!("max_results")), "{state}");
            assert!(state["cursor"].is_null());
        }
    }
}

#[tokio::test]
async fn structural_broken_hits_and_trigram_misses_survive_repetition_and_same_size_repairs() {
    let root = TempWorkspace::new("ast-verdict");
    let path = root.write_file("first.js", "alpha(1(;\n");
    let set_time = || {
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();
    };
    set_time();
    root.write_file("second.js", "bravo(2);\n");
    for text in ["alpha(1(;\n", "alpha(1);\n", "bravo(2(;\n", "bravo(2);\n"] {
        root.write_file("first.js", text);
        set_time();
        WorkspaceEngine::global().invalidate_paths(std::slice::from_ref(&path));
        for (mode, pattern) in [
            ("count", "alpha($X)"),
            ("summary", "bravo($X)"),
            ("content", "alpha($X)"),
            ("files_with_matches", "bravo($X)"),
        ] {
            let args = json!({"queries":[{"type":"ast", "language":"js", "pattern":pattern, "output_mode":mode}]});
            let out = run(&root, args).await;
            let valid = text.contains(')');
            assert!(!out.is_error, "{}", out.text);
            assert_eq!(out.text.contains("[partial]"), !valid, "{}", out.text);
            assert_eq!(
                out.text.contains("first.js: AST source syntax error"),
                !valid,
                "{}",
                out.text
            );
            assert_eq!(
                out.structured_content.as_ref().unwrap()["scan_complete"],
                valid
            );
            if mode == "content" {
                assert_eq!(
                    rows(&out).len(),
                    usize::from(valid && text.starts_with("alpha"))
                );
            }
        }
    }
}

#[tokio::test]
async fn structural_cold_and_indexed_filters_encodings_and_crlf_literals_agree() {
    let root = TempWorkspace::new("ast-strict");
    root.write_file("src/a.js", "useIt(`first\r\nsecond`);\r\n");
    root.write_file("src/a.test.js", "bad(\n");
    root.write_file("src/nested/b.js", "bad(\n");
    root.write_file("other.js", "bad(\n");
    root.write_file("src/other.py", "bad(\n");
    root.write_file("src/.secret.js", "useIt(1);\n");
    root.write_bytes("src/encoding.js", &[0xef, 0xbb, 0xbf, 0xff]);
    let base = json!({"type":"ast","language":"js","path":"src","glob":"a*.js", "pattern":"useIt(`first\nsecond`)", "max_depth":1,"exclude_tests":true});
    let mut hidden = base.clone();
    hidden["glob"] = json!(".secret.js");
    hidden["pattern"] = json!("useIt($_)");
    let mut strict = base.clone();
    strict["glob"] = json!("encoding.js");
    strict["encoding"] = json!("utf8");
    for (query, expected, broken) in [
        (base, "src/a.js", false),
        (hidden, "src/.secret.js", false),
        (strict, "encoding.js", true),
    ] {
        let args = json!({"queries":[query]});
        let cold = run_batch_search(
            args.clone(),
            &root.root,
            ToolRuntimeConfig::default(),
            Arc::new(TreeSitterAstAnalyzer),
        )
        .await;
        let warm = run(&root, args).await;
        assert_eq!(warm.text, cold.text);
        assert_eq!(warm.text.contains("[partial]"), broken, "{}", warm.text);
        assert!(warm.text.contains(expected), "{}", warm.text);
        if !broken {
            assert_eq!(rows(&warm).len(), 1);
        }
    }
}
