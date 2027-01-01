use super::TempDirGuard;
use crate::diff_impact::callers::{
    CallerHit, CallerMatchKind, CallerScanScope, CallerSource, CallerTarget,
    scan_callers_with_filter_and_cap,
};
use crate::refs::format::{DiscoveredDef, RefsRenderInput, render_symbol_refs};
use crate::refs::{
    DefDiscoverOpts, ParsedSymbolQuery, discover_definitions_with_cap, parse_symbol_query,
};
use crate::workspace_io::DualBudget;
use crate::{SymbolRefsRequest, parse_symbol_refs_from_json, run_symbol_refs_request};
use agyrs_core::workspace::WorkspaceEngine;
use agyrs_core::{AstAnalyzer, ToolRuntimeConfig};
use agyrs_outline::TreeSitterAstAnalyzer;
use proptest::prelude::*;
use serde_json::json;
use std::sync::Arc;
use std::time::{Duration, Instant};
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

#[tokio::test]
async fn pinned_refs_spend_only_leftover_budget_on_module_aliases() {
    let dir = TempDirGuard::new("refs_alias_budget");
    dir.write("lib.py", "def compute(): pass\ncompute()\n");
    dir.write("use.py", "import lib as m\nm.compute()\nm.compute()\n");
    let run = |include_imports, max_chars| {
        run_symbol_refs_request(
            SymbolRefsRequest {
                symbol: "compute".into(),
                def_file: Some("lib.py".into()),
                include_imports,
                max_chars,
                ..SymbolRefsRequest::default()
            },
            dir.path(),
            ToolRuntimeConfig::default(),
            analyzer(),
        )
    };
    let full = run(true, None).await;
    let (refs, hints) = full
        .text
        .split_once("\n## Import hints\n")
        .expect("module alias");
    assert!(refs.contains("use.py:2") && refs.contains("use.py:3"));
    assert_eq!(hints.trim(), "- use.py:1  lib as m");
    assert!(refs.find("lib.py:2").unwrap() < refs.find("use.py:2").unwrap());
    assert_eq!(run(false, None).await.text, refs);
    let exact = refs.chars().count();
    assert_eq!(run(true, Some(exact)).await.text, refs);
    let clipped = run(true, Some(exact - 1)).await;
    assert!(clipped.text.contains("hits omitted"));
    assert!(!clipped.text.contains("Import hints"));
}

