use crate::run_batch_search;
use crate::tests::TempWorkspace;
use agyrs_core::workspace::WorkspaceEngine;
use agyrs_core::{ToolOutput, ToolRuntimeConfig};
use agyrs_outline::TreeSitterAstAnalyzer;
use serde_json::{Value, json};
use std::sync::Arc;

async fn search(ws: &TempWorkspace, args: Value, indexed: bool) -> ToolOutput {
    run_batch_search(
        args,
        &ws.root,
        ToolRuntimeConfig::default().with_workspace_engine(indexed.then(WorkspaceEngine::global)),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await
}

fn next(page: &ToolOutput, offset: usize) -> Value {
    assert!(!page.is_error, "{}", page.text);
    let state = page.structured_content.as_ref().expect("coverage");
    assert_eq!(state["scan_complete"], true, "{state}");
    assert_eq!(state["reasons"], json!(["max_results"]), "{state}");
    let args = &state["cursor"]["arguments"];
    assert_eq!(args["result_offset"], offset, "{state}");
    args.clone()
}

#[tokio::test]
async fn definition_body_reaches_late_files_before_forty_refs_on_all_routes() {
    let ws = TempWorkspace::new("late-definition");
    for index in 0..70 {
        ws.write_file(&format!("a{index:02}.rs"), "fn caller() { lookup(); }\n");
    }
    ws.write_file(
        "b.rs",
        "#[cfg(test)]\nmod checks {\n fn lookup() { test_only(); }\n}\n",
    );
    let source = "pub fn lookup() {\r\n    production();\r\n}\r\n";
    ws.write_file("z.rs", source);
    let rev = agyrs_core::rev::content_rev(&source.replace("\r\n", "\n"));
    let text = json!({"type":"text","pattern":"lookup","definition_body":true});
    let regex = json!({"type":"regex","pattern":"look(up)","definition_body":true,"max_results":1,"exclude_comments":true});
    let args = json!({"queries":[text]});
    let cold = search(&ws, args.clone(), false).await;
    assert!(cold.text.contains("(2 def, 38 ref)"), "{}", cold.text);
    assert!(
        cold.text.contains(&format!(
            "[rev:{rev}]\npub fn lookup() {{\n    production();"
        )),
        "{}",
        cold.text
    );
    let next_args = next(&cold, 40);
    let indexed = search(&ws, args, true).await;
    assert_eq!(indexed.text, cold.text);
    assert_eq!(next(&indexed, 40), next_args);
    let last = search(&ws, next_args, true).await;
    assert!(last.text.contains("(0 def, 32 ref)"), "{}", last.text);
    assert!(
        last.text.contains("a38.rs") && last.text.contains("a69.rs"),
        "{}",
        last.text
    );
    assert!(!last.text.contains("production();") && !last.text.contains("test_only();"));
    assert_eq!(
        last.structured_content.expect("last page")["complete"],
        true
    );

    let batch = json!({"queries":[regex, {"type":"text","pattern":"lookup","max_results":1}]});
    let fused = search(&ws, batch.clone(), false).await;
    let warm = search(&ws, batch, true).await;
    assert_eq!(fused.text, warm.text);
    let (first, second) = fused.text.split_once("## Query 2 ").expect("both sections");
    assert!(
        first.contains("(1 def, 0 ref)") && first.contains("production();"),
        "{first}"
    );
    assert!(!first.contains("test_only();"));
    assert!(
        second.contains("a00.rs") && !second.contains("production();"),
        "{second}"
    );
}

#[tokio::test]
async fn ranked_pages_rebuild_context_for_earlier_refs_and_reject_changed_definitions() {
    let ws = TempWorkspace::new("ranked-pages");
    let source = "fn call() {\n    target(); // one\n    target(); // two\n}\nfn target() {\n    body();\n}\n";
    let path = ws.write_file("lib.rs", source);
    let args = json!({"queries":[{"type":"text","pattern":"target","definition_body":true,"max_results":1,"context_lines":1}]});
    let first = search(&ws, args, true).await;
    assert!(
        first.text.contains("5: [def fn target") && first.text.contains("body();"),
        "{}",
        first.text
    );
    let second_args = next(&first, 1);
    let second = search(&ws, second_args.clone(), false).await;
    assert!(
        second.text.contains("2: [ref in fn call")
            && second.text.contains("3-     target(); // two"),
        "{}",
        second.text
    );
    assert!(!second.text.contains("[rev:"), "{}", second.text);
    let last = search(&ws, next(&second, 2), true).await;
    assert!(
        last.text.contains("2-     target(); // one") && last.text.contains("3: [ref in fn call"),
        "{}",
        last.text
    );
    assert_eq!(last.structured_content.expect("coverage")["complete"], true);
    ws.write_file("lib.rs", &source.replace("body();", "updated();"));
    WorkspaceEngine::global().invalidate_paths(std::slice::from_ref(&path));
    for indexed in [false, true] {
        let stale = search(&ws, second_args.clone(), indexed).await;
        assert!(
            stale.is_error && stale.text.contains("expected_rev"),
            "{}",
            stale.text
        );
    }
}

#[tokio::test]
async fn explicit_mtime_orders_files_before_definition_priority_and_paging() {
    use std::time::{Duration, UNIX_EPOCH};

    let ws = TempWorkspace::new("mtime-before-def");
    for (index, (file, source)) in [
        ("a.rs", "fn target() { oldest(); }\n"),
        (
            "b.rs",
            "fn call() { target(); }\nfn target() { middle(); }\n",
        ),
        ("z.rs", "fn newest() { target(); }\n"),
    ]
    .into_iter()
    .enumerate()
    {
        let path = ws.write_file(file, source);
        std::fs::File::options()
            .write(true)
            .open(path)
            .expect("source")
            .set_modified(UNIX_EPOCH + Duration::from_secs(1_760_000_000 + index as u64 * 60))
            .expect("set mtime");
    }
    let args = json!({"queries":[{
        "type":"text","pattern":"target","definition_body":true,"sort_by":"mtime","max_results":1
    }]});
    for indexed in [false, true] {
        let mut page = search(&ws, args.clone(), indexed).await;
        for (offset, expected) in [
            "[ref in fn newest",
            "middle();",
            "[ref in fn call",
            "oldest();",
        ]
        .into_iter()
        .enumerate()
        {
            assert!(page.text.contains(expected), "{expected}: {}", page.text);
            if offset < 3 {
                page = search(&ws, next(&page, offset + 1), indexed).await;
            }
        }
        assert_eq!(
            page.structured_content.expect("last page")["complete"],
            true
        );
    }
}

#[tokio::test]
async fn single_file_definition_survives_dense_references_noise_and_multiline() {
    let ws = TempWorkspace::new("dense-references");
    let source = format!(
        "fn call() {{\n{}// target()\n}}\nfn target() {{\n    selected();\n}}\n",
        "    target();\n".repeat(320)
    );
    ws.write_file("lib.rs", &source);
    for multiline in [false, true] {
        let args = json!({"queries":[{
            "type":"regex","pattern":"target", "path":"lib.rs", "multiline":multiline,
            "definition_body":true,"exclude_comments":true,"max_results":1
        }]});
        let first = search(&ws, args, false).await;
        assert!(
            first.text.contains("(1 def, 0 ref; filtered 1 noise)")
                && first.text.contains("selected();"),
            "{}",
            first.text
        );
        let state = first.structured_content.as_ref().expect("coverage");
        assert_eq!(state["results_omitted"], true);
        assert_eq!(
            state.get("cursor").is_some_and(|cursor| !cursor.is_null()),
            !multiline
        );
    }
    let defs = search(&ws, json!({"queries":[{
        "type":"text","pattern":"target","definition_body":true,"enclosing_role":"def", "max_results":1
    }]}), true).await;
    assert!(
        defs.text.contains("filtered 321 ref") && defs.text.contains("selected();"),
        "{}",
        defs.text
    );
    assert_eq!(defs.structured_content.expect("coverage")["complete"], true);
}

#[tokio::test]
async fn per_file_limit_keeps_definition_and_never_offers_an_empty_page() {
    let ws = TempWorkspace::new("definition-cap");
    ws.write_file(
        "lib.rs",
        &format!(
            "fn caller() {{\n{}}}\nfn target() {{ selected(); }}\n",
            "    target();\n".repeat(110)
        ),
    );
    let first = search(
        &ws,
        json!({"queries":[{
            "type":"text","pattern":"target","definition_body":true,"max_results":50
        }]}),
        false,
    )
    .await;
    assert!(first.text.contains("(1 def, 49 ref)"), "{}", first.text);
    let last = search(&ws, next(&first, 50), true).await;
    assert!(last.text.contains("(0 def, 50 ref)"), "{}", last.text);
    let state = last.structured_content.expect("file cap");
    assert_eq!(state["reasons"], json!(["per_file_limit"]), "{state}");
    assert!(state["cursor"].is_null(), "{state}");
}

#[test]
fn multiline_definition_scan_preserves_line_spans_and_zero_width_rules() {
    use super::{
        AstBatchFilter, AstCaches, DefinitionScan, QueryBudget, SearchQuery, SpanRegex, TargetFile,
    };
    use crate::parse::types::{OutputMode, SearchQueryType};
    use crate::scan::matcher::{MultilineScanParams, scan_multiline_content};
    use std::cell::OnceCell;

    let target = TargetFile {
        rel: "plain.txt".into(),
        abs: "plain.txt".into(),
    };
    let caches = AstCaches::new();
    let budget = QueryBudget::from_timeout_secs(10);
    for (content, pattern) in [
        ("前\r\n甲乙甲甲\r\n后\r\n", r"\r\n甲|甲"),
        ("甲\r\n乙\r\n", "(?:)"),
        ("one\ntwo\nthree\nfour", r"one.*thr|ee|$"),
        ("first\n\nlast\n", r"\n|^"),
        ("no matching spans", "absent"),
    ] {
        let mut query = SearchQuery::new(SearchQueryType::Regex, pattern);
        query.multiline = true;
        query.definition_body = true;
        query.enclosing = true;
        let regex = SpanRegex::compile(&query).expect("regex");
        let expected = scan_multiline_content(
            content,
            &regex,
            MultilineScanParams {
                output_mode: OutputMode::Content,
                collect_lines: true,
                limit: query.max_results,
                context_lines: 0,
                cancel: None,
            },
        );
        let shared = OnceCell::new();
        let filter = AstBatchFilter::new(&query, &TreeSitterAstAnalyzer, &caches);
        let mut scan =
            DefinitionScan::new(&target, content, None, &shared, &filter, &query, &budget);
        assert_eq!(
            scan.scan_multiline(content, &regex),
            expected.count > 0,
            "{pattern}"
        );
        let lines = &scan.result.groups[super::REFERENCE];
        assert_eq!(lines.len(), expected.lines.len(), "{pattern}");
        for (actual, original) in lines.iter().zip(expected.lines) {
            assert_eq!(actual.line_number, original.line_number, "{pattern}");
            assert_eq!(actual.text, original.text, "{pattern}");
            assert_eq!(actual.match_start, original.match_start, "{pattern}");
            assert_eq!(actual.match_end, original.match_end, "{pattern}");
            assert_eq!(
                actual.extra_match_spans, original.extra_match_spans,
                "{pattern}"
            );
        }
    }
}
