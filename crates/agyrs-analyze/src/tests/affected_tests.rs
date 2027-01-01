use super::{TempDirGuard, run_git_sync};
use crate::{
    DiffImpactRequest, run_affected_tests, run_affected_tests_request, run_diff_impact_request,
};
use agyrs_core::ToolRuntimeConfig;
use agyrs_outline::TreeSitterAstAnalyzer;
use std::sync::Arc;

#[tokio::test]
async fn test_candidates_follow_resolved_calls_once_and_rank_specific_tests_first() {
    let ws = TempDirGuard::new("test-call-paths");
    ws.write("Cargo.toml", "[package]\nname = 'sample'\n");
    ws.write("src/api.rs", "pub fn fit_snapshot() {}\n");
    ws.write(
        "src/other.rs",
        "pub fn fit_snapshot() {}\n#[test]\nfn unrelated() { fit_snapshot(); }\n",
    );
    ws.write(
        "src/lib.rs",
        r#"mod other;
mod api;
fn wrapper() { api::fit_snapshot(); bounce(); }
#[cfg(test)]
fn bounce() { wrapper(); }
#[test]
fn generic() { wrapper(); }
#[tokio::test]
async fn fit_snapshot_limits() { bounce(); bounce(); }
"#,
    );
    for args in [
        serde_json::json!({"action":"task_context","symbol":"fit_snapshot","def_file":"src/api.rs"}),
        serde_json::json!({"action":"affected_tests","paths":["src/api.rs"]}),
    ] {
        let out = crate::run_analyze(
            args,
            ws.path(),
            ToolRuntimeConfig::default(),
            Arc::new(TreeSitterAstAnalyzer),
        )
        .await;
        let text = out.text;
        assert!(
            !out.is_error && text.contains("cargo test -p sample"),
            "{text}"
        );
        assert!(!text.contains("unrelated"), "{text}");
        assert!(!text.contains("bounce (2 hops)"), "{text}");
        assert_eq!(text.matches("fit_snapshot_limits").count(), 1, "{text}");
        let (_, rest) = text
            .split_once("fit_snapshot_limits (3 hops)")
            .unwrap_or_else(|| panic!("{text}"));
        assert!(rest.contains("generic (2 hops)"), "{text}");
    }
}

#[tokio::test]
async fn task_context_rechecks_indirect_test_entries_after_same_length_edits() {
    use agyrs_core::workspace::WorkspaceEngine;
    static ENGINE: std::sync::OnceLock<WorkspaceEngine> = std::sync::OnceLock::new();
    let ws = TempDirGuard::new("task-test-entry");
    ws.write("Cargo.toml", "[package]\nname = 'sample'\n");
    ws.write("src/api.rs", "pub fn target() {}\n");
    let engine = ENGINE.get_or_init(WorkspaceEngine::new_default);
    let cfg = ToolRuntimeConfig {
        workspace_engine: Some(engine),
        ..Default::default()
    };
    let repo = engine.get_or_create_repo(ws.path());
    let file = ws.path().join("src/lib.rs");
    for (name, eol, old) in [
        ("first", "\n", "other"),
        ("other", "\n", "first"),
        ("third", "\r\n", "other"),
    ] {
        let source = format!(
            "mod api;{eol}fn wrapper() {{ api::target(); }}{eol}#[test]{eol}fn {name}() {{ wrapper(); }}{eol}"
        );
        ws.write("src/lib.rs", &source);
        repo.apply_write_through(std::slice::from_ref(&file));
        for _ in 0..2 {
            let out = crate::run_analyze(
                serde_json::json!({"action":"task_context","symbol":"target","def_file":"src/api.rs"}),
                ws.path(),
                cfg,
                Arc::new(TreeSitterAstAnalyzer),
            )
            .await;
            assert!(
                !out.is_error && out.text.contains(&format!("{name} (2 hops)")),
                "{}",
                out.text
            );
            assert!(
                !out.text.contains(&format!("{old} (2 hops)")),
                "{}",
                out.text
            );
        }
    }
}

#[tokio::test]
async fn test_candidates_report_reverse_gaps_even_without_matches() {
    let ws = TempDirGuard::new("candidate-gaps");
    ws.write("Cargo.toml", "[package]\nname = 'sample'\n");
    ws.write(
        "src/lib.rs",
        "pub fn target() {}\n#[test]\nfn via_macro() { invoke!(target); }\n",
    );
    for args in [
        serde_json::json!({"action":"task_context","symbol":"target","def_file":"src/lib.rs"}),
        serde_json::json!({"action":"affected_tests","paths":["src/lib.rs"]}),
    ] {
        let out = crate::run_analyze(
            args,
            ws.path(),
            ToolRuntimeConfig::default(),
            Arc::new(TreeSitterAstAnalyzer),
        )
        .await;
        assert!(
            !out.is_error && out.text.contains("Call graph incomplete"),
            "{}",
            out.text
        );
        assert!(
            out.text.contains("macro calls not expanded"),
            "{}",
            out.text
        );
        let meta = out.structured_content.unwrap();
        assert_eq!(meta["scan_complete"], false, "{meta}");
        assert_eq!(
            meta["reasons"],
            serde_json::json!(["call_graph_incomplete"])
        );
    }
}

