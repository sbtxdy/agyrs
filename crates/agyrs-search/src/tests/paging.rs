use super::TempWorkspace;
use crate::run_batch_search;
use agyrs_core::workspace::WorkspaceEngine;
use agyrs_core::{ToolOutput, ToolRuntimeConfig};
use agyrs_outline::TreeSitterAstAnalyzer;
use serde_json::{Value, json};
use std::sync::Arc;

async fn search(workspace: &TempWorkspace, args: Value, indexed: bool) -> ToolOutput {
    let config =
        ToolRuntimeConfig::default().with_workspace_engine(indexed.then(WorkspaceEngine::global));
    run_batch_search(
        args,
        &workspace.root,
        config,
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await
}

fn next(page: ToolOutput, offset: usize) -> Value {
    assert!(!page.is_error, "{}", page.text);
    let state = page.structured_content.unwrap();
    assert_eq!(state["complete"], false, "{state}: {}", page.text);
    assert_eq!(
        state["cursor"]["tool"], "batch_search",
        "{state}: {}",
        page.text
    );
    let args = &state["cursor"]["arguments"];
    assert_eq!(args["result_offset"], offset);
    assert_eq!(args["expected_rev"].as_str().unwrap().len(), 12);
    args.clone()
}

#[tokio::test]
async fn text_and_regex_page_context_across_files_without_repeating_hits() {
    for kind in ["text", "regex"] {
        let workspace = TempWorkspace::new("content-page");
        workspace.write_file("first.txt", "head\r\nhit1\r\nnear2\r\nhit2\r\nend\r\n");
        workspace.write_file("second.txt", "hit3\nhit4\nhit5\n");
        let query =
            json!({"queries":[{"type":kind,"pattern":"hit", "max_results":2, "context_lines":1}]});
        let first = search(&workspace, query.clone(), false).await;
        assert!(
            first.text.contains("hit1")
                && first.text.contains("hit2")
                && first.text.contains("near2"),
            "{}",
            first.text
        );
        assert!(!first.text.contains("hit3"));
        assert_eq!(
            first.structured_content.as_ref().unwrap()["remaining"],
            Value::Null
        );
        let second_args = next(first, 2);
        assert_eq!(second_args, next(search(&workspace, query, true).await, 2));
        let second = search(&workspace, second_args, true).await;
        assert!(
            second.text.contains("hit3") && second.text.contains("hit4"),
            "{}",
            second.text
        );
        assert!(!second.text.contains("hit2") && !second.text.contains("hit5"));
        let last = search(&workspace, next(second, 4), false).await;
        assert!(
            last.text.contains("hit5") && !last.text.contains("hit4"),
            "{}",
            last.text
        );
        assert_eq!(
            last.structured_content.unwrap(),
            agyrs_core::continuation::end(true)
        );
    }
}

#[tokio::test]
async fn symbol_and_content_cursors_reject_changed_source_and_different_query() {
    for kind in ["text", "symbol"] {
        let workspace = TempWorkspace::new("source-page");
        let original = "fn load_one() {}\r\nfn load_two() {}\r\n";
        let file = workspace.write_file("lib.rs", original);
        let first = search(
            &workspace,
            json!({"queries":[{"type":kind,"pattern":"load","max_results":1}]}),
            true,
        )
        .await;
        if kind == "symbol" {
            assert_eq!(first.structured_content.as_ref().unwrap()["remaining"], 1);
        }
        let mut args = next(first, 1);
        args["queries"][0] = json!({"max_results":1, "type":kind, "pattern":"load"});
        let last = search(&workspace, args.clone(), false).await;
        assert!(
            last.text.contains("load_two") && !last.text.contains("load_one"),
            "{}",
            last.text
        );
        assert_eq!(
            last.structured_content.unwrap(),
            agyrs_core::continuation::end(true)
        );
        let mut altered = args.clone();
        altered["queries"][0]["pattern"] = json!("loa");
        assert!(search(&workspace, altered, false).await.is_error);
        workspace.write_file("lib.rs", &format!("{original}// changed\n"));
        WorkspaceEngine::global().invalidate_paths(std::slice::from_ref(&file));
        for indexed in [true, false] {
            let stale = search(&workspace, args.clone(), indexed).await;
            assert!(
                stale.is_error && stale.text.contains("expected_rev"),
                "{}",
                stale.text
            );
        }
        workspace.write_file("lib.rs", original);
        WorkspaceEngine::global().invalidate_paths(std::slice::from_ref(&file));
        assert!(
            search(&workspace, args.clone(), true)
                .await
                .text
                .contains("load_two")
        );
        std::fs::remove_file(&file).unwrap();
        assert!(search(&workspace, args, false).await.is_error);
    }
}

#[tokio::test]
async fn rejects_unbound_or_unsupported_offsets_and_stops_at_scan_cap() {
    let workspace = TempWorkspace::new("page-cap");
    workspace.write_file("target.txt", &"hit\n".repeat(205));
    let query = json!({"type":"text", "pattern":"hit", "path":"target.txt", "max_results":110});
    for invalid in [
        json!({"queries":[query],"result_offset":1}),
        json!({"queries":[query],"expected_rev":"000000000000"}),
        json!({"queries":[query,query],"result_offset":1,"expected_rev":"000000000000"}),
        json!({"queries":[query],"result_offset":200,"expected_rev":"000000000000"}),
        json!({"queries":[{"type":"glob","pattern":"*"}],"result_offset":1,"expected_rev":"000000000000"}),
    ] {
        assert!(
            search(&workspace, invalid.clone(), false).await.is_error,
            "{invalid}"
        );
    }
    let args = next(
        search(&workspace, json!({"queries":[query]}), false).await,
        110,
    );
    let last = search(&workspace, args, false).await;
    assert!(!last.is_error, "{}", last.text);
    assert_eq!(
        last.structured_content.unwrap(),
        agyrs_core::continuation::end(false)
    );
}