#[tokio::test]
async fn rebound_python_imports_do_not_confirm_calls_or_hint_stale_aliases() {
    let dir = TempDirGuard::new("refs_python_rebound");
    dir.write("lib.py", "def sqrt(n): return 100\n");
    dir.write(
        "module.py",
        "import lib as m\nimport math as m\nm.sqrt(4)\nimport lib as good\ngood.sqrt(4)\n",
    );
    dir.write(
        "nested.py",
        "import lib as m\ndef run():\n    import missing as m\n    return m.sqrt(4)\n",
    );
    dir.write(
        "named.py",
        "from lib import sqrt as calc\nfrom math import sqrt as calc\ncalc(4)\n",
    );
    let ambiguous = ["module.py:3 ", "nested.py:4 ", "named.py:3 "];
    for include_imports in [false, true] {
        let out = run_symbol_refs_request(
            SymbolRefsRequest {
                symbol: "sqrt".into(),
                def_file: Some("lib.py".into()),
                include_imports,
                ..SymbolRefsRequest::default()
            },
            dir.path(),
            ToolRuntimeConfig::default(),
            analyzer(),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert!(
            out.text
                .contains("## Confirmed Importers (1)\n- module.py:5 "),
            "{}",
            out.text
        );
        for site in ambiguous {
            assert!(
                out.text
                    .lines()
                    .any(|line| line.contains(site) && line.ends_with("[unconfirmed]")),
                "{}",
                out.text
            );
        }
        assert_eq!(
            out.text.contains("module.py:4  lib as good"),
            include_imports
        );
        assert!(!out.text.contains("lib as m"), "{}", out.text);
    }
    let context = crate::run_analyze(
        json!({"action":"task_context","symbol":"sqrt","def_file":"lib.py"}),
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    )
    .await;
    assert!(
        context.text.contains("good.sqrt(4) [L4 lib as good]"),
        "{}",
        context.text
    );
    assert!(!context.text.contains("[L1 lib"), "{}", context.text);
    let uncertain = context.text.split_once("## Unconfirmed\n").unwrap().1;
    for site in ambiguous {
        assert!(uncertain.contains(site), "{}", context.text);
    }
}

async fn python_refs(symbol: &str, source: &str) -> String {
    let dir = TempDirGuard::new("python_reference_bindings");
    dir.write(
        "lib.py",
        "def sqrt(n): return n\nclass Widget:\n    def __init__(self): pass\n",
    );
    dir.write("use.py", source);
    let out = run_symbol_refs_request(
        SymbolRefsRequest {
            symbol: symbol.into(),
            def_file: Some("lib.py".into()),
            ..SymbolRefsRequest::default()
        },
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    out.text
}

#[tokio::test]
async fn python_rebound_import_after_statement_stays_an_import() {
    let dir = TempDirGuard::new("refs_python_rebound_statements");
    dir.write("lib.py", "def sqrt(n): return n\n");
    dir.write(
        "use.py",
        "from lib import sqrt\ncheck(); from math import sqrt\nsqrt(4)\nfrom math import sqrt; sqrt(9)\n",
    );
    let out = run_symbol_refs_request(
        SymbolRefsRequest {
            symbol: "sqrt".into(),
            def_file: Some("lib.py".into()),
            include_imports: false,
            ..SymbolRefsRequest::default()
        },
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    assert!(
        out.text.contains("use.py:3  sqrt(4) [unconfirmed]"),
        "{}",
        out.text
    );
    assert!(!out.text.contains("use.py:2"), "{}", out.text);
    assert!(
        out.text
            .contains("use.py:4  from math import sqrt; sqrt(9) [unconfirmed]"),
        "{}",
        out.text
    );
    let context = crate::run_analyze(
        json!({"action":"task_context","symbol":"sqrt","def_file":"lib.py"}),
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    )
    .await;
    assert!(!context.is_error, "{}", context.text);
    let uncertain = context.text.split_once("## Unconfirmed\n").unwrap().1;
    assert!(uncertain.contains("use.py:3"), "{}", context.text);
    assert!(!uncertain.contains("use.py:2"), "{}", context.text);
}

#[tokio::test]
async fn python_multiline_import_comment_semicolon_preserves_alias() {
    let refs = python_refs(
        "sqrt",
        "from lib import (  # comments; another\n    sqrt as calc,\n)\ncalc(4)\n",
    )
    .await;
    assert!(refs.contains("use.py:4  calc(4) [direct]"), "{refs}");
}

#[tokio::test]
async fn python_rebound_values_cannot_promote_calls_on_the_same_line() {
    let refs = python_refs("sqrt", "from lib import sqrt as calc\nfrom math import sqrt as calc\nfrom lib import sqrt as good\nresult = calc(4) if calc else None\nitem = calc\ncalc(4); good(4)\n").await;
    assert!(
        refs.contains("## Confirmed Importers (1)\n- use.py:6  calc(4); good(4) [direct]"),
        "{refs}"
    );
    assert!(
        refs.contains("use.py:4  result = calc(4) if calc else None [unconfirmed]"),
        "{refs}"
    );
    assert!(
        refs.contains("use.py:5  item = calc [unconfirmed]"),
        "{refs}"
    );
    assert!(refs.contains("## Import Lines"), "{refs}");
}

#[tokio::test]
async fn python_conditional_from_import_rebinds_the_item() {
    for statement in [
        "if enabled: from math import sqrt",
        "if '#' in options: from math import sqrt",
        "check(); from math import sqrt",
        "import os; check('#;'); from math import sqrt",
        "if '; import os #' in options: from math import sqrt",
    ] {
        let source = format!("from lib import sqrt\n{statement}\nsqrt(4)\n");
        let refs = python_refs("sqrt", &source).await;
        assert!(
            refs.contains("use.py:3  sqrt(4) [unconfirmed]"),
            "{source}: {refs}"
        );
        assert!(!refs.contains("Confirmed Importers"), "{source}: {refs}");
    }
}

#[tokio::test]
async fn python_rebound_constructor_receivers_and_class_aliases_are_uncertain() {
    let refs = python_refs("Widget.__init__", "import lib as m\nimport external as m\nimport lib as good\nm.Widget()\nm.Widget(); good.Widget()\nfrom lib import Widget as Item\nfrom external import Widget as Item\nItem()\nfrom lib import Widget as Local\nLocal()\n").await;
    for row in [
        "use.py:4  m.Widget() [unconfirmed]",
        "use.py:5  m.Widget(); good.Widget() [direct]",
        "use.py:8  Item() [unconfirmed]",
        "use.py:10  Local() [direct]",
    ] {
        assert!(refs.contains(row), "{row}: {refs}");
    }
}

#[tokio::test]
async fn python_constructor_alias_does_not_need_a_literal_constructor_call() {
    let refs = python_refs(
        "Widget.__init__",
        "from lib import Widget as Item\nfrom other import Widget as Item\nItem()\n",
    )
    .await;
    assert!(refs.contains("use.py:3  Item() [unconfirmed]"), "{refs}");
}

#[test]
fn python_sibling_imports_preserve_item_and_package_bindings() {
    use crate::dep_graph::bindings::origins::rebound_python_names;
    for statement in [
        "from pkg import x; import pkg.y",
        "from pkg import (x,); import pkg.y",
        "import pkg.y; from pkg import x",
        "from pkg import x; log('; from pkg import y,'); import pkg.y",
        "from pkg import x as y; import pkg.y",
    ] {
        let source = format!("import other as pkg\n{statement}\n");
        let items = analyzer().extract_imports(std::path::Path::new("use.py"), &source);
        let lines = source.lines().collect::<Vec<_>>();
        let names = rebound_python_names(Some(agyrs_core::lang::FileLang::Python), &lines, &items);
        assert_eq!(names, std::collections::HashSet::from(["pkg"]), "{source}");
    }
}

#[test]
fn python_namespace_rebinding_distinguishes_package_and_submodule() {
    use crate::dep_graph::bindings::origins::rebound_python_names;
    for (imports, ambiguous) in [
        ("import pkg\nimport pkg.sub", false),
        ("import pkg.sub\nimport pkg.other", false),
        ("import pkg.sub as pkg\nimport pkg.sub", true),
        ("import pkg.sub\nimport pkg.sub as pkg", true),
    ] {
        let items = analyzer().extract_imports(std::path::Path::new("use.py"), imports);
        let lines = imports.lines().collect::<Vec<_>>();
        let rebound =
            rebound_python_names(Some(agyrs_core::lang::FileLang::Python), &lines, &items);
        assert_eq!(rebound.contains("pkg"), ambiguous, "{imports}");
    }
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

    dir.write("tests/helper.rs", "pub fn helper() {}\n");
    dir.write("src/use_helper.rs", "pub fn run() { helper(); }\n");
    let pinned = block_on(run_symbol_refs_request(
        SymbolRefsRequest {
            symbol: "helper".into(),
            def_file: Some("tests/helper.rs".into()),
            exclude_tests: true,
            ..Default::default()
        },
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    ));
    assert!(
        !pinned.is_error && pinned.text.contains("src/use_helper.rs:1"),
        "{}",
        pinned.text
    );
    assert!(!pinned.text.contains("tests/helper.rs"), "{}", pinned.text);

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
fn symbol_refs_path_examples_match_the_calling_tool() {
    let invalid = json!([""]);
    for (parsed, action) in [
        (SymbolRefsRequest::parse_paths(Some(&invalid)), None),
        (
            SymbolRefsRequest::parse_semantic_paths(Some(&invalid), false),
            None,
        ),
        (
            SymbolRefsRequest::parse_semantic_paths(Some(&invalid), true),
            Some("semantic_refs"),
        ),
    ] {
        let error = parsed.unwrap_err();
        let example = error.text.split_once("\nExample: ").unwrap().1;
        let payload: serde_json::Value = serde_json::from_str(example).unwrap();
        assert_eq!(
            payload.get("action").and_then(serde_json::Value::as_str),
            action
        );
        assert!(payload["symbol"].is_string());
    }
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

#[tokio::test]
async fn semantic_fallback_scopes_declarations_after_import_ranking() {
    let dir = TempDirGuard::new("refs_semantic_scope");
    dir.write("api.ts", "export function ping() {}\n");
    dir.write("caller.ts", "import { ping } from './api';\nping();\n");
    let request = SymbolRefsRequest {
        symbol: "ping".into(),
        paths: vec!["caller.ts".into()],
        ..Default::default()
    };
    for engine in [None, Some(WorkspaceEngine::global())] {
        let cfg = ToolRuntimeConfig::default().with_workspace_engine(engine);
        let refs = run_symbol_refs_request(request.clone(), dir.path(), cfg, analyzer()).await;
        assert!(refs.text.contains("api.ts:L1"), "{}", refs.text);
        let scoped = request
            .clone()
            .run_semantic_fallback(dir.path(), cfg, analyzer(), true)
            .await;
        assert!(
            scoped.text.contains("Confirmed Importers (1)"),
            "{}",
            scoped.text
        );
        assert!(scoped.text.contains("caller.ts:2"), "{}", scoped.text);
        assert!(!scoped.text.contains("api.ts:L1"), "{}", scoped.text);
        let unscoped = SymbolRefsRequest {
            paths: vec![],
            ..request.clone()
        }
        .run_semantic_fallback(dir.path(), cfg, analyzer(), false)
        .await;
        assert!(
            !unscoped.text.contains("Definitions ("),
            "{}",
            unscoped.text
        );
        assert!(unscoped.text.contains("caller.ts:2"), "{}", unscoped.text);
    }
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

#[tokio::test]
async fn grammar_profile_reports_missing_definition_parsers() {
    let dir = TempDirGuard::new("refs-grammar");
    dir.write("api.php", "<?php function lookup() {}\n");
    dir.write("lib.rs", "pub fn lookup() {}\n");
    let full = true;
    for engine in [None, Some(WorkspaceEngine::global())] {
        let config = ToolRuntimeConfig::default().with_workspace_engine(engine);
        let mixed = run_symbol_refs_request(
            SymbolRefsRequest {
                symbol: "lookup".into(),
                ..Default::default()
            },
            dir.path(),
            config,
            analyzer(),
        )
        .await;
        assert!(
            !mixed.is_error && mixed.text.contains("lib.rs"),
            "{}",
            mixed.text
        );
        assert_eq!(
            mixed.text.contains("grammar 'php'"),
            !full,
            "{}",
            mixed.text
        );
        assert_eq!(mixed.structured_content.unwrap()["scan_complete"], full);
        for action in ["symbol_refs", "task_context"] {
            let out = crate::run_analyze(
                json!({"action":action,"symbol":"lookup","def_file":"api.php"}),
                dir.path(),
                config,
                analyzer(),
            )
            .await;
            assert_eq!(out.is_error, !full, "{}", out.text);
            assert_eq!(out.text.contains("grammar 'php'"), !full, "{}", out.text);
        }
    }
}

#[tokio::test]
async fn symbol_refs_reports_oversized_candidates_on_disk_and_in_the_index() {
    let dir = TempDirGuard::new("refs-oversized");
    dir.write("small.rs", "pub fn find_me() {}\n");
    dir.write(
        "large.rs",
        &format!("fn huge() {{ find_me(); }}\n//{}", "x".repeat(1024 * 1024)),
    );
    for engine in [None, Some(WorkspaceEngine::global())] {
        for (definition, scope, complete) in [
            (Some("large.rs"), "small.rs", false),
            (Some("small.rs"), "large.rs", false),
            (None, "small.rs", false),
            (Some("small.rs"), "small.rs", true),
        ] {
            let out = run_symbol_refs_request(
                SymbolRefsRequest {
                    symbol: "find_me".into(),
                    def_file: definition.map(str::to_owned),
                    paths: vec![scope.into()],
                    ..Default::default()
                },
                dir.path(),
                ToolRuntimeConfig::default().with_workspace_engine(engine),
                analyzer(),
            )
            .await;
            assert!(!out.is_error, "{}", out.text);
            let meta = out.structured_content.unwrap();
            assert_eq!(
                meta["scan_complete"], complete,
                "{definition:?} {scope} {meta}"
            );
            assert_eq!(meta["complete"], complete);
            assert_eq!(out.text.contains("incomplete scan"), !complete);
        }
    }
}

#[test]
fn definition_filter_runs_before_disk_and_index_scan_limits() {
    let dir = TempDirGuard::new("refs_filtered_budget");
    dir.write("api.ts", "export function parse_id() {}\n");
    dir.write("other.rs", "fn parse_id() {}\n");
    dir.write("large.rs", &" ".repeat(1024 * 1024 + 1));
    let engine = WorkspaceEngine::new_default();
    let repo = engine.get_or_create_repo(dir.path());
    repo.sync_if_needed(true);
    let query = parse_symbol_query("parse_id").unwrap();
    for index in [None, Some(&engine)] {
        let (defs, partial) = discover_definitions_with_cap(
            repo.root(),
            None,
            &query,
            &TreeSitterAstAnalyzer,
            index,
            Instant::now() + Duration::from_secs(30),
            DefDiscoverOpts {
                max_scan_files: 1,
                file_filter: Some(&|path| path.ends_with("api.ts")),
                ..Default::default()
            },
        );
        assert!(!partial);
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].rel_path, "api.ts");
    }
}

#[tokio::test]
async fn refs_propagates_definition_truncation_and_pushes_disk_scope_filter() {
    let dir = TempDirGuard::new("refs_trunc_scope_pushdown");
    dir.write(
        "package.json",
        "{\n  \"name\": \"refs-pushdown\",\n  \"private\": true\n}\n",
    );
    for i in 0..4 {
        dir.write(
            &format!("pkg_a/pad_{i}.ts"),
            &format!("export const pad_{i} = {i};\n"),
        );
    }
    dir.write(
        "pkg_a/def.ts",
        "export function targetApi(v: number): number {\n  return v + 1;\n}\n",
    );
    dir.write(
        "pkg_z/caller_1.ts",
        "import { targetApi } from '../pkg_a/def';\nexport const res1 = targetApi(42);\n",
    );
    dir.write(
        "pkg_z/caller_2.ts",
        "import { targetApi } from '../pkg_a/def';\nexport const res2 = targetApi(84);\n",
    );

    let ts_analyzer = TreeSitterAstAnalyzer;
    let query = parse_symbol_query("targetApi").expect("parse symbol query");
    let future_deadline = Instant::now() + Duration::from_secs(30);

    // 1. Definition discovery truncation propagates on both disk walk and warm RAM paths.
    let (_disk_defs, disk_defs_truncated) = discover_definitions_with_cap(
        dir.path(),
        None,
        &query,
        &ts_analyzer,
        None,
        future_deadline,
        DefDiscoverOpts {
            max_scan_files: 2,
            ..Default::default()
        },
    );
    assert!(
        disk_defs_truncated,
        "disk definition discovery must report truncation when capped at 2 files"
    );

    let engine = WorkspaceEngine::new_default();
    let repo = engine.get_or_create_repo(dir.path());
    repo.sync_if_needed(true);
    let (_ram_defs, ram_defs_truncated) = discover_definitions_with_cap(
        dir.path(),
        None,
        &query,
        &ts_analyzer,
        Some(&engine),
        future_deadline,
        DefDiscoverOpts {
            max_scan_files: 2,
            ..Default::default()
        },
    );
    assert!(
        ram_defs_truncated,
        "RAM definition discovery must report truncation when capped at 2 files"
    );

    let expired_deadline = Instant::now() - Duration::from_millis(1);
    let (_expired_defs, expired_truncated) = discover_definitions_with_cap(
        dir.path(),
        None,
        &query,
        &ts_analyzer,
        Some(&engine),
        expired_deadline,
        DefDiscoverOpts {
            max_scan_files: 100,
            ..Default::default()
        },
    );
    assert!(
        expired_truncated,
        "expired deadline during parallel def discovery must report truncation"
    );

    let rendered_incomplete = render_symbol_refs(
        &RefsRenderInput {
            display_name: "targetApi",
            defs: Some(&[]),
            hits: &[],
            total_hits: 0,
            include_imports: true,
            scan_truncated: disk_defs_truncated,
            results_capped: false,
            scope_note: Some("scoped"),
        },
        DualBudget::new(4_000, 4_000),
    )
    .text;
    assert!(
        rendered_incomplete.contains("[incomplete scan; scoped]"),
        "definition truncation must surface in [incomplete scan] banner:\n{rendered_incomplete}"
    );

    // 2. Disk scope filter pushdown: with max_scan_files=3 across 8 repo files (package.json +
    //    5 files in pkg_a + 2 files in pkg_z), unscoped scan always hits truncation, whereas
    //    scoped `file_filter` skips pkg_a/ inside `walk_repo_files`, preserves package.json,
    //    never truncates, and finds both pkg_z callers as confirmed importers.
    let target = CallerTarget {
        display_name: "targetApi".to_string(),
        bare_name: "targetApi".to_string(),
        match_kind: CallerMatchKind::BareIdent,
        exported: true,
        source_paths: vec!["pkg_a/def.ts".to_string()],
        def_exclusions: Vec::new(),
        qualified_owner: None,
    };
    let crate::diff_impact::callers::CallerScanResult {
        reports: _unscoped_reports,
        truncated: unscoped_truncated,
        ..
    } = scan_callers_with_filter_and_cap(
        dir.path(),
        std::slice::from_ref(&target),
        usize::MAX,
        &ts_analyzer,
        CallerSource::Workspace(None),
        future_deadline,
        CallerScanScope {
            file_filter: None,
            max_scan_files: 3,
            exclude_inline_tests: false,
            evidence_for: None,
        },
    );
    assert!(
        unscoped_truncated,
        "unscoped cap=3 across 8 files must report truncation"
    );

    let scope_pred = |rel: &str| rel.starts_with("pkg_z/");
    let crate::diff_impact::callers::CallerScanResult {
        reports: scoped_reports,
        truncated: scoped_truncated,
        ..
    } = scan_callers_with_filter_and_cap(
        dir.path(),
        std::slice::from_ref(&target),
        usize::MAX,
        &ts_analyzer,
        CallerSource::Workspace(None),
        future_deadline,
        CallerScanScope {
            file_filter: Some(&scope_pred),
            max_scan_files: 3,
            exclude_inline_tests: false,
            evidence_for: None,
        },
    );
    assert!(
        !scoped_truncated,
        "pushed-down file_filter must not waste scan cap on out-of-scope pkg_a files"
    );
    assert!(
        scoped_reports[0]
            .hits
            .iter()
            .any(|h| h.rel_path == "pkg_z/caller_1.ts" && h.line == 2 && h.priority == 0)
            && scoped_reports[0]
                .hits
                .iter()
                .any(|h| h.rel_path == "pkg_z/caller_2.ts" && h.line == 2 && h.priority == 0),
        "pushed-down file_filter must find both pkg_z callers as confirmed importers: {:?}",
        scoped_reports[0].hits
    );

    // End-to-end async check through `run_symbol_refs_request`.
    let e2e = run_symbol_refs_request(
        SymbolRefsRequest {
            symbol: "targetApi".to_string(),
            paths: vec!["pkg_z".to_string()],
            ..SymbolRefsRequest::default()
        },
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    )
    .await;
    assert!(!e2e.is_error, "{}", e2e.text);
    assert!(
        e2e.text.contains("pkg_a/def.ts:L1-L3")
            && e2e.text.contains("pkg_z/caller_1.ts:2")
            && e2e.text.contains("pkg_z/caller_2.ts:2"),
        "{}",
        e2e.text
    );
}

fn arb_refs_text() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("call_target(中文参数, '🚀')".to_string()),
        Just("模块::类型::方法".to_string()),
        any::<String>(),
    ]
}

fn arb_extreme_refs_budget() -> impl Strategy<Value = DualBudget> {
    prop_oneof![
        Just(DualBudget::new(0, 0)),
        Just(DualBudget::new(0, 64)),
        Just(DualBudget::new(64, 0)),
        (1usize..=64, 1usize..=64).prop_map(|(c, b)| DualBudget::new(c, b)),
        (8usize..=120, 200usize..=1200).prop_map(|(c, b)| DualBudget::new(c, b)),
        (200usize..=1200, 8usize..=120).prop_map(|(c, b)| DualBudget::new(c, b)),
        (120usize..=1600, 120usize..=1600).prop_map(|(c, b)| DualBudget::new(c, b)),
    ]
}

proptest! {
    #[test]
    fn prop_render_symbol_refs_respects_extreme_dual_budgets(
        display_name in arb_refs_text(),
        def_count in 0usize..5,
        hit_snippets in proptest::collection::vec((arb_refs_text(), 0u8..=3), 0..7),
        include_imports in any::<bool>(),
        scan_truncated in any::<bool>(),
        results_capped in any::<bool>(),
        has_scope in any::<bool>(),
        budget in arb_extreme_refs_budget(),
    ) {
        let defs: Vec<DiscoveredDef> = (0..def_count)
            .map(|i| DiscoveredDef {
                rel_path: format!("src/定义_{i}.rs"),
                kind: "fn".to_string(),
                qualified_name: format!("Mod::sym_{i}"),
                start_line: i + 1,
                end_line: i + 3,
                sig_end_line: i + 1,
                exported: i % 2 == 0,
            })
            .collect();
        let hits: Vec<CallerHit> = hit_snippets
            .into_iter()
            .enumerate()
            .map(|(i, (snippet, priority))| CallerHit {
                import: None,
                kind: crate::identity::SiteKind::Reference,
                rel_path: format!("src/调用方_{i}.rs"),
                line: i + 1,
                snippet,
                priority,
            })
            .collect();
        let out = render_symbol_refs(
            &RefsRenderInput {
                display_name: &display_name,
                defs: Some(&defs),
                hits: &hits,
                total_hits: hits.len() + 2,
                include_imports,
                scan_truncated,
                results_capped,
                scope_note: has_scope.then_some("scoped"),
            },
            budget,
        ).text;
        prop_assert!(
            out.chars().count() <= budget.chars && out.len() <= budget.bytes,
            "refs budget violated: chars={} > {} or bytes={} > {}",
            out.chars().count(),
            budget.chars,
            out.len(),
            budget.bytes
        );
    }

    #[test]
    fn prop_parse_symbol_query_never_panics_and_has_no_empty_segments(
        raw in prop_oneof![
            any::<String>(),
            proptest::collection::vec(
                prop_oneof![
                    Just("::".to_string()),
                    Just(".".to_string()),
                    Just(" for ".to_string()),
                    Just("<T>".to_string()),
                    Just(" ".to_string()),
                    Just("Foo".to_string()),
                    Just("bar_1".to_string()),
                    Just("中文".to_string()),
                    Just("🚀".to_string()),
                    Just("\n".to_string()),
                    Just("\0".to_string()),
                ],
                0..8
            ).prop_map(|parts| parts.concat()),
        ],
    ) {
        if let Ok(parsed) = parse_symbol_query(&raw) {
            let ParsedSymbolQuery { owner, bare, sep } = parsed;
            prop_assert!(!bare.is_empty());
            prop_assert!(!bare.contains("::") && !bare.contains('.'));
            if let Some(ref own) = owner {
                prop_assert!(!own.is_empty());
                prop_assert!(!own.contains("::") && !own.contains('.'));
                prop_assert!(sep.is_some());
            } else {
                prop_assert!(sep.is_none());
            }
        }
    }
}

#[tokio::test]
async fn refs_filters_qualified_prefixes_macros_inline_tests_and_promotes_barrel_reexports() {
    let dir = TempDirGuard::new("refs_precision_and_barrels");
    dir.write(
        "Cargo.toml",
        "[package]\nname = \"barrel-demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    dir.write(
        "src/lib.rs",
        "pub mod registry;\npub use registry::{Registry, sub_api};\n",
    );
    dir.write(
        "src/registry.rs",
        "\
pub struct Registry;
impl Registry {
    pub fn select(&self) {}
    pub fn self_call(&self) {
        Self::select(self);
    }
}

pub fn sub_api() -> i32 { 1 }

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_only() {
        let r = Registry;
        r.select();
        let _ = sub_api();
    }
    pub fn select() {}
}
",
    );
    dir.write(
        "src/other.rs",
        "\
pub struct ToolFilter;
impl ToolFilter {
    pub fn select() {}
}
pub fn noisy_and_real(reg: &crate::Registry) {
    ToolFilter::select();
    prop::sample::select();
    tokio::select! { _ = async {} => {} }
    crate::Registry::select(reg);
    reg.select();
    let _ = crate::sub_api();
}
",
    );
    dir.write(
        "tests/integration_test.rs",
        "use barrel_demo::{Registry, sub_api};\n#[test]\nfn ext_test() { let r = Registry; r.select(); let _ = sub_api(); }\n",
    );

    // 1. Qualified query `Registry::select` + `exclude_tests: true`:
    //    - excludes ToolFilter::select, prop::sample::select, tokio::select!, and inline #[cfg(test)] + tests/
    //    - keeps Self::select, crate::Registry::select, reg.select
    let q_out = run_symbol_refs_request(
        SymbolRefsRequest {
            symbol: "Registry::select".to_string(),
            exclude_tests: true,
            ..SymbolRefsRequest::default()
        },
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    )
    .await;
    assert!(!q_out.is_error, "{}", q_out.text);
    assert!(
        q_out.text.contains("Definitions (1):"),
        "inline test fn select must be excluded:\n{}",
        q_out.text
    );
    assert!(
        q_out.text.contains("Self::select(self)")
            && q_out.text.contains("crate::Registry::select(reg)")
            && q_out.text.contains("reg.select()"),
        "expected matching Registry::select / reg.select callers:\n{}",
        q_out.text
    );
    assert!(
        !q_out.text.contains("ToolFilter::select")
            && !q_out.text.contains("prop::sample::select")
            && !q_out.text.contains("tokio::select!")
            && !q_out.text.contains("test_only")
            && !q_out.text.contains("ext_test")
            && !q_out.text.contains("tests/integration_test.rs"),
        "unexpected mismatched/macro/test hit in Registry::select:\n{}",
        q_out.text
    );

    // 2. 1-hop Rust crate-root re-export promotion: `src/other.rs` imports `crate::sub_api()`
    //    via `src/lib.rs` (`pub use registry::{Registry, sub_api};`) -> Confirmed Importers.
    let rust_barrel = run_symbol_refs_request(
        SymbolRefsRequest {
            symbol: "sub_api".to_string(),
            exclude_tests: true,
            ..SymbolRefsRequest::default()
        },
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    )
    .await;
    assert!(!rust_barrel.is_error, "{}", rust_barrel.text);
    assert!(
        rust_barrel.text.contains("## Confirmed Importers")
            && rust_barrel.text.contains("src/other.rs:11"),
        "src/other.rs importing via lib.rs re-export must rank under Confirmed Importers:\n{}",
        rust_barrel.text
    );
    assert!(
        !rust_barrel.text.contains("src/registry.rs:18")
            && !rust_barrel.text.contains("tests/integration_test.rs"),
        "exclude_tests must omit both inline and external test hits:\n{}",
        rust_barrel.text
    );

    // 3. 1-hop TS barrel promotion: `src/ui/index.ts` re-exports `apiFn` from `./impl`.
    let ts_dir = TempDirGuard::new("refs_ts_barrel");
    ts_dir.write(
        "package.json",
        "{\n  \"name\": \"ts-barrel\",\n  \"private\": true\n}\n",
    );
    ts_dir.write(
        "src/ui/impl.ts",
        "export function apiFn(x: number): number { return x + 1; }\n",
    );
    ts_dir.write("src/ui/index.ts", "export { apiFn } from './impl';\n");
    ts_dir.write(
        "src/consumer.ts",
        "import { apiFn } from './ui';\nexport const val = apiFn(3);\n",
    );
    let ts_out = run_symbol_refs_request(
        SymbolRefsRequest {
            symbol: "apiFn".to_string(),
            ..SymbolRefsRequest::default()
        },
        ts_dir.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    )
    .await;
    assert!(!ts_out.is_error, "{}", ts_out.text);
    assert!(
        ts_out.text.contains("## Confirmed Importers") && ts_out.text.contains("src/consumer.ts:2"),
        "TS consumer importing via barrel index.ts must rank under Confirmed Importers:\n{}",
        ts_out.text
    );

    // 4. Non-test `impl` starting with an inline `#[cfg(test)]` child method must NOT swallow
    //    subsequent production methods/callers, and multi-attribute (>3 lines) `#[test]` fns still get excluded.
    let mixed_dir = TempDirGuard::new("refs_mixed_impl_and_multi_attr");
    mixed_dir.write(
        "Cargo.toml",
        "[package]\nname = \"mixed-demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    mixed_dir.write(
        "src/lib.rs",
        "\
mod sub;
pub use sub::target_item;
",
    );
    mixed_dir.write(
        "src/sub.rs",
        "\
pub fn target() {}
pub fn target_item() {}
pub struct Mixed;
impl Mixed {
    #[cfg(test)]
    fn test_helper() {
        target();
    }
    pub fn prod_method(&self) {
        target();
    }
}
#[allow(dead_code)]
#[allow(unused_variables)]
#[allow(clippy::all)]
#[allow(clippy::pedantic)]
#[test]
fn target_multi_attr_test() {
    target();
}
",
    );
    mixed_dir.write(
        "src/caller_other.rs",
        "use crate::target_item;\npub fn unrelated() { target_item(); }\npub fn bare_call() { target(); }\n",
    );
    let mixed_out = run_symbol_refs_request(
        SymbolRefsRequest {
            symbol: "target".to_string(),
            exclude_tests: true,
            ..SymbolRefsRequest::default()
        },
        mixed_dir.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    )
    .await;
    assert!(!mixed_out.is_error, "{}", mixed_out.text);
    assert!(
        mixed_out.text.contains("src/sub.rs:10"),
        "prod_method call inside impl starting with #[cfg(test)] child must remain visible:\n{}",
        mixed_out.text
    );
    assert!(
        !mixed_out.text.contains("src/sub.rs:7") && !mixed_out.text.contains("src/sub.rs:19"),
        "inline test helper and >3-attr #[test] fn must still be excluded:\n{}",
        mixed_out.text
    );
    assert!(
        mixed_out.text.contains("## Confirmed Importers (1)")
            && mixed_out.text.contains("## Other Usages (1)")
            && mixed_out.text.contains("src/caller_other.rs:3"),
        "pub use sub::target_item must NOT falsely promote barrel for `target`:\n{}",
        mixed_out.text
    );

    let prod_def_out = run_symbol_refs_request(
        SymbolRefsRequest {
            symbol: "prod_method".to_string(),
            exclude_tests: true,
            ..SymbolRefsRequest::default()
        },
        mixed_dir.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    )
    .await;
    assert!(!prod_def_out.is_error, "{}", prod_def_out.text);
    assert!(
        prod_def_out.text.contains("Definitions (1):")
            && prod_def_out.text.contains("Mixed::prod_method"),
        "prod_method definition must remain visible under exclude_tests:\n{}",
        prod_def_out.text
    );
}

#[test]
fn refs_disk_walk_with_paths_includes_discovered_barrels_in_resolver() {
    // 1. TS monorepo barrel re-export outside scoped `paths` (`apps/web`).
    let ts_dir = TempDirGuard::new("refs-disk-scope-ts-barrel");
    ts_dir.write(
        "package.json",
        "{\n  \"name\": \"mono\",\n  \"private\": true,\n  \"workspaces\": [\"packages/*\", \"apps/*\"]\n}\n",
    );
    ts_dir.write(
        "packages/shared/package.json",
        "{\n  \"name\": \"@acme/shared\",\n  \"main\": \"./src/index.ts\"\n}\n",
    );
    ts_dir.write(
        "packages/shared/src/def.ts",
        "export function targetApi(): number {\n  return 42;\n}\n",
    );
    ts_dir.write(
        "packages/shared/src/index.ts",
        "export { targetApi } from './def';\n",
    );
    ts_dir.write(
        "apps/web/src/page.ts",
        "import { targetApi } from '@acme/shared';\nexport const x = targetApi();\n",
    );

    let ts_out = block_on(run_symbol_refs_request(
        SymbolRefsRequest {
            symbol: "targetApi".to_string(),
            paths: vec!["apps/web".to_string()],
            ..SymbolRefsRequest::default()
        },
        ts_dir.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    ));
    assert!(!ts_out.is_error, "{}", ts_out.text);
    assert!(
        ts_out.text.contains("## Confirmed Importers (1)")
            && ts_out.text.contains("apps/web/src/page.ts:2"),
        "scoped disk-walk refs must classify TS barrel consumer as Confirmed Importer:\n{}",
        ts_out.text
    );
    assert!(
        !ts_out.text.contains("## Other Usages"),
        "TS barrel consumer must not be demoted to Other Usages:\n{}",
        ts_out.text
    );

    // 2. Rust workspace crate root `lib.rs` re-export outside scoped `paths` (`crates/app`).
    let rs_dir = TempDirGuard::new("refs-disk-scope-rust-barrel");
    rs_dir.write(
        "Cargo.toml",
        "[workspace]\nresolver = \"2\"\nmembers = [\"crates/core\", \"crates/app\"]\n",
    );
    rs_dir.write(
        "crates/core/Cargo.toml",
        "[package]\nname = \"core_crate\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    rs_dir.write(
        "crates/core/src/def.rs",
        "pub fn rust_target_api() -> usize {\n    7\n}\n",
    );
    rs_dir.write(
        "crates/core/src/lib.rs",
        "pub mod def;\npub use def::rust_target_api;\n",
    );
    rs_dir.write(
        "crates/app/Cargo.toml",
        "[package]\nname = \"app_crate\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\ncore_crate = { path = \"../core\" }\n",
    );
    rs_dir.write(
        "crates/app/src/main.rs",
        "use core_crate::rust_target_api;\npub fn run() -> usize {\n    rust_target_api()\n}\n",
    );

    let rs_out = block_on(run_symbol_refs_request(
        SymbolRefsRequest {
            symbol: "rust_target_api".to_string(),
            paths: vec!["crates/app".to_string()],
            ..SymbolRefsRequest::default()
        },
        rs_dir.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    ));
    assert!(!rs_out.is_error, "{}", rs_out.text);
    assert!(
        rs_out.text.contains("## Confirmed Importers (1)")
            && rs_out.text.contains("crates/app/src/main.rs:3"),
        "scoped disk-walk refs must classify Rust crate-root consumer as Confirmed Importer:\n{}",
        rs_out.text
    );
    assert!(
        !rs_out.text.contains("## Other Usages"),
        "Rust crate-root consumer must not be demoted to Other Usages:\n{}",
        rs_out.text
    );
}

#[test]
fn rust_pub_mod_only_barrel_promotes_importers_with_real_ts_analyzer() {
    let dir = TempDirGuard::new("refs_pub_mod_only_barrel");
    dir.write(
        "Cargo.toml",
        "[package]\nname = \"pub-mod-barrel\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    dir.write("src/lib.rs", "pub mod a;\npub mod consumer;\n");
    dir.write("src/a/mod.rs", "pub mod leaf;\n");
    dir.write(
        "src/a/leaf.rs",
        "pub fn leaf_only_api() -> i32 {\n    42\n}\n",
    );
    dir.write(
        "src/consumer.rs",
        "use crate::a;\n\npub fn run() -> i32 {\n    a::leaf::leaf_only_api()\n}\n",
    );

    let out = block_on(run_symbol_refs_request(
        SymbolRefsRequest {
            symbol: "leaf_only_api".to_string(),
            ..SymbolRefsRequest::default()
        },
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    ));
    assert!(!out.is_error, "{}", out.text);
    assert!(
        out.text.contains("## Confirmed Importers (1)") && out.text.contains("src/consumer.rs:4"),
        "consumer importing crate::a with `pub mod leaf;` barrel must rank in Confirmed Importers:\n{}",
        out.text
    );
    assert!(
        !out.text.contains("## Other Usages"),
        "promoted consumer must not fall back to Other Usages:\n{}",
        out.text
    );

    let path_dir = TempDirGuard::new("refs_pub_mod_path_attr_barrel");
    path_dir.write(
        "Cargo.toml",
        "[package]\nname = \"pub-mod-path-barrel\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    path_dir.write("src/lib.rs", "pub mod b;\npub mod b_consumer;\n");
    path_dir.write(
        "src/b/mod.rs",
        "#[path = \"custom_leaf_impl.rs\"]\npub mod custom_leaf;\n",
    );
    path_dir.write(
        "src/b/custom_leaf_impl.rs",
        "pub fn custom_leaf_api() -> i32 {\n    9\n}\n",
    );
    path_dir.write(
        "src/b_consumer.rs",
        "use crate::b;\n\npub fn call_custom() -> i32 {\n    b::custom_leaf::custom_leaf_api()\n}\n",
    );

    let path_out = block_on(run_symbol_refs_request(
        SymbolRefsRequest {
            symbol: "custom_leaf_api".to_string(),
            ..SymbolRefsRequest::default()
        },
        path_dir.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    ));
    assert!(!path_out.is_error, "{}", path_out.text);
    assert!(
        path_out.text.contains("## Confirmed Importers (1)")
            && path_out.text.contains("src/b_consumer.rs:4"),
        "#[path = ...] pub mod barrel must promote importer via decl line match:\n{}",
        path_out.text
    );
}
