use super::TempDirGuard;
use crate::{SymbolRefsRequest, parse_symbol_refs_from_json, run_symbol_refs_request};
use agyrs_core::{AstAnalyzer, ToolRuntimeConfig};
use agyrs_outline::TreeSitterAstAnalyzer;
use serde_json::json;
use std::sync::Arc;
use tokio::runtime::Runtime;

fn analyzer() -> Arc<dyn AstAnalyzer> {
    Arc::new(TreeSitterAstAnalyzer)
}

fn block_on<F: std::future::Future>(fut: F) -> F::Output {
    Runtime::new().expect("tokio runtime").block_on(fut)
}

#[test]
fn symbol_refs_ranks_confirmed_importers_and_discovers_definitions() {
    let dir = TempDirGuard::new("refs_importers");
    dir.write(
        "package.json",
        "{\n  \"name\": \"refs-test\",\n  \"private\": true\n}\n",
    );
    dir.write(
        "src/core.ts",
        "export function computeTotal(x: number): number {\n  return x * 2;\n}\n",
    );
    dir.write(
        "src/caller.ts",
        "import { computeTotal } from './core';\n\nexport function run() {\n  // computeTotal in comment\n  const label = 'computeTotal';\n  return computeTotal(21);\n}\n",
    );
    dir.write(
        "src/unrelated.ts",
        "function computeTotal(v: string) { return v; }\nexport const z = computeTotal('hi');\n",
    );

    let out = block_on(run_symbol_refs_request(
        SymbolRefsRequest {
            symbol: "computeTotal".to_string(),
            def_file: Some("src/core.ts".to_string()),
            ..SymbolRefsRequest::default()
        },
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    ));
    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.contains("Definitions (1):"), "{}", out.text);
    assert!(out.text.contains("src/core.ts:L1-L3"), "{}", out.text);
    assert!(
        out.text.contains("## Confirmed Importers (1)"),
        "{}",
        out.text
    );
    assert!(
        out.text
            .contains("src/caller.ts:6  return computeTotal(21);"),
        "{}",
        out.text
    );
    assert!(
        !out.text.contains("computeTotal in comment")
            && !out.text.contains("const label = 'computeTotal'"),
        "AST noise spans must filter comments & strings:\n{}",
        out.text
    );
    assert!(out.text.contains("## Other Usages (2)"), "{}", out.text);
    assert!(out.text.contains("## Import Lines (1)"), "{}", out.text);
    assert!(
        out.text
            .contains("src/caller.ts:1  import { computeTotal }"),
        "{}",
        out.text
    );

    // Without --def-file, automatic definition discovery still locates both defs & ranks importers.
    let auto_out = block_on(run_symbol_refs_request(
        SymbolRefsRequest {
            symbol: "computeTotal".to_string(),
            include_imports: false,
            ..SymbolRefsRequest::default()
        },
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    ));
    assert!(!auto_out.is_error, "{}", auto_out.text);
    assert!(
        auto_out.text.contains("Definitions (2):"),
        "{}",
        auto_out.text
    );
    assert!(
        !auto_out.text.contains("## Import Lines"),
        "include_imports=false must suppress import lines:\n{}",
        auto_out.text
    );
    assert!(
        auto_out.text.contains("## Confirmed Importers"),
        "{}",
        auto_out.text
    );
}

