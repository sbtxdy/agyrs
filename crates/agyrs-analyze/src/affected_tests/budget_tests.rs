use super::{Evidence, Priority, Reason, render_checks};
use crate::tests::{TempDirGuard, run_git_sync};
use crate::workspace_io::DualBudget;
use agyrs_core::ToolRuntimeConfig;
use agyrs_outline::TreeSitterAstAnalyzer;
use serde_json::json;
use std::sync::Arc;

#[tokio::test]
async fn affected_tests_shows_all_direct_checks_then_module_and_downstream() {
    let ws = TempDirGuard::new("affected-many-direct");
    ws.write("package.json", r#"{"devDependencies":{"vitest":"1"}}"#);
    ws.write("src/model.ts", "export const model = 1;\n");
    ws.write("src/bridge.ts", "export {model} from './model';\n");
    for n in 0..9 {
        ws.write(
            &format!("tests/z{n}.test.ts"),
            "import {model} from '../src/model';\n",
        );
    }
    ws.write("tests/model.test.ts", "export const unrelated = 0;\n");
    ws.write("tests/a.test.ts", "import {model} from '../src/bridge';\n");
    let out = crate::run_affected_tests(
        vec!["src/model.ts".into()],
        None,
        ws.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    let rows: Vec<_> = out
        .text
        .lines()
        .filter(|line| line.starts_with("- "))
        .collect();
    assert_eq!(rows.len(), 11, "{}", out.text);
    assert!(
        rows[..9].iter().all(|line| line.contains(" — T1:")),
        "{}",
        out.text
    );
    assert!(rows[9].contains("model.test.ts — T2:"), "{}", out.text);
    assert!(rows[10].contains("a.test.ts — T3:"), "{}", out.text);
    assert_eq!(out.structured_content.unwrap()["results_omitted"], false);
}

#[tokio::test]
async fn public_check_budgets_preserve_complete_rows_and_exact_omissions() {
    let ws = TempDirGuard::new("affected-public-budget");
    ws.write("package.json", r#"{"devDependencies":{"vitest":"1"}}"#);
    ws.write("src/model.ts", "export const model = 1;\n");
    for i in 0..9 {
        ws.write(
            &format!("tests/模块{i}.test.ts"),
            "import {model} from '../src/model';\n",
        );
    }
    run_git_sync(ws.path(), &["init", "-q"]);
    run_git_sync(ws.path(), &["add", "."]);
    run_git_sync(ws.path(), &["commit", "-qm", "base"]);
    ws.write("src/model.ts", "export const model = 2;\n");
    run_git_sync(ws.path(), &["add", "src/model.ts"]);

    let mut checks = String::from("Suggested Checks (run each command from the workspace root)");
    for i in 0..3 {
        checks.push_str(&format!(
            "\n- [dep-graph] npx --no-install vitest run ./tests/模块{i}.test.ts"
        ));
    }
    checks.push_str("\n... (+6 more)");
    let expected = format!("[static] [partial] {checks}");
    for args in [
        json!({"action":"affected_tests","paths":["src/model.ts"],"max_chars":expected.chars().count()}),
        json!({"action":"affected_tests","staged":true,"max_chars":expected.chars().count()}),
        json!({"action":"affected_tests","paths":["src/model.ts"]}),
        json!({"action":"affected_tests","staged":true}),
    ] {
        let config = if args.get("max_chars").is_some() {
            ToolRuntimeConfig {
                spill_enabled: true,
                ..Default::default()
            }
        } else {
            ToolRuntimeConfig::with_inline_max_bytes(expected.len())
        };
        let out =
            crate::run_analyze(args, ws.path(), config, Arc::new(TreeSitterAstAnalyzer)).await;
        assert!(!out.is_error, "{}", out.text);
        assert_eq!(out.text, expected);
        let metadata = out.structured_content.unwrap();
        assert_eq!(metadata["scan_complete"], true);
        assert_eq!(metadata["results_omitted"], true);
    }

    let limit = "[static] [partial] ".len() + 3 * checks.chars().count();
    let out = crate::run_analyze(
        json!({"action":"diff_impact", "staged":true, "with_tests":true, "max_chars":limit}),
        ws.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    assert!(
        out.text.chars().count() <= limit && out.text.ends_with(&checks),
        "{}",
        out.text
    );
}

#[test]
fn compact_rows_reserve_all_t1_and_report_exact_remaining_checks_in_both_budgets() {
    let ranked: Vec<_> = (0..12)
        .map(|i| {
            let priority = match i {
                0..=7 => Priority::Direct,
                8..=9 => Priority::Module,
                _ => Priority::Downstream,
            };
            (
                format!("pytest tests/模块_{i}.py"),
                Reason {
                    priority,
                    evidence: Evidence::Graph,
                    why: "long explanation ".repeat(10),
                },
            )
        })
        .collect();
    for shown in [7, 8, 9, 11] {
        let mut expected =
            String::from("Suggested Checks (run each command from the workspace root)");
        for (command, _) in &ranked[..shown] {
            expected.push_str(&format!("\n- [dep-graph] {command}"));
        }
        expected.push_str(&format!("\n... (+{} more)", ranked.len() - shown));
        for budget in [
            DualBudget::new(expected.chars().count(), 4096),
            DualBudget::new(4096, expected.len()),
        ] {
            let report = render_checks(&ranked, budget, Default::default());
            assert_eq!(report.text, expected);
            let metadata = report.coverage.metadata();
            assert_eq!(metadata["scan_complete"], true);
            assert_eq!(metadata["results_omitted"], true);
            assert_eq!(metadata["reasons"], serde_json::json!(["output_budget"]));
        }
    }
}

#[test]
fn compact_cargo_rows_preserve_compilation_only_notice_once() {
    let ranked: Vec<_> = (0..10)
        .map(|i| {
            (
                format!("cargo test -p pkg-{i}"),
                Reason {
                    priority: Priority::Owner,
                    evidence: Evidence::Package,
                    why: "owning Cargo tests".into(),
                },
            )
        })
        .collect();
    let report = render_checks(&ranked, DualBudget::new(400, 400), Default::default());
    assert_eq!(
        report
            .text
            .matches("Cargo success with 0 tests confirms compilation only")
            .count(),
        1
    );
    assert!(report.text.contains("more"), "{}", report.text);
    assert!(report.text.len() <= 400);
}

#[tokio::test]
async fn expired_history_preserves_commands_and_omission_footer_at_the_byte_limit() {
    let ws = TempDirGuard::new("affected-history-budget");
    let ranked: Vec<_> = (0..3)
        .map(|index| {
            (
                format!("pytest tests/模块_{index}.py"),
                Reason {
                    priority: Priority::Direct,
                    evidence: Evidence::Graph,
                    why: "direct dependent".into(),
                },
            )
        })
        .collect();
    let expected = concat!(
        "Suggested Checks (run each command from the workspace root)",
        "\n- [dep-graph] pytest tests/模块_0.py",
        "\n- [dep-graph] pytest tests/模块_1.py",
        "\n... (+1 more check omitted)",
    );
    let budget = DualBudget::new(1024, expected.len());
    let checks = render_checks(&ranked, budget, Default::default());
    let report = super::history::append(
        checks,
        ws.path(),
        &["src/模块.py".to_string()],
        "HEAD",
        std::time::Instant::now(),
        budget,
    )
    .await;
    assert_eq!(report.text, expected);
    let metadata = report.coverage.metadata();
    assert_eq!(metadata["scan_complete"], false);
    assert_eq!(metadata["results_omitted"], true);
    assert_eq!(
        metadata["reasons"],
        serde_json::json!(["output_budget", "history_limit"])
    );
}

#[tokio::test]
async fn analyze_rejects_zero_max_chars_and_keeps_tiny_check_budgets_valid() {
    let ws = crate::tests::TempDirGuard::new("zero-max-chars");
    ws.write("src/lib.rs", "pub fn marker() {}\n");

    let cases = [
        json!({"action":"affected_tests","paths":["src/lib.rs"],"max_chars":0}),
        json!({"action":"affected_tests","paths":["src/lib.rs"],"max_chars":"0"}),
        json!({"action":"dep_graph","paths":["src/lib.rs"],"max_chars":0}),
        json!({"action":"symbol_refs","symbol":"marker","max_chars":0}),
        json!({"action":"repo_map","max_chars":0}),
        json!({"action":"diff_impact","paths":["src/lib.rs"],"max_chars":0}),
        json!({"action":"task_context","query":"marker","max_chars":0}),
        json!({"action":"pack_context","paths":["src/lib.rs"],"max_chars":0}),
        json!({"action":"patch_impact","patch":"*** Begin Patch\n*** End Patch\n","max_chars":0}),
    ];
    for args in cases {
        let out = crate::run_analyze(
            args.clone(),
            ws.path(),
            ToolRuntimeConfig::default(),
            Arc::new(TreeSitterAstAnalyzer),
        )
        .await;
        assert!(
            out.is_error && out.text.contains("max_chars"),
            "args={args} out={}",
            out.text
        );
    }

    let tiny = crate::run_analyze(
        json!({"action":"affected_tests","paths":["src/lib.rs"],"max_chars":10}),
        ws.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert!(!tiny.is_error, "{}", tiny.text);
    assert!(
        !tiny.text.is_empty() && tiny.text.chars().count() <= 10,
        "{}",
        tiny.text
    );
}
