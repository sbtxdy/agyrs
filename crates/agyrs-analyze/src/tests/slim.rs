//! Reduced builds must disclose unavailable parsers without discarding other results.

use super::{TempDirGuard, run_git_sync};
use crate::run_analyze;
use agyrs_core::workspace::WorkspaceEngine;
use agyrs_core::{ToolOutput, ToolRuntimeConfig};
use agyrs_outline::TreeSitterAstAnalyzer;
use serde_json::{Value, json};
use std::sync::Arc;

fn fixture() -> TempDirGuard {
    let ws = TempDirGuard::new("grammar-coverage");
    ws.write("api.ts", "export function computeTotal() {}\n");
    ws.write("app.ts", "function runApp() { computeTotal(); }\n");
    ws.write(
        "Calls.cs",
        "class Calls { void Run() { computeTotal(); } }\n",
    );
    ws.write("other.cs", "class Other {}\n");
    ws.write("service.php", "<?php computeTotal();\n");
    ws.write("service.rb", "computeTotal()\n");
    ws
}

async fn query(ws: &TempDirGuard, args: Value, warm: bool) -> ToolOutput {
    let config =
        ToolRuntimeConfig::default().with_workspace_engine(warm.then(WorkspaceEngine::global));
    let out = run_analyze(
        args.clone(),
        ws.path(),
        config,
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert!(!out.is_error, "{args}: {}", out.text);
    out
}

fn check_grammars(out: &ToolOutput, expected: bool) {
    for name in ["c-sharp", "php", "ruby"] {
        assert_eq!(
            out.text.matches(&format!("grammar '{name}'")).count(),
            usize::from(expected),
            "{}",
            out.text
        );
    }
    let meta = out.structured_content.as_ref().unwrap();
    assert_eq!(meta["scan_complete"], !expected, "{meta}: {}", out.text);
    assert_eq!(
        meta["reasons"]
            .as_array()
            .unwrap()
            .contains(&json!("missing_grammar")),
        expected,
        "{meta}: {}",
        out.text
    );
}

#[tokio::test]
async fn caller_scans_report_missing_grammars_even_with_an_explicit_definition() {
    let ws = fixture();
    for warm in [false, true] {
        for action in ["symbol_refs", "task_context"] {
            for explicit in [true, false] {
                let mut args = json!({"action":action, "symbol":"computeTotal"});
                if explicit {
                    args["def_file"] = json!("api.ts");
                }
                let out = query(&ws, args, warm).await;
                assert!(out.text.contains("app.ts"), "{}", out.text);
                check_grammars(&out, !cfg!(feature = "full"));
            }
        }
        let scoped = query(
            &ws,
            json!({"action":"symbol_refs", "symbol":"computeTotal", "def_file":"api.ts", "paths":["app.ts"]}),
            warm,
        ).await;
        check_grammars(&scoped, false);
    }
}

#[tokio::test]
async fn diff_impact_checks_unchanged_callers_in_the_selected_snapshot() {
    let ws = fixture();
    run_git_sync(ws.path(), &["init", "-q"]);
    run_git_sync(ws.path(), &["add", "."]);
    run_git_sync(ws.path(), &["commit", "-qm", "baseline"]);
    ws.write("api.ts", "export function computeTotal(x: number) {}\n");
    let args = json!({"action":"diff_impact", "paths":["api.ts"]});
    for warm in [false, true] {
        let out = query(&ws, args.clone(), warm).await;
        assert!(out.text.contains("app.ts"), "{}", out.text);
        check_grammars(&out, !cfg!(feature = "full"));
    }
    let without_callers = query(
        &ws,
        json!({"action":"diff_impact", "paths":["api.ts"], "with_callers":false}),
        false,
    )
    .await;
    check_grammars(&without_callers, false);
    run_git_sync(ws.path(), &["add", "api.ts"]);
    let mut staged = args;
    staged["staged"] = json!(true);
    let out = query(&ws, staged.clone(), false).await;
    check_grammars(&out, !cfg!(feature = "full"));
    // Keep the optional languages on disk, but remove them from the right-hand tree.
    run_git_sync(
        ws.path(),
        &[
            "rm",
            "--cached",
            "Calls.cs",
            "other.cs",
            "service.php",
            "service.rb",
        ],
    );
    check_grammars(&query(&ws, staged, false).await, false);
}

#[tokio::test]
async fn diff_impact_checks_both_grammars_before_comparing_a_staged_rename() {
    let ws = TempDirGuard::new("rename-grammar");
    ws.write("Service.cs", "class Service {}\n");
    run_git_sync(ws.path(), &["init", "-q"]);
    run_git_sync(ws.path(), &["add", "Service.cs"]);
    run_git_sync(ws.path(), &["commit", "-qm", "baseline"]);
    run_git_sync(ws.path(), &["mv", "Service.cs", "Service.ts"]);
    let out = query(
        &ws,
        json!({"action":"diff_impact", "staged":true, "with_callers":false}),
        false,
    )
    .await;
    assert!(
        out.text.contains("Service.cs -> Service.ts"),
        "{}",
        out.text
    );
    let full = cfg!(feature = "full");
    let meta = out.structured_content.unwrap();
    assert_eq!(meta["scan_complete"], full, "{meta}: {}", out.text);
    assert_eq!(
        out.text.contains("grammar 'c-sharp'"),
        !full,
        "{}",
        out.text
    );
    if !full {
        assert!(out.text.contains("Symbols: +0 added"), "{}", out.text);
        assert!(
            meta["reasons"]
                .as_array()
                .unwrap()
                .contains(&json!("missing_grammar"))
        );
    }
}

#[tokio::test]
async fn pack_reports_missing_grammars_only_when_skeletons_are_requested() {
    let ws = fixture();
    let mut args = json!({"action":"pack_context", "paths":["."], "compress":"skeleton"});
    let out = query(&ws, args.clone(), false).await;
    assert!(out.text.contains("computeTotal"), "{}", out.text);
    assert!(!out.text.contains("non-AST file"), "{}", out.text);
    check_grammars(&out, !cfg!(feature = "full"));

    args["compress"] = json!("none");
    let out = query(&ws, args, false).await;
    assert!(
        out.text.contains("class Calls { void Run()"),
        "{}",
        out.text
    );
    check_grammars(&out, false);
}