#[test]
fn symbol_refs_supports_constructors_test_exclusion_and_scope_filters() {
    let dir = TempDirGuard::new("refs_ctor");
    dir.write(
        "Cargo.toml",
        "[package]\nname = \"ctor-refs\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    dir.write(
        "src/client.rs",
        "\
pub struct Client;
impl Client {
    pub fn new() -> Self {
        Self
    }
    pub fn clone_default() -> Self {
        Self::new()
    }
}
",
    );
    dir.write(
        "src/app.rs",
        "use crate::client::Client;\npub fn boot() -> Client {\n    Client::new()\n}\n",
    );
    dir.write(
        "tests/client_test.rs",
        "use ctor_refs::Client;\n#[test]\nfn builds() { let _ = Client::new(); }\n",
    );

    let out = block_on(run_symbol_refs_request(
        SymbolRefsRequest {
            symbol: "Client::new".to_string(),
            exclude_tests: true,
            ..SymbolRefsRequest::default()
        },
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    ));
    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.contains("Definitions (1):"), "{}", out.text);
    assert!(out.text.contains("src/client.rs:L3-L5"), "{}", out.text);
    assert!(out.text.contains("src/app.rs:3"), "{}", out.text);
    assert!(out.text.contains("src/client.rs:7"), "{}", out.text);
    assert!(
        !out.text.contains("tests/client_test.rs"),
        "exclude_tests must drop tests/:\n{}",
        out.text
    );

    let scoped = block_on(run_symbol_refs_request(
        SymbolRefsRequest {
            symbol: "Client::new".to_string(),
            paths: vec!["src/app.rs".to_string()],
            ..SymbolRefsRequest::default()
        },
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    ));
    assert!(!scoped.is_error, "{}", scoped.text);
    assert!(scoped.text.contains("src/app.rs:3"), "{}", scoped.text);
    assert!(
        !scoped.text.contains("src/client.rs:7"),
        "scoped path must exclude src/client.rs caller:\n{}",
        scoped.text
    );
}

#[test]
fn symbol_refs_json_validation_and_warm_engine_parity() {
    let bad = parse_symbol_refs_from_json(&json!({
        "symbol": "foo",
        "excludeTests": true
    }))
    .unwrap_err();
    assert!(
        bad.text.contains("did you mean 'exclude_tests'"),
        "{}",
        bad.text
    );

    let dir = TempDirGuard::new("refs_warm");
    dir.write(
        "package.json",
        "{\n  \"name\": \"warm-refs\",\n  \"private\": true\n}\n",
    );
    dir.write("src/a.ts", "export function ping() { return 1; }\n");
    dir.write(
        "src/b.ts",
        "import { ping } from './a';\nexport const x = ping();\n",
    );

    static TEST_ENGINE: std::sync::OnceLock<agyrs_core::workspace::WorkspaceEngine> =
        std::sync::OnceLock::new();
    let static_engine =
        TEST_ENGINE.get_or_init(agyrs_core::workspace::WorkspaceEngine::new_default);
    let cold = block_on(run_symbol_refs_request(
        SymbolRefsRequest {
            symbol: "ping".to_string(),
            ..SymbolRefsRequest::default()
        },
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    ));
    let warm = block_on(run_symbol_refs_request(
        SymbolRefsRequest {
            symbol: "ping".to_string(),
            ..SymbolRefsRequest::default()
        },
        dir.path(),
        ToolRuntimeConfig::default().with_workspace_engine(Some(static_engine)),
        analyzer(),
    ));
    assert!(!cold.is_error && !warm.is_error);
    assert_eq!(cold.text, warm.text);
}

#[test]
fn symbol_refs_scoped_or_test_excluded_does_not_drop_hits_past_500() {
    let dir = TempDirGuard::new("refs_over_500");
    dir.write(
        "package.json",
        "{\n  \"name\": \"refs-500\",\n  \"private\": true\n}\n",
    );
    dir.write(
        "src/core/api.ts",
        "export function hotFn(v: number): number { return v + 1; }\n",
    );
    // 550 lines calling hotFn in tests/noise.test.ts (sorts before src/zz/caller.ts or fills >500).
    let mut test_body = String::from("import { hotFn } from '../src/core/api';\n");
    for i in 0..550 {
        test_body.push_str(&format!("export const t_{i} = hotFn({i});\n"));
    }
    dir.write("tests/noise.test.ts", &test_body);
    dir.write(
        "src/zz/caller.ts",
        "import { hotFn } from '../core/api';\nexport const prodHit = hotFn(99);\n",
    );

    let out_prod = block_on(run_symbol_refs_request(
        SymbolRefsRequest {
            symbol: "hotFn".to_string(),
            def_file: Some("src/core/api.ts".to_string()),
            paths: vec!["src/zz".to_string()],
            exclude_tests: true,
            ..SymbolRefsRequest::default()
        },
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    ));
    assert!(!out_prod.is_error, "{}", out_prod.text);
    assert!(
        out_prod.text.contains("src/zz/caller.ts:2"),
        "scoped production hit after >500 test hits must not be dropped:\n{}",
        out_prod.text
    );
    assert!(
        !out_prod.text.contains("tests/noise.test.ts"),
        "tests/ must remain excluded:\n{}",
        out_prod.text
    );
}