#[tokio::test]
async fn test_candidates_report_partial_syntax_without_a_named_seed() {
    let ws = TempDirGuard::new("candidate-anonymous");
    ws.write("api.ts", "export default () => 1;\n");
    let out = run_affected_tests(
        vec!["api.ts".into()],
        None,
        ws.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert!(
        !out.is_error && out.text.contains("Call graph incomplete"),
        "{}",
        out.text
    );
    assert_eq!(out.structured_content.unwrap()["scan_complete"], false);
}

#[tokio::test]
async fn test_candidates_report_omission_when_only_checks_fit() {
    let ws = TempDirGuard::new("candidate-budget");
    ws.write("Cargo.toml", "[package]\nname = 'sample'\n");
    ws.write(
        "src/lib.rs",
        "pub fn target() {}\n#[test]\nfn check() { target(); }\n",
    );
    let query = |config| {
        run_affected_tests(
            vec!["src/lib.rs".into()],
            None,
            ws.path(),
            config,
            Arc::new(TreeSitterAstAnalyzer),
        )
    };
    let full = query(ToolRuntimeConfig::default()).await;
    let (checks, _) = full.text.split_once("\n## Test candidates").unwrap();
    let small = query(ToolRuntimeConfig::with_inline_max_bytes(checks.len() + 30)).await;
    assert!(
        small.text.contains("cargo test") && !small.text.contains("Test candidates"),
        "{}",
        small.text
    );
    assert_eq!(small.structured_content.unwrap()["results_omitted"], true);
}

#[tokio::test]
async fn test_candidates_traverse_helpers_without_recommending_them() {
    for (source, code, tests, cases, expected) in [
        (
            "api.py",
            "def target(): pass\n",
            "test_api.py",
            "from api import target\ndef setup_data(): target()\ndef test_api(): setup_data()\n",
            "test_api",
        ),
        (
            "api.go",
            "package api\nfunc Target() {}\n",
            "api_test.go",
            "package api\nimport \"testing\"\nfunc Testhelper() { Target() }\nfunc TestAPI(t *testing.T) { Testhelper() }\n",
            "TestAPI",
        ),
        (
            "api.ts",
            "export function target() {}\n",
            "api.test.ts",
            "import {target} from './api';\nfunction setup() {target()}\nfunction checkApi() {setup()}\n// test('fake', setup);\ntest('works', checkApi);\n",
            "checkApi",
        ),
        (
            "Api.java",
            "class Api { static void target() {} }\n",
            "ApiTest.java",
            "class ApiTest {\nvoid setup() { Api.target(); }\n@Test\nvoid works() { setup(); }\n}\n",
            "works",
        ),
        (
            "Api.cs",
            "class Api { public static void Target() {} }\n",
            "ApiTests.cs",
            "class ApiTests {\nvoid Setup() { Api.Target(); }\n[Fact]\npublic void Works() { Setup(); }\n}\n",
            "Works",
        ),
    ] {
        let ws = TempDirGuard::new("candidate-helpers");
        match source {
            "api.py" => ws.write("pyproject.toml", "[tool.pytest.ini_options]\n"),
            "api.go" => ws.write("go.mod", "module sample\n"),
            _ => {}
        }
        ws.write(source, code);
        ws.write(tests, cases);
        let out = crate::run_analyze(
            serde_json::json!({"action":"affected_tests","paths":[source]}),
            ws.path(),
            ToolRuntimeConfig::default(),
            Arc::new(TreeSitterAstAnalyzer),
        )
        .await;
        assert!(
            !out.is_error && out.text.contains(&format!("  {expected} (2 hops)")),
            "{}",
            out.text
        );
        assert!(!out.text.contains("(1 hop)"), "{}", out.text);
    }
}

#[tokio::test]
async fn history_impact_reports_only_current_test_files_and_respects_diff_scopes() {
    let ws = TempDirGuard::new("affected-history");
    run_git_sync(ws.path(), &["init", "-q"]);
    for (index, title) in ["first", "format: normalize", "last"].iter().enumerate() {
        let source = format!("let n = {index};\n");
        ws.write("tools/plug[1].js", &source);
        if index == 1 {
            ws.write("tests/aaa.test.js", &source);
        } else {
            ws.write("tests/flow.test.js", &source);
        }
        run_git_sync(ws.path(), &["add", "."]);
        run_git_sync(ws.path(), &["commit", "-qm", title]);
    }
    ws.write("tools/plug[1].js", "let n = 3;\n");
    for paths in [vec!["tools/plug[1].js"], vec!["."], vec![]] {
        let mut request = serde_json::json!({"action":"affected_tests","history_impact":true});
        if !paths.is_empty() {
            request["paths"] = serde_json::json!(paths);
        }
        let query = |request| {
            crate::run_analyze(
                request,
                ws.path(),
                ToolRuntimeConfig::default(),
                Arc::new(TreeSitterAstAnalyzer),
            )
        };
        let out = query(request.clone()).await;
        let (checks, history) = out
            .text
            .split_once("\n## History")
            .unwrap_or_else(|| panic!("{}", out.text));
        assert!(history.contains("tests/flow.test.js (2/3"), "{history}");
        assert!(
            history.find("flow.test").unwrap() < history.find("aaa.test").unwrap(),
            "{history}"
        );
        request["history_impact"] = serde_json::json!(false);
        let without_history = query(request).await;
        assert_eq!(checks, without_history.text);
        if paths == ["."] {
            assert!(
                without_history.text.contains("tests/flow.test.js"),
                "{}",
                without_history.text
            );
        }
    }
}

#[tokio::test]
async fn affected_tests_does_not_link_unrelated_rust_tests_modules_by_stem() {
    let ws = TempDirGuard::new("affected-tests-stem");
    for name in ["local", "unrelated"] {
        ws.write(
            &format!("crates/{name}/Cargo.toml"),
            &format!("[package]\nname = '{name}'\n"),
        );
        ws.write(&format!("crates/{name}/src/lib.rs"), "mod tests;\n");
        ws.write(
            &format!("crates/{name}/src/tests.rs"),
            "#[test]\nfn check() {}\n",
        );
    }
    let out = run_affected_tests(
        vec!["crates/local/src/tests.rs".into()],
        None,
        ws.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert!(out.text.contains("-p local"), "{}", out.text);
    assert!(!out.text.contains("unrelated"), "{}", out.text);
}

#[tokio::test]
async fn owner_and_direct_tests_precede_module_candidates_and_transitive_dependents() {
    let ws = TempDirGuard::new("affected-tiers");
    ws.write("Cargo.toml", "[package]\nname = 'z-owner'\n");
    ws.write("src/lib.rs", "pub fn demo() {}\n");
    ws.write("package.json", r#"{"devDependencies":{"vitest":"1"}}"#);
    ws.write("src/model.ts", "export const model = 1;\n");
    ws.write("src/bridge.ts", "export {model} from './model';\n");
    ws.write("tests/a.test.ts", "import {model} from '../src/bridge';\n");
    ws.write("tests/model.test.ts", "export const unrelated = 0;\n");
    ws.write(
        "tests/z.test.ts",
        "import {model} from '../src/model';\nimport './a.test';\n",
    );
    let engine = agyrs_core::workspace::WorkspaceEngine::global();
    for workspace_engine in [None, Some(engine), Some(engine)] {
        let out = run_affected_tests(
            vec!["src/model.ts".into(), "src/lib.rs".into()],
            None,
            ws.path(),
            ToolRuntimeConfig {
                workspace_engine,
                ..Default::default()
            },
            Arc::new(TreeSitterAstAnalyzer),
        )
        .await;
        let checks: Vec<_> = out
            .text
            .lines()
            .filter(|line| line.starts_with("- "))
            .collect();
        assert_eq!(checks.len(), 4, "{}", out.text);
        for (line, expected) in checks.iter().zip([
            "cargo test -p z-owner --lib — T1:",
            "z.test.ts — T1:",
            "model.test.ts — T2:",
            "a.test.ts — T3:",
        ]) {
            assert!(line.contains(expected), "{}", out.text);
        }
    }
}

#[tokio::test]
async fn cargo_dedup_respects_package_target_and_explicit_test_opt_out() {
    let ws = TempDirGuard::new("affected-cargo-dedup");
    ws.write("Cargo.toml", "[workspace]\nmembers = ['crates/*']\n");
    for name in ["app", "app-extra"] {
        ws.write(
            &format!("crates/{name}/Cargo.toml"),
            &format!("[package]\nname = '{name}'\n"),
        );
        ws.write(&format!("crates/{name}/src/lib.rs"), "pub fn demo() {}\n");
    }
    ws.write("crates/app/src/main.rs", "fn main() {}\n");
    ws.write("crates/app/tests/flow.rs", "#[test] fn flow() {}\n");
    let mut paths = vec![
        "crates/app/src/lib.rs".to_owned(),
        "crates/app/tests/flow.rs".to_owned(),
        "crates/app-extra/src/lib.rs".to_owned(),
    ];
    for (broad, disabled) in [(false, false), (true, false), (true, true)] {
        if broad && !disabled {
            paths.push("crates/app/src/main.rs".to_owned());
        }
        if disabled {
            ws.write(
                "crates/app/Cargo.toml",
                "[package]\nname = 'app'\n[[test]]\nname = 'flow'\ntest = false\n",
            );
        }
        let out = run_affected_tests(
            paths.clone(),
            None,
            ws.path(),
            ToolRuntimeConfig::default(),
            Arc::new(TreeSitterAstAnalyzer),
        )
        .await;
        assert_eq!(out.text.matches("compilation only").count(), 1);
        assert!(
            out.text.contains("cargo test -p app-extra --lib"),
            "{}",
            out.text
        );
        assert_eq!(
            out.text.contains("cargo test -p app —"),
            broad,
            "{}",
            out.text
        );
        assert_eq!(
            out.text.contains("--test flow"),
            !broad || disabled,
            "{}",
            out.text
        );
        if !disabled {
            assert_eq!(
                out.text.contains("cargo test -p app --lib"),
                !broad,
                "{}",
                out.text
            );
        }
    }
}

#[tokio::test]
async fn go_recursive_checks_only_subsume_packages_in_the_same_module() {
    let ws = TempDirGuard::new("affected-go-dedup");
    ws.write("go.mod", "module example.com/app\n");
    ws.write("api/nested/go.mod", "module example.com/nested\n");
    let paths = [
        "api/core.go",
        "api/sub/sub.go",
        "api/nested/entry.go",
        "api-v2/core.go",
    ];
    for path in paths {
        ws.write(path, "package demo\n");
    }
    let out = run_affected_tests(
        paths.into_iter().map(str::to_owned).collect(),
        None,
        ws.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert!(out.text.contains("go test ./api/..."), "{}", out.text);
    assert!(out.text.contains("go test ./api-v2/..."), "{}", out.text);
    assert!(
        out.text.contains("cd ./api/nested && go test ./..."),
        "{}",
        out.text
    );
    assert!(!out.text.contains("./api/sub/..."), "{}", out.text);
}

#[tokio::test]
async fn follows_three_reverse_edges_and_separates_package_and_name_evidence() {
    let ws = TempDirGuard::new("affected");
    ws.write(
        "Cargo.toml",
        "[package]\nname=\"local-lib\"\nversion=\"0.1.0\"\n",
    );
    ws.write(
        "src/lib.rs",
        "pub fn local() {}\n#[test]\nfn has_test() {}\n",
    );
    ws.write(
        "web/package.json",
        r#"{"name":"web","devDependencies":{"vitest":"1"}}"#,
    );
    ws.write("web/src/a b.ts", "export const a = 1;");
    ws.write("web/src/b.ts", "export {a} from './a b';");
    ws.write("web/src/c.ts", "export {a} from './b';");
    ws.write("web/test/client.spec.ts", "import {a} from '../src/c';");
    ws.write("web/test/a b.test.ts", "export const noImport = 0;");
    ws.write("web/test/bad$(x).spec.ts", "import {a} from '../src/c';");
    let out = run_affected_tests(
        vec!["web/src/a b.ts".into(), "src/lib.rs".into()],
        None,
        ws.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    assert!(
        out.text.contains("[dep-graph]") && out.text.contains("client.spec.ts"),
        "{}",
        out.text
    );
    assert!(
        out.text
            .lines()
            .any(|line| line.contains("[candidate]") && line.contains("a b.test.ts")),
        "{}",
        out.text
    );
    assert!(
        out.text.contains("cargo test -p local-lib --lib"),
        "{}",
        out.text
    );
    assert!(!out.text.contains("bad$(x)"), "{}", out.text);
}

#[tokio::test]
async fn diff_test_recommendations_are_opt_in_with_the_same_default_budget() {
    let ws = TempDirGuard::new("affected-diff");
    ws.write("src/alpha.py", "def alpha(): return 1\n");
    ws.write("tests/test_alpha.py", "from src.alpha import alpha\n");
    run_git_sync(ws.path(), &["init", "-q"]);
    run_git_sync(ws.path(), &["add", "."]);
    run_git_sync(ws.path(), &["commit", "-qm", "base"]);
    ws.write("src/alpha.py", "def alpha(): return 2\n");
    for with_tests in [false, true] {
        let out = run_diff_impact_request(
            DiffImpactRequest {
                with_tests,
                ..DiffImpactRequest::default()
            },
            ws.path(),
            ToolRuntimeConfig::default(),
            Arc::new(TreeSitterAstAnalyzer),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert_eq!(
            out.text.contains("Suggested Checks"),
            with_tests,
            "{}",
            out.text
        );
        assert_eq!(out.text.contains("pytest"), with_tests, "{}", out.text);
    }
}

#[tokio::test]
async fn identifies_go_package_rust_integration_and_js_manifest_targets_without_git() {
    let ws = TempDirGuard::new("affected-packages");
    ws.write(
        "crates/a/Cargo.toml",
        "[package]\nname=\"my-crate\"\nversion=\"0.1.0\"\n",
    );
    ws.write("crates/a/tests/flow/main.rs", "#[test]\nfn contract() {}\n");
    ws.write("svc/go.mod", "module example.com/svc\n");
    ws.write("svc/adder/lib.go", "package adder\n");
    ws.write(
        "web/package.json",
        r#"{"name":"app","scripts":{"test":"node --test"}}"#,
    );
    ws.write("web/tests/app.test.js", "console.log('ok');");
    let out = run_affected_tests(
        vec![
            "crates/a/tests/flow/main.rs".into(),
            "svc/adder/lib.go".into(),
            "web/package.json".into(),
        ],
        None,
        ws.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    assert!(
        out.text.contains("cargo test -p my-crate --test flow"),
        "{}",
        out.text
    );
    assert!(out.text.contains("go test ./adder/..."), "{}", out.text);
    assert!(
        out.text
            .lines()
            .any(|l| l.contains("[pkg-scope]") && l.contains("node --test ./tests/app.test.js")),
        "{}",
        out.text
    );
}

#[tokio::test]
async fn finds_js_directory_tests_and_cargo_contracts_without_project_specific_names() {
    let ws = TempDirGuard::new("affected-contracts");
    ws.write("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n");
    ws.write(
        "crates/app/Cargo.toml",
        "[package]\nname=\"demo\"\nversion=\"0.1.0\"\n",
    );
    ws.write(
        "crates/app/src/lib.rs",
        "pub mod schemas;\n#[cfg(test)] mod contract_tests;\n",
    );
    ws.write("crates/app/src/schemas.rs", "pub const COUNT: usize = 2;\n");
    ws.write(
        "crates/app/src/contract_tests.rs",
        "#[test]\nfn reads_template() { assert_ne!(\"assets/data.json\", \"\"); }",
    );
    ws.write(
        "crates/app/tests/contract_snapshot.rs",
        "#[test]\nfn snapshot() {}",
    );
    ws.write("assets/data.json", "{}");
    ws.write("web/package.json", r#"{"scripts":{"test":"vitest"}}"#);
    ws.write(
        "web/tests/client.mjs",
        "import assert from 'node:assert/strict';\nfunction configure() {}\nconfigure();\n(() => configure())();\nexport class Client { check() { assert.ok(true); } }",
    );
    ws.write(
        "web/__tests__/check.ts",
        "import { Client } from '../tests/client.mjs';\nimport { test } from 'vitest';\ntest('client works', () => new Client().check());",
    );
    ws.write(
        "web/tests/check.mjs",
        "import { Client } from './client.mjs';\nimport assert from 'node:assert/strict';\n(() => assert.ok(new Client()))();",
    );
    for (path, expected) in [
        (
            "assets/data.json",
            &["cargo test -p demo --lib contract_tests"][..],
        ),
        (
            "crates/app/src/schemas.rs",
            &["cargo test -p demo --test contract_snapshot"][..],
        ),
        (
            "web/package.json",
            &["./__tests__/check.ts", "./tests/check.mjs"][..],
        ),
        (
            "web/tests/client.mjs",
            &["./__tests__/check.ts", "./tests/check.mjs"][..],
        ),
    ] {
        let out = run_affected_tests(
            vec![path.into()],
            None,
            ws.path(),
            ToolRuntimeConfig::default(),
            Arc::new(TreeSitterAstAnalyzer),
        )
        .await;
        for target in expected {
            assert!(out.text.contains(target), "{path}: {}", out.text);
        }
        assert!(!out.text.contains("./tests/client.mjs"), "{}", out.text);
        assert!(!out.text.contains("cd ./crates/app"), "{}", out.text);
    }
}

#[tokio::test]
async fn js_directory_tests_require_more_than_cli_guards_or_regexp_calls() {
    let ws = TempDirGuard::new("affected-js-entrypoints");
    ws.write("package.json", r#"{"scripts":{"test":"node --test"}}"#);
    let cases = [
        (
            "driver.mjs",
            "if (!process.argv[2]) throw new Error('input path required');",
            false,
        ),
        (
            "launcher.mjs",
            "async function main() { console.log(process.argv[2]); } await main();",
            false,
        ),
        (
            "inside.mjs",
            "import assert from 'node:assert'; function main() { assert.ok(true); } main();",
            true,
        ),
        (
            "arrow.mjs",
            "import assert from 'node:assert'; const main = () => assert.ok(true); main();",
            true,
        ),
        (
            "uninvoked.mjs",
            "function main() { assert.ok(true); } export {main};",
            false,
        ),
        (
            "recursive.mjs",
            "function main() { main(); } main();",
            false,
        ),
        ("literal.js", "const ok = /ok/.test('ok');", false),
        ("pattern.mjs", "const re = /ok/; re.test('ok');", false),
        ("matcher.js", "new RegExp('ok').test('ok');", false),
        (
            "helper.mjs",
            "const rule = { test(value) { return !!value; } }; rule.test('ok');",
            false,
        ),
        (
            "checks.mjs",
            "import * as node from 'node:test'; node.test('works', () => {});",
            true,
        ),
        (
            "handlers.mjs",
            "import * as node from 'node:test'; function check() {} node.test('works', check);",
            true,
        ),
        (
            "unnamed.mjs",
            "import * as runner from 'node:test'; function check() {} runner.test(check);",
            true,
        ),
        (
            "common.cjs",
            "const runner = require('node:test'); function check() {} runner.test(check);",
            true,
        ),
        (
            "dynamic.mjs",
            "import runner from './runner.mjs'; const title = 'works'; function check() {} runner.test(title, check);",
            true,
        ),
        (
            "unrelated.mjs",
            "import * as runner from 'node:test'; const re = /ok/; re.test(process.argv[2]);",
            false,
        ),
        (
            "focused.mjs",
            "import test from 'node:test'; test.only('works', () => {});",
            true,
        ),
        (
            "validate.mjs",
            "import assert from 'node:assert/strict'; assert.ok(/ok/.test('ok'));",
            true,
        ),
        ("driver.test.mjs", "import './checks.mjs';", true),
    ];
    let mut changed = Vec::new();
    for (name, source, _) in cases {
        let path = format!("tests/{name}");
        ws.write(&path, source);
        changed.push(path);
    }
    let out = run_affected_tests(
        changed,
        None,
        ws.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    for (name, _, expected) in cases {
        assert_eq!(
            out.text.contains(&format!("node --test ./tests/{name}")),
            expected,
            "{name}: {}",
            out.text
        );
    }
}

#[tokio::test]
async fn thin_binary_recommendation_runs_package_tests_and_explains_zero_cases() {
    let ws = TempDirGuard::new("affected-thin-bin");
    ws.write(
        "Cargo.toml",
        "[package]\nname=\"thin\"\nversion=\"0.1.0\"\nedition=\"2021\"\n",
    );
    ws.write("src/main.rs", "fn main() {}\n");
    for cases in [false, true] {
        if cases {
            ws.write("src/lib.rs", "#[test]\nfn library_case() {}\n");
            ws.write("tests/cli.rs", "#[test]\nfn cli_case() {}\n");
        }
        let suggestion = run_affected_tests(
            vec!["src/main.rs".into()],
            None,
            ws.path(),
            ToolRuntimeConfig::default(),
            Arc::new(TreeSitterAstAnalyzer),
        )
        .await;
        assert!(!suggestion.is_error, "{}", suggestion.text);
        let args = suggestion
            .text
            .lines()
            .find_map(|line| {
                line.strip_prefix("- [pkg-scope] cargo ")?
                    .split_once(" — ")
                    .map(|(command, _)| command)
            })
            .expect("Cargo package command");
        let result = std::process::Command::new(env!("CARGO"))
            .args(args.split_ascii_whitespace())
            .env("CARGO_TARGET_DIR", ws.path().join("target"))
            .env("CARGO_NET_OFFLINE", "true")
            .current_dir(ws.path())
            .output()
            .expect("run suggested Cargo command");
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let output = String::from_utf8_lossy(&result.stdout);
        if cases {
            assert!(
                output.contains("test library_case ... ok")
                    && output.contains("test cli_case ... ok"),
                "{args}: {output}"
            );
        } else {
            assert!(output.contains("running 0 tests"), "{output}");
            assert!(
                suggestion.text.contains("compilation only"),
                "{}",
                suggestion.text
            );
        }
    }
}

#[tokio::test]
async fn deleted_integration_targets_do_not_generate_stale_cargo_commands() {
    let ws = TempDirGuard::new("affected-deleted");
    ws.write(
        "Cargo.toml",
        "[package]\nname=\"sample\"\nversion=\"0.1.0\"\n",
    );
    ws.write("src/lib.rs", "pub fn api() {}\n");
    ws.write("tests/old.rs", "#[test]\nfn old() {}\n");
    run_git_sync(ws.path(), &["init", "-q"]);
    run_git_sync(ws.path(), &["add", "."]);
    run_git_sync(ws.path(), &["commit", "-qm", "base"]);
    std::fs::remove_file(ws.path().join("tests/old.rs")).expect("remove old target");
    let out = run_affected_tests(
        Vec::new(),
        Some("HEAD".into()),
        ws.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.contains("cargo test -p sample"), "{}", out.text);
    assert!(!out.text.contains("--test old"), "{}", out.text);
}

#[tokio::test]
async fn truncated_reverse_graph_keeps_test_discovery_partial_and_uncached() {
    let ws = TempDirGuard::watched("affected-oversized-importer");
    ws.write("package.json", r#"{"devDependencies":{"vitest":"1"}}"#);
    ws.write("src/foo.ts", "export const foo = 1;\n");
    ws.write(
        "tests/integration.test.ts",
        &format!(
            "import {{foo}} from '../src/foo';\n//{}",
            "x".repeat(2 * 1024 * 1024)
        ),
    );
    run_git_sync(ws.path(), &["init", "-q"]);
    run_git_sync(ws.path(), &["add", "."]);
    run_git_sync(ws.path(), &["commit", "-qm", "base"]);
    ws.write("src/foo.ts", "export const foo = 2;\n");

    let assert_partial = |out: agyrs_core::ToolOutput| {
        assert!(!out.is_error, "{}", out.text);
        let meta = out.structured_content.unwrap();
        assert_eq!(meta["complete"], false, "{meta}");
        assert_eq!(meta["scan_complete"], false, "{meta}");
        assert_eq!(meta["reasons"], serde_json::json!(["test_discovery_limit"]));
    };
    let engine = agyrs_core::workspace::WorkspaceEngine::global();
    let warm = ToolRuntimeConfig::default().with_workspace_engine(Some(engine));
    for cfg in [ToolRuntimeConfig::default(), warm] {
        let out = run_affected_tests(
            vec!["src/foo.ts".into()],
            None,
            ws.path(),
            cfg,
            Arc::new(TreeSitterAstAnalyzer),
        )
        .await;
        assert_partial(out);
    }
    let repo = engine.get_or_create_repo(ws.path());
    let key = crate::diff_impact::register_post_sync_hook(repo.root().to_owned(), || {});
    let out = run_diff_impact_request(
        DiffImpactRequest {
            with_tests: true,
            with_callers: false,
            ..Default::default()
        },
        repo.root(),
        warm,
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    repo.stop_watcher();
    assert_partial(out);
    assert!(
        engine
            .get_diff_cache(key.get().expect("diff cache key"))
            .is_none()
    );
}

#[tokio::test]
async fn verified_warm_graph_answers_do_not_cross_with_tests_modes() {
    let ws = TempDirGuard::new("affected-warm");
    ws.write("web/a.ts", "export const a=1;\n");
    ws.write("web/consumer.test.ts", "import {a} from './a';\n");
    ws.write("web/package.json", r#"{"devDependencies":{"jest":"1"}}"#);
    run_git_sync(ws.path(), &["init", "-q"]);
    run_git_sync(ws.path(), &["add", "."]);
    run_git_sync(ws.path(), &["commit", "-qm", "base"]);
    ws.write("web/a.ts", "export const a=2;\n");
    for with_tests in [false, true, false, true] {
        let out = run_diff_impact_request(
            DiffImpactRequest {
                with_tests,
                ..DiffImpactRequest::default()
            },
            ws.path(),
            ToolRuntimeConfig {
                workspace_engine: Some(agyrs_core::workspace::WorkspaceEngine::global()),
                ..Default::default()
            },
            Arc::new(TreeSitterAstAnalyzer),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert_eq!(
            out.text.contains("jest --runTestsByPath"),
            with_tests,
            "{}",
            out.text
        );
    }
}

#[tokio::test]
async fn monorepo_js_subpackages_inherit_root_vitest_and_jest_runners() {
    let ws_vitest = TempDirGuard::new("affected-mono-vitest");
    ws_vitest.write(
        "package.json",
        r#"{"name":"mono-vitest","private":true,"devDependencies":{"vitest":"2.0.0"}}"#,
    );
    ws_vitest.write("packages/web/package.json", r#"{"name":"@acme/web"}"#);
    ws_vitest.write(
        "packages/web/src/calc.ts",
        "export const calc = (x: number) => x + 1;\n",
    );
    ws_vitest.write(
        "packages/web/test/calc.test.ts",
        "import { calc } from '../src/calc';\n",
    );
    ws_vitest.write(
        "packages/web/test/calc.test.js",
        "export const ok = true;\n",
    );
    ws_vitest.write(
        "packages/legacy/package.json",
        r#"{"name":"@acme/legacy","scripts":{"test":"node --test"}}"#,
    );
    ws_vitest.write(
        "packages/legacy/src/util.js",
        "export const util = () => 1;\n",
    );
    ws_vitest.write(
        "packages/legacy/test/util.test.js",
        "export const ok = true;\n",
    );
    let out = run_affected_tests(
        vec![
            "packages/web/src/calc.ts".into(),
            "packages/legacy/src/util.js".into(),
        ],
        None,
        ws_vitest.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    assert!(
        out.text.lines().any(|line| {
            line.contains("npx --no-install vitest run ./packages/web/test/calc.test.ts")
                && line.contains("(package @acme/web)")
                && !line.contains("cd ./packages/web")
        }),
        "{}",
        out.text
    );
    assert!(
        out.text.lines().any(|line| {
            line.contains("npx --no-install vitest run ./packages/web/test/calc.test.js")
                && line.contains("(package @acme/web)")
                && !line.contains("cd ./packages/web")
        }),
        "{}",
        out.text
    );
    assert!(
        !out.text.contains("node --test ./test/calc.test.js")
            && !out
                .text
                .contains("node --test ./packages/web/test/calc.test.js"),
        "{}",
        out.text
    );
    assert!(
        out.text.lines().any(|line| {
            line.contains("cd ./packages/legacy && node --test ./test/util.test.js")
                && line.contains("(package @acme/legacy)")
        }),
        "{}",
        out.text
    );

    let ws_jest = TempDirGuard::new("affected-mono-jest");
    ws_jest.write(
        "package.json",
        r#"{"name":"mono-jest","scripts":{"test":"jest"}}"#,
    );
    ws_jest.write("packages/ui/package.json", r#"{"name":"@acme/ui"}"#);
    ws_jest.write("packages/ui/src/btn.ts", "export const btn = () => 'ok';\n");
    ws_jest.write(
        "packages/ui/test/btn.spec.ts",
        "import { btn } from '../src/btn';\n",
    );
    ws_jest.write("packages/ui/test/btn.test.mjs", "export const ok = true;\n");
    ws_jest.write(
        "apps/portal/package.json",
        r#"{"name":"portal","devDependencies":{"vitest":"2.0.0"}}"#,
    );
    ws_jest.write(
        "apps/portal/packages/card/package.json",
        r#"{"name":"@portal/card"}"#,
    );
    ws_jest.write(
        "apps/portal/packages/card/src/card.ts",
        "export const card = () => 'ok';\n",
    );
    ws_jest.write(
        "apps/portal/packages/card/test/card.test.ts",
        "import { card } from '../src/card';\n",
    );
    let out = run_affected_tests(
        vec![
            "packages/ui/src/btn.ts".into(),
            "apps/portal/packages/card/src/card.ts".into(),
        ],
        None,
        ws_jest.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    assert!(
        out.text.lines().any(|line| {
            line.contains("npx --no-install jest --runTestsByPath ./packages/ui/test/btn.spec.ts")
                && line.contains("(package @acme/ui)")
                && !line.contains("cd ./packages/ui")
        }),
        "{}",
        out.text
    );
    assert!(
        out.text.lines().any(|line| {
            line.contains("npx --no-install jest --runTestsByPath ./packages/ui/test/btn.test.mjs")
                && line.contains("(package @acme/ui)")
                && !line.contains("cd ./packages/ui")
        }),
        "{}",
        out.text
    );
    assert!(
        out.text.lines().any(|line| {
            line.contains(
                "cd ./apps/portal && npx --no-install vitest run ./packages/card/test/card.test.ts",
            ) && line.contains("(package @portal/card)")
        }),
        "{}",
        out.text
    );
    assert!(!out.text.contains("node --test"), "{}", out.text);

    let ws_plain = TempDirGuard::new("affected-mono-plain");
    ws_plain.write("package.json", r#"{"name":"plain-mono"}"#);
    ws_plain.write("packages/core/package.json", r#"{"name":"@acme/core"}"#);
    ws_plain.write(
        "packages/core/src/math.js",
        "export const add = (a, b) => a + b;\n",
    );
    ws_plain.write(
        "packages/core/test/math.test.js",
        "export const ok = true;\n",
    );
    ws_plain.write(
        "packages/core/test/math.test.ts",
        "export const ok = true;\n",
    );
    let out = run_affected_tests(
        vec!["packages/core/src/math.js".into()],
        None,
        ws_plain.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    assert!(
        out.text.lines().any(|line| {
            line.contains("cd ./packages/core && node --test ./test/math.test.js")
                && line.contains("(package @acme/core)")
        }),
        "{}",
        out.text
    );
    assert!(!out.text.contains("math.test.ts"), "{}", out.text);
}

#[tokio::test]
async fn clean_worktree_reports_no_changes_for_affected_tests_and_diff_impact_with_tests() {
    let ws = TempDirGuard::new("affected-clean");
    ws.write("src/alpha.py", "def alpha(): return 1\n");
    ws.write("tests/test_alpha.py", "from src.alpha import alpha\n");
    run_git_sync(ws.path(), &["init", "-q"]);
    run_git_sync(ws.path(), &["add", "."]);
    run_git_sync(ws.path(), &["commit", "-qm", "base"]);

    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);
    for base in [None, Some("HEAD".to_string())] {
        let affected = run_affected_tests(
            Vec::new(),
            base,
            ws.path(),
            ToolRuntimeConfig::default(),
            Arc::clone(&analyzer),
        )
        .await;
        assert!(!affected.is_error, "{}", affected.text);
        assert_eq!(
            affected.text,
            "No git diff changes detected; no affected tests to suggest."
        );
        assert!(
            !affected.text.contains("No matching test command found"),
            "{}",
            affected.text
        );
    }

    let diff = run_diff_impact_request(
        DiffImpactRequest {
            with_tests: true,
            ..DiffImpactRequest::default()
        },
        ws.path(),
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(!diff.is_error, "{}", diff.text);
    assert_eq!(diff.text, "No git diff changes detected.");
    assert!(
        !diff.text.contains("Suggested Checks")
            && !diff.text.contains("No matching test command found"),
        "{}",
        diff.text
    );
}

#[tokio::test]
async fn affected_tests_infers_external_repo_root_from_absolute_paths_and_rejects_cross_repo() {
    let repo_a = TempDirGuard::new("affected-abs-a");
    let repo_b = TempDirGuard::new("affected-abs-b");
    run_git_sync(repo_a.path(), &["init", "-q"]);
    run_git_sync(repo_b.path(), &["init", "-q"]);

    repo_a.write("src/a.py", "def a(): return 1\n");
    repo_b.write(
        "Cargo.toml",
        "[package]\nname=\"remote-lib\"\nversion=\"0.1.0\"\n",
    );
    repo_b.write("src/lib.rs", "pub fn calc() -> i32 { 1 }\n");
    repo_b.write("src/helper.rs", "pub fn help() -> i32 { 2 }\n");
    repo_b.write("tests/calc_it.rs", "#[test]\nfn it_works() {}\n");

    let abs_b_lib = repo_b
        .path()
        .join("src/lib.rs")
        .to_string_lossy()
        .into_owned();
    let abs_b_helper = repo_b
        .path()
        .join("src/helper.rs")
        .to_string_lossy()
        .into_owned();
    let abs_a = repo_a
        .path()
        .join("src/a.py")
        .to_string_lossy()
        .into_owned();
    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);

    let ok = run_affected_tests(
        vec![abs_b_lib.clone(), abs_b_helper],
        None,
        repo_a.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!ok.is_error, "{}", ok.text);
    assert!(
        ok.text.contains("cargo test -p remote-lib --lib"),
        "expected inferred repo_b root to yield cargo test command:\n{}",
        ok.text
    );

    let cross = run_affected_tests(
        vec![abs_a, abs_b_lib],
        None,
        repo_a.path(),
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(cross.is_error, "expected cross-repo error: {}", cross.text);
    assert!(
        cross.text.contains("Path outside workspace"),
        "{}",
        cross.text
    );
}

#[tokio::test]
async fn pytest_subprojects_cd_into_nearest_marker_directory() {
    let ws = TempDirGuard::new("affected-pytest-subdirs");
    ws.write("pyproject.toml", "[project]\nname = \"root-py\"\n");
    ws.write("src/root_mod.py", "def run(): return 1\n");
    ws.write("tests/test_root_mod.py", "from src.root_mod import run\n");

    ws.write("services/api/pyproject.toml", "[project]\nname = \"api\"\n");
    ws.write("services/api/app/orders.py", "def total(): return 2\n");
    ws.write(
        "services/api/tests/test_orders.py",
        "from app.orders import total\n",
    );

    ws.write("services/worker/pytest.ini", "[pytest]\naddopts = -q\n");
    ws.write("services/worker/jobs.py", "def tick(): return 3\n");
    ws.write(
        "services/worker/tests/test_jobs.py",
        "from jobs import tick\n",
    );

    ws.write("services/legacy/setup.cfg", "[tool:pytest]\n");
    ws.write("services/legacy/calc.py", "def add(a, b): return a + b\n");
    ws.write(
        "services/legacy/tests/test_calc.py",
        "from calc import add\n",
    );

    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);
    let out = run_affected_tests(
        vec![
            "src/root_mod.py".into(),
            "services/api/app/orders.py".into(),
            "services/worker/jobs.py".into(),
            "services/legacy/calc.py".into(),
        ],
        None,
        ws.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    assert!(
        out.text
            .lines()
            .any(|l| l.contains("pytest ./tests/test_root_mod.py") && !l.contains("cd ./")),
        "root pyproject.toml must not emit cd:\n{}",
        out.text
    );
    assert!(
        out.text
            .contains("cd ./services/api && pytest ./tests/test_orders.py"),
        "{}",
        out.text
    );
    assert!(
        out.text
            .contains("cd ./services/worker && pytest ./tests/test_jobs.py"),
        "{}",
        out.text
    );
    assert!(
        out.text
            .contains("cd ./services/legacy && pytest ./tests/test_calc.py"),
        "{}",
        out.text
    );

    let ini_out = run_affected_tests(
        vec!["services/worker/pytest.ini".into()],
        None,
        ws.path(),
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(!ini_out.is_error, "{}", ini_out.text);
    assert!(
        ini_out.text.lines().any(|l| {
            l.contains("[pkg-scope]")
                && l.contains("cd ./services/worker && pytest ./tests/test_jobs.py")
        }),
        "{}",
        ini_out.text
    );
}

#[tokio::test]
async fn js_ts_detects_bun_tsx_and_node_native_ts_runners() {
    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);

    // 1. Bun (`scripts.test`, `@types/bun`, `bunfig.toml` fallback) & `tsx` (`scripts.test`, `devDependencies`).
    let ws = TempDirGuard::new("affected-bun-tsx");
    ws.write(
        "apps/bun-script/package.json",
        r#"{"name":"bun-script","scripts":{"test":"bun test"}}"#,
    );
    ws.write("apps/bun-script/src/a.ts", "export const a = 1;\n");
    ws.write(
        "apps/bun-script/test/a.test.tsx",
        "import { a } from '../src/a';\n",
    );

    ws.write(
        "apps/bun-dep/package.json",
        r#"{"name":"bun-dep","devDependencies":{"@types/bun":"1.1.0"}}"#,
    );
    ws.write("apps/bun-dep/src/b.ts", "export const b = 2;\n");
    ws.write(
        "apps/bun-dep/test/b.test.ts",
        "import { b } from '../src/b';\n",
    );

    ws.write("apps/bun-cfg/bunfig.toml", "[test]\n");
    ws.write("apps/bun-cfg/src/c.ts", "export const c = 3;\n");
    ws.write(
        "apps/bun-cfg/test/c.test.mts",
        "import { c } from '../src/c';\n",
    );

    ws.write(
        "apps/tsx-script/package.json",
        r#"{"name":"tsx-script","scripts":{"test":"tsx --test"}}"#,
    );
    ws.write("apps/tsx-script/src/d.ts", "export const d = 4;\n");
    ws.write(
        "apps/tsx-script/test/d.test.ts",
        "import { d } from '../src/d';\n",
    );

    ws.write(
        "apps/tsx-dep/package.json",
        r#"{"name":"tsx-dep","devDependencies":{"tsx":"4.19.0"}}"#,
    );
    ws.write("apps/tsx-dep/src/e.ts", "export const e = 5;\n");
    ws.write(
        "apps/tsx-dep/test/e.test.cts",
        "import { e } from '../src/e';\n",
    );

    let out = run_affected_tests(
        vec![
            "apps/bun-script/src/a.ts".into(),
            "apps/bun-dep/src/b.ts".into(),
            "apps/bun-cfg/src/c.ts".into(),
            "apps/tsx-script/src/d.ts".into(),
            "apps/tsx-dep/src/e.ts".into(),
        ],
        None,
        ws.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    for expected in [
        "cd ./apps/bun-script && bun test ./test/a.test.tsx",
        "cd ./apps/bun-dep && bun test ./test/b.test.ts",
        "cd ./apps/bun-cfg && bun test ./test/c.test.mts",
        "cd ./apps/tsx-script && npx --no-install tsx --test ./test/d.test.ts",
        "cd ./apps/tsx-dep && npx --no-install tsx --test ./test/e.test.cts",
    ] {
        assert!(
            out.text.contains(expected),
            "missing {expected}:\n{}",
            out.text
        );
    }

    // 2. Node 22+ native `.ts`/`.mts`/`.cts` via `engines.node` and explicit strip-types script,
    //    while older `engines.node` and `.tsx` remain excluded without a TS runner.
    let ws_node = TempDirGuard::new("affected-node-native-ts");
    ws_node.write(
        "pkgs/node22/package.json",
        r#"{"name":"node22","engines":{"node":">=22.6.0"}}"#,
    );
    ws_node.write("pkgs/node22/src/ok.ts", "export const ok = 1;\n");
    ws_node.write(
        "pkgs/node22/test/ok.test.ts",
        "import { ok } from '../src/ok';\n",
    );
    ws_node.write(
        "pkgs/node22/test/ok.test.mts",
        "import { ok } from '../src/ok';\n",
    );
    ws_node.write(
        "pkgs/node22/test/ok.test.tsx",
        "import { ok } from '../src/ok';\n",
    );

    ws_node.write(
        "pkgs/node20/package.json",
        r#"{"name":"node20","engines":{"node":">=20.0.0"}}"#,
    );
    ws_node.write("pkgs/node20/src/old.ts", "export const old = 1;\n");
    ws_node.write(
        "pkgs/node20/test/old.test.ts",
        "import { old } from '../src/old';\n",
    );

    ws_node.write(
        "pkgs/strip/package.json",
        r#"{"name":"strip","scripts":{"test":"node --experimental-strip-types --test"}}"#,
    );
    ws_node.write("pkgs/strip/src/s.ts", "export const s = 1;\n");
    ws_node.write(
        "pkgs/strip/test/s.test.ts",
        "import { s } from '../src/s';\n",
    );

    // Vitest in package.json must still win even when `bun.lock` is present as package manager lockfile.
    ws_node.write("pkgs/bun-pm-vitest/bun.lock", "");
    ws_node.write(
        "pkgs/bun-pm-vitest/package.json",
        r#"{"name":"bun-pm","devDependencies":{"vitest":"2.0.0"}}"#,
    );
    ws_node.write("pkgs/bun-pm-vitest/src/v.ts", "export const v = 1;\n");
    ws_node.write(
        "pkgs/bun-pm-vitest/test/v.test.ts",
        "import { v } from '../src/v';\n",
    );

    let out_node = run_affected_tests(
        vec![
            "pkgs/node22/src/ok.ts".into(),
            "pkgs/node20/src/old.ts".into(),
            "pkgs/strip/src/s.ts".into(),
            "pkgs/bun-pm-vitest/src/v.ts".into(),
        ],
        None,
        ws_node.path(),
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(!out_node.is_error, "{}", out_node.text);
    for expected in [
        "cd ./pkgs/node22 && node --test ./test/ok.test.ts",
        "cd ./pkgs/node22 && node --test ./test/ok.test.mts",
        "cd ./pkgs/strip && node --experimental-strip-types --test ./test/s.test.ts",
        "cd ./pkgs/bun-pm-vitest && npx --no-install vitest run ./test/v.test.ts",
    ] {
        assert!(
            out_node.text.contains(expected),
            "missing {expected}:\n{}",
            out_node.text
        );
    }
    assert!(
        !out_node.text.contains("ok.test.tsx") && !out_node.text.contains("old.test.ts"),
        "tsx and node20 ts without runner must stay excluded:\n{}",
        out_node.text
    );
}

#[tokio::test]
async fn unborn_head_guides_to_staged_and_affected_tests_staged_finds_new_tests() {
    let ws = TempDirGuard::new("unborn-head");
    run_git_sync(ws.path(), &["init", "-q"]);
    ws.write(
        "Cargo.toml",
        "[package]\nname=\"unborn-lib\"\nversion=\"0.1.0\"\n",
    );
    ws.write("src/lib.rs", "pub fn calc() -> i32 { 1 }\n");
    ws.write(
        "tests/calc_it.rs",
        "#[test]\nfn it_works() { assert_eq!(unborn_lib::calc(), 1); }\n",
    );
    run_git_sync(ws.path(), &["add", "."]);

    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);

    // 1. `--base HEAD` on unborn repo returns an actionable `--staged` error.
    let err_head = run_diff_impact_request(
        DiffImpactRequest {
            base: Some("HEAD".to_string()),
            ..DiffImpactRequest::default()
        },
        ws.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(
        err_head.is_error,
        "expected error for --base HEAD on unborn"
    );
    assert!(err_head.text.contains("--staged"), "{}", err_head.text);
    assert!(
        err_head.text.contains("Omit --base HEAD"),
        "{}",
        err_head.text
    );

    // 2. Default unstaged diff-impact with staged files on unborn HEAD appends the `--staged` hint.
    let hint_diff = run_diff_impact_request(
        DiffImpactRequest::default(),
        ws.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!hint_diff.is_error, "{}", hint_diff.text);
    assert!(
        hint_diff.text.contains("re-run with --staged"),
        "{}",
        hint_diff.text
    );

    // 3. `affected-tests --staged` discovers the staged tests without HEAD.
    let staged_tests = run_affected_tests_request(
        Vec::new(),
        None,
        true,
        ws.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!staged_tests.is_error, "{}", staged_tests.text);
    assert!(
        staged_tests
            .text
            .contains("cargo test -p unborn-lib --test calc_it"),
        "{}",
        staged_tests.text
    );
}

#[tokio::test]
async fn checks_only_uses_warm_workspace_engine_and_populates_diff_cache() {
    use agyrs_core::workspace::WorkspaceEngine;
    use std::path::Path;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingAnalyzer {
        inner: TreeSitterAstAnalyzer,
        calls: Arc<AtomicUsize>,
    }

    impl agyrs_core::AstAnalyzer for CountingAnalyzer {
        fn is_supported_path(&self, path: &Path) -> bool {
            self.inner.is_supported_path(path)
        }

        fn extract_symbols(&self, path: &Path, lines: &[&str]) -> Vec<agyrs_core::OutlineSymbol> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            self.inner.extract_symbols(path, lines)
        }

        fn analyze_bundle(
            &self,
            path: &Path,
            text: &str,
            req: agyrs_core::AstBundleRequest,
        ) -> agyrs_core::AstBundle {
            self.calls.fetch_add(1, Ordering::Relaxed);
            self.inner.analyze_bundle(path, text, req)
        }
    }

    let ws = TempDirGuard::watched("checks-only-cache");
    ws.write(
        "package.json",
        r#"{"name":"app","devDependencies":{"vitest":"2.0.0"}}"#,
    );
    ws.write("src/a.ts", "export const a = 1;\n");
    ws.write("test/a.test.ts", "import { a } from '../src/a';\n");
    run_git_sync(ws.path(), &["init", "-q"]);
    run_git_sync(ws.path(), &["add", "."]);
    run_git_sync(ws.path(), &["commit", "-qm", "init"]);
    ws.write("src/a.ts", "export const a = 2;\n");

    static ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
    let engine = ENGINE.get_or_init(WorkspaceEngine::new_default);
    let repo = engine.get_or_create_repo(ws.path());
    repo.sync_if_needed(true);
    assert!(
        repo.read_state().watcher_active,
        "result cache requires a watcher"
    );
    let key = crate::diff_impact::register_post_sync_hook(repo.root().to_owned(), || {});
    let calls = Arc::new(AtomicUsize::new(0));
    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(CountingAnalyzer {
        inner: TreeSitterAstAnalyzer,
        calls: Arc::clone(&calls),
    });
    let cfg = ToolRuntimeConfig {
        workspace_engine: Some(engine),
        ..Default::default()
    };

    let first = run_affected_tests_request(
        Vec::new(),
        None,
        false,
        ws.path(),
        cfg,
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!first.is_error, "{}", first.text);
    assert!(
        first.text.contains("vitest run ./test/a.test.ts"),
        "{}",
        first.text
    );
    let key = key.get().expect("cache key captured");
    assert_eq!(
        engine.get_diff_cache(key).as_deref(),
        Some(first.text.as_str())
    );
    let after_first = calls.load(Ordering::Relaxed);

    let second =
        run_affected_tests_request(Vec::new(), None, false, ws.path(), cfg, analyzer).await;
    assert_eq!(second.text, first.text);
    assert_eq!(
        calls.load(Ordering::Relaxed),
        after_first,
        "warm second checks_only run must not re-parse files"
    );
    engine.invalidate_paths(&[ws.path().join("src/a.ts")]);
    let path = ws.path().join("test/new.test.ts");
    let stale_key =
        crate::diff_impact::register_post_sync_hook(repo.root().to_owned(), move || {
            std::fs::write(path, "// newly created test\n").unwrap();
        });
    let stale = run_affected_tests_request(
        Vec::new(),
        None,
        false,
        ws.path(),
        cfg,
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert!(stale.text.contains("new.test.ts"), "{}", stale.text);
    assert!(
        engine
            .get_diff_cache(stale_key.get().expect("stale key"))
            .is_none()
    );
    repo.stop_watcher();
}

#[tokio::test]
async fn rust_has_tests_recognizes_whitespace_and_macro_attrs_without_false_positives() {
    use crate::test_source::rust_source_has_tests;

    for positive in [
        "#[test]\nfn t() {}\n",
        "#[ test ]\nfn t() {}\n",
        "# [ test ]\nfn t() {}\n",
        "#[tokio::test]\nasync fn t() {}\n",
        "#[ tokio :: test ( flavor = \"multi_thread\" , worker_threads = 2 ) ]\nasync fn t() {}\n",
        "#[rstest]\nfn t() {}\n",
        "#[ rstest ( case ( 1 , 2 ) ) ]\nfn t(a: i32, b: i32) {}\n",
        "#[rstest::rstest]\nfn t() {}\n",
        "#[ rstest :: rstest ( case ( 1 ) ) ]\nfn t(a: i32) {}\n",
        "#[async_std::test]\nasync fn t() {}\n",
        "#[ async_std :: test ]\nasync fn t() {}\n",
        "#[cfg(test)]\nmod tests {}\n",
        "#[ cfg ( all ( test , not ( miri ) ) ) ]\nmod tests {}\n",
        "#[allow(dead_code)] #[test]\nfn t() {}\n",
        r#"pub fn quotes() -> [char; 3] { ['\'','中','"'] } #[test] fn after_quotes() {}"#,
        r#"fn mac() { my_macro!('\''|'"'); } #[test] fn after_mac() {}"#,
    ] {
        assert!(
            rust_source_has_tests(positive),
            "expected test detection for:\n{positive}"
        );
    }

    for negative in [
        "pub fn plain() -> i32 { 1 }\n",
        r#"pub fn adjacent_quotes() -> [char; 3] { ['\'','中','"'] }"#,
        r##"pub const LIFETIME_CHAR: &str = r#"#[test]"#; pub fn life<'a>(x: &'a str) -> (char, &'a str) { ('\'', x) }"##,
        "// #[test]\npub fn commented() {}\n",
        "/// Example: #[tokio::test]\npub fn doc_commented() {}\n",
        "/* #[rstest] #[cfg(test)] */\npub fn block_commented() {}\n",
        "pub const SNIPPET: &str = \"#[test]\";\n",
        r##"pub const RAW: &str = r#"#[tokio::test] #[cfg(test)]"#;"##,
        "#[doc = \"#[test]\"]\npub fn doc_attr() {}\n",
        "#[doc = \"#[cfg(test)]\"]\npub fn doc_cfg_attr() {}\n",
        "#[cfg(not(test))]\npub fn non_test_only() {}\n",
        "#[cfg(any(test, doctest))]\npub fn doctest_shared() {}\n",
        "#[test_case(1)]\npub fn custom_attr() {}\n",
        "#[tokio::test_helper]\npub fn custom_tokio_attr() {}\n",
        "#[rstest_custom]\npub fn custom_rstest_attr() {}\n",
    ] {
        assert!(
            !rust_source_has_tests(negative),
            "unexpected false positive for:\n{negative}"
        );
    }

    let ws_pos = TempDirGuard::new("affected-rust-attr-pos");
    ws_pos.write(
        "Cargo.toml",
        "[package]\nname=\"attr-pos\"\nversion=\"0.1.0\"\nedition=\"2024\"\n",
    );
    ws_pos.write("src/lib.rs", "pub mod core;\npub mod async_mod;\n");
    ws_pos.write("src/core.rs", "pub fn core_api() -> i32 { 1 }\n");
    ws_pos.write(
        "src/async_mod.rs",
        "use crate::core::core_api;\n#[ tokio :: test ( flavor = \"multi_thread\" ) ]\nasync fn async_case() { assert_eq!(core_api(), 1); }\n",
    );
    let out_pos = run_affected_tests(
        vec!["src/core.rs".into()],
        None,
        ws_pos.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert!(!out_pos.is_error, "{}", out_pos.text);
    assert!(
        out_pos
            .text
            .contains("[dep-graph] cargo test -p attr-pos --lib"),
        "expected reverse-dependent file with whitespace-tolerant tokio::test to emit [dep-graph]:\n{}",
        out_pos.text
    );

    let ws_neg = TempDirGuard::new("affected-rust-attr-neg");
    ws_neg.write(
        "Cargo.toml",
        "[package]\nname=\"attr-neg\"\nversion=\"0.1.0\"\nedition=\"2024\"\n",
    );
    ws_neg.write("src/lib.rs", "pub mod core;\npub mod comment_only;\n");
    ws_neg.write("src/core.rs", "pub fn core_api() -> i32 { 1 }\n");
    ws_neg.write(
        "src/comment_only.rs",
        "use crate::core::core_api;\n// #[test]\nconst S: &str = \"#[tokio::test]\";\n#[cfg(not(test))]\npub fn helper() -> i32 { core_api() }\n",
    );
    let out_neg = run_affected_tests(
        vec!["src/core.rs".into()],
        None,
        ws_neg.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert!(!out_neg.is_error, "{}", out_neg.text);
    assert!(
        !out_neg.text.contains("[dep-graph]"),
        "comments/strings/cfg(not(test)) must not produce [dep-graph] test evidence:\n{}",
        out_neg.text
    );
}

#[tokio::test]
async fn affected_tests_watcher_active_reflects_post_sync_import_changes_immediately() {
    use agyrs_core::workspace::{RepoHandle, WorkspaceEngine};
    use std::path::PathBuf;
    use std::sync::OnceLock;

    struct WatchedCleanup {
        hook_key: Option<PathBuf>,
        repo: Option<Arc<RepoHandle>>,
        ws: TempDirGuard,
    }
    impl Drop for WatchedCleanup {
        fn drop(&mut self) {
            if let Some(ref key) = self.hook_key {
                crate::diff_impact::clear_post_sync_hook(key);
            }
            if let Some(ref repo) = self.repo {
                repo.stop_watcher();
            }
        }
    }

    static ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
    let engine = ENGINE.get_or_init(WorkspaceEngine::new_default);
    let cfg = ToolRuntimeConfig {
        workspace_engine: Some(engine),
        ..Default::default()
    };
    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);

    let mut guard = WatchedCleanup {
        hook_key: None,
        repo: None,
        ws: TempDirGuard::watched("affected-watcher-imports"),
    };
    run_git_sync(guard.ws.path(), &["init", "-q"]);
    guard.ws.write(
        "package.json",
        r#"{"name":"app","devDependencies":{"vitest":"2.0.0"}}"#,
    );
    guard.ws.write("src/core.ts", "export const core = 1;\n");
    guard.ws.write(
        "test/alpha.test.ts",
        "import { core } from '../src/core';\nexport const a = core;\n",
    );
    guard.ws.write("test/beta.test.ts", "export const b = 1;\n");

    let repo = engine.get_or_create_repo(guard.ws.path());
    let repo_root = repo.root().to_path_buf();
    guard.hook_key = Some(repo_root.clone());
    guard.repo = Some(Arc::clone(&repo));

    repo.sync_if_needed(true);
    assert!(repo.read_state().watcher_active);

    let first = run_affected_tests(
        vec!["src/core.ts".into()],
        None,
        guard.ws.path(),
        cfg,
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!first.is_error, "{}", first.text);
    assert!(
        first.text.contains("vitest run ./test/alpha.test.ts")
            && !first.text.contains("vitest run ./test/beta.test.ts"),
        "{}",
        first.text
    );

    let alpha_path = guard.ws.path().join("test/alpha.test.ts");
    let beta_path = guard.ws.path().join("test/beta.test.ts");
    let _ = crate::diff_impact::register_post_sync_hook(repo_root, move || {
        std::fs::write(
            &alpha_path,
            "// decoupled after sync\nexport const decoupled = 0;\n",
        )
        .expect("decouple alpha.test.ts");
        std::fs::write(
            &beta_path,
            "// coupled after sync\nimport { core } from '../src/core';\nexport const b = core + 100;\n",
        )
        .expect("couple beta.test.ts");
    });

    let second = run_affected_tests(
        vec!["src/core.ts".into()],
        None,
        guard.ws.path(),
        cfg,
        analyzer,
    )
    .await;
    assert!(!second.is_error, "{}", second.text);
    assert!(
        second.text.contains("[dep-graph]")
            && second.text.contains("vitest run ./test/beta.test.ts")
            && !second.text.contains("vitest run ./test/alpha.test.ts"),
        "watcher_active affected_tests must immediately surface post-sync import changes:\n{}",
        second.text
    );
}

#[tokio::test]
async fn cargo_workspace_exclude_only_excludes_matching_members_not_package_exclude_or_comments() {
    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);

    // (a) Root Cargo.toml with `[package].exclude` and a commented `exclude` under `[workspace]`
    //     must still emit root-level `cargo test -p` for workspace members.
    let ws_pkg_exclude = TempDirGuard::new("affected-cargo-pkg-exclude");
    ws_pkg_exclude.write(
        "Cargo.toml",
        r#"[package]
name = "root-pkg"
version = "0.1.0"
exclude = ["fixtures/**", "docs/**"]

[workspace]
# exclude = ["crates/a"]
members = ["crates/*"]
"#,
    );
    ws_pkg_exclude.write(
        "crates/a/Cargo.toml",
        "[package]\nname = \"pkg-a\"\nversion = \"0.1.0\"\n",
    );
    ws_pkg_exclude.write(
        "crates/a/src/lib.rs",
        "pub fn a() -> i32 { 1 }\n#[test]\nfn t() { assert_eq!(a(), 1); }\n",
    );

    let out_a = run_affected_tests(
        vec!["crates/a/src/lib.rs".into()],
        None,
        ws_pkg_exclude.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!out_a.is_error, "{}", out_a.text);
    assert!(
        out_a.text.contains("cargo test -p pkg-a --lib") && !out_a.text.contains("cd ./crates/a"),
        "expected root cargo test command without cd when only [package].exclude/comment mentions exclude:\n{}",
        out_a.text
    );

    // (b) `[workspace].exclude = ["examples/sandbox"]` keeps normal members at root while
    //     falling back to package-local `cd` for the genuinely excluded standalone crate.
    let ws_exclude = TempDirGuard::new("affected-cargo-ws-exclude");
    ws_exclude.write(
        "Cargo.toml",
        r#"[workspace]
members = ["crates/*", "examples/*"]
exclude = ["examples/sandbox"]
"#,
    );
    ws_exclude.write(
        "crates/a/Cargo.toml",
        "[package]\nname = \"pkg-a\"\nversion = \"0.1.0\"\n",
    );
    ws_exclude.write(
        "crates/a/src/lib.rs",
        "pub fn a() -> i32 { 1 }\n#[test]\nfn ta() {}\n",
    );
    ws_exclude.write(
        "examples/demo/Cargo.toml",
        "[package]\nname = \"pkg-demo\"\nversion = \"0.1.0\"\n",
    );
    ws_exclude.write(
        "examples/demo/src/lib.rs",
        "pub fn demo() -> i32 { 2 }\n#[test]\nfn td() {}\n",
    );
    ws_exclude.write(
        "examples/sandbox/Cargo.toml",
        "[package]\nname = \"pkg-sandbox\"\nversion = \"0.1.0\"\n",
    );
    ws_exclude.write(
        "examples/sandbox/src/lib.rs",
        "pub fn sandbox() -> i32 { 3 }\n#[test]\nfn ts() {}\n",
    );

    let out_b = run_affected_tests(
        vec![
            "crates/a/src/lib.rs".into(),
            "examples/demo/src/lib.rs".into(),
            "examples/sandbox/src/lib.rs".into(),
        ],
        None,
        ws_exclude.path(),
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(!out_b.is_error, "{}", out_b.text);
    assert!(
        out_b
            .text
            .lines()
            .any(|l| l.contains("cargo test -p pkg-a --lib") && !l.contains("cd ./crates/a")),
        "crates/a must remain a root workspace member:\n{}",
        out_b.text
    );
    assert!(
        out_b.text.lines().any(
            |l| l.contains("cargo test -p pkg-demo --lib") && !l.contains("cd ./examples/demo")
        ),
        "examples/demo must remain a root workspace member:\n{}",
        out_b.text
    );
    assert!(
        out_b
            .text
            .contains("cd ./examples/sandbox && cargo test -p pkg-sandbox --lib"),
        "examples/sandbox must fall back to package-local cd command:\n{}",
        out_b.text
    );
}

#[test]
fn affected_tests_tight_budget_preserves_top_command_instead_of_reporting_none() {
    use crate::workspace_io::DualBudget;
    use std::time::{Duration, Instant};

    let ws = TempDirGuard::new("affected-tight-budget");
    ws.write(
        "packages/very_long_service_workspace_module/package.json",
        r#"{"name":"@acme/very-long-service-workspace-module","devDependencies":{"vitest":"2.0.0"}}"#,
    );
    ws.write(
        "packages/very_long_service_workspace_module/src/billing_calculator.ts",
        "export const calc = () => 1;\n",
    );
    ws.write(
        "packages/very_long_service_workspace_module/tests/billing_calculator_alpha.test.ts",
        "import { calc } from '../src/billing_calculator';\nexport const res = calc();\n",
    );
    ws.write(
        "packages/very_long_service_workspace_module/tests/billing_calculator_zeta.test.ts",
        "import { calc } from '../src/billing_calculator';\nexport const res2 = calc();\n",
    );
    ws.write("docs/notes.txt", "no tests reference this\n");

    let analyzer = TreeSitterAstAnalyzer;
    let deadline = Instant::now() + Duration::from_secs(10);

    // 1. Ultra-tight 160-char budget where even compact `- [dep-graph] <cmd>` exceeds remaining room:
    //    keep the truncated top command visible instead of falling back to "No matching test command".
    let ultra_tight = crate::affected_tests::suggest(
        ws.path(),
        vec!["packages/very_long_service_workspace_module/src/billing_calculator.ts".into()],
        &analyzer,
        None,
        deadline,
        DualBudget::new(160, 160),
    )
    .text;
    assert!(
        ultra_tight.chars().count() <= 160 && ultra_tight.len() <= 160,
        "exceeded 160 budget: chars={}, bytes={}\n{ultra_tight}",
        ultra_tight.chars().count(),
        ultra_tight.len()
    );
    assert!(
        !ultra_tight.contains("No matching test command found"),
        "tight budget must never misreport no matching test command:\n{ultra_tight}"
    );
    assert!(
        ultra_tight.contains(
            "- [dep-graph] cd ./packages/very_long_service_workspace_module && npx --no-install vitest run"
        ) && ultra_tight.ends_with("..."),
        "expected truncated top command to remain visible:\n{ultra_tight}"
    );

    // 2. Budget where full `cmd — why` overflows (284 chars) but compact `cmd` (194 chars) + footer fits:
    //    drop ` — why`, preserve the complete executable top command, and show omitted count.
    let compact_fit = crate::affected_tests::suggest(
        ws.path(),
        vec!["packages/very_long_service_workspace_module/src/billing_calculator.ts".into()],
        &analyzer,
        None,
        deadline,
        DualBudget::new(240, 240),
    )
    .text;
    assert!(
        compact_fit.chars().count() <= 240 && compact_fit.len() <= 240,
        "exceeded 240 budget: chars={}, bytes={}\n{compact_fit}",
        compact_fit.chars().count(),
        compact_fit.len()
    );
    assert!(
        !compact_fit.contains("No matching test command found"),
        "{compact_fit}"
    );
    assert!(
        compact_fit.contains(
            "- [dep-graph] cd ./packages/very_long_service_workspace_module && npx --no-install vitest run ./tests/billing_calculator_alpha.test.ts"
        ),
        "expected full executable top command without why:\n{compact_fit}"
    );
    assert!(
        !compact_fit.contains(" — T1:"),
        "expected why suffix to be omitted under tight budget:\n{compact_fit}"
    );
    assert!(
        compact_fit.contains("... (+1 more check omitted)"),
        "expected omission footer when later candidates were skipped:\n{compact_fit}"
    );

    // 3. Genuine empty `ranked` still emits the standard "No matching test command found..." message.
    let genuinely_empty = crate::affected_tests::suggest(
        ws.path(),
        vec!["docs/notes.txt".into()],
        &analyzer,
        None,
        deadline,
        DualBudget::new(160, 160),
    )
    .text;
    assert!(
        genuinely_empty
            .contains("No matching test command found within the scan and output limits."),
        "{genuinely_empty}"
    );
}
