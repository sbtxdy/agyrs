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
    for query in [
        json!({"type":"ast","pattern":"foo"}),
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
