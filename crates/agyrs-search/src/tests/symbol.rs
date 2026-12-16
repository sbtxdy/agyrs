use super::{MockAstAnalyzer, TempWorkspace};
use crate::{run_batch_search, run_batch_search_with_cancel};
use agyrs_core::workspace::{FileFingerprint, WorkspaceEngine};
use agyrs_core::{AstAnalyzer, ToolOutput, ToolRuntimeConfig};
use agyrs_outline::TreeSitterAstAnalyzer;
use serde_json::{Value, json};
use std::fs;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

async fn search(workspace: &TempWorkspace, args: Value, config: ToolRuntimeConfig) -> ToolOutput {
    run_batch_search(
        args,
        &workspace.root,
        config,
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await
}

fn warm() -> ToolRuntimeConfig {
    ToolRuntimeConfig::default().with_workspace_engine(Some(WorkspaceEngine::global()))
}

#[tokio::test]
async fn grammar_profile_preserves_text_and_marks_incomplete_ast_results() {
    let workspace = TempWorkspace::new("grammar-profile-search");
    workspace.write_file("api.rb", "def lookup\nend\n");
    workspace.write_file("lib.rs", "pub fn lookup() {}\n");
    let full = cfg!(feature = "full");
    for config in [ToolRuntimeConfig::default(), warm()] {
        let text = search(
            &workspace,
            json!({"queries":[{"type":"text","pattern":"lookup"}]}),
            config,
        )
        .await;
        assert!(
            text.text.contains("api.rb") && !text.text.contains("unavailable"),
            "{}",
            text.text
        );
        for query in [
            json!({"type":"symbol", "pattern":"lookup"}),
            json!({"type":"text", "pattern":"lookup", "definition_body":true}),
            json!({"type":"regex", "pattern":"lookup", "enclosing_role":"def"}),
        ] {
            let out = search(&workspace, json!({"queries":[query]}), config).await;
            assert!(!out.is_error && out.text.contains("lib.rs"), "{}", out.text);
            assert_eq!(out.text.contains("grammar 'ruby'"), !full, "{}", out.text);
            assert_eq!(out.text.contains("api.rb"), full, "{}", out.text);
            let mut single = query;
            single["path"] = json!("api.rb");
            let only = search(&workspace, json!({"queries":[single]}), config).await;
            assert_eq!(only.is_error, !full, "{}", only.text);
            assert_eq!(only.text.contains("grammar 'ruby'"), !full, "{}", only.text);
        }
        let ast = search(
            &workspace,
            json!({"queries":[{"type":"ast", "language":"cs", "pattern":"lookup($X)"}]}),
            config,
        )
        .await;
        assert_eq!(ast.is_error, !full, "{}", ast.text);
        assert_eq!(
            ast.text.contains("grammar 'c-sharp'"),
            !full,
            "{}",
            ast.text
        );
    }
}

#[tokio::test]
async fn grammar_profile_only_reports_missing_parsers_for_lexical_hits() {
    let workspace = TempWorkspace::new("grammar-profile-lexical");
    workspace.write_file("api.rb", "def unrelated\nend\n");
    workspace.write_file("lib.rs", "pub fn retained() {}\n");
    for config in [ToolRuntimeConfig::default(), warm()] {
        for query in [
            json!({"type":"text", "pattern":"retained", "definition_body":true}),
            json!({"type":"regex", "pattern":"retained", "enclosing_role":"def"}),
            json!({"type":"regex", "pattern":"retained", "definition_body":true, "multiline":true}),
            json!({"type":"text", "pattern":"retained", "exclude_comments":true, "multiline":true}),
        ] {
            let mixed = search(&workspace, json!({"queries":[query]}), config).await;
            assert!(
                !mixed.is_error && mixed.text.contains("lib.rs"),
                "{}",
                mixed.text
            );
            assert!(!mixed.text.contains("unavailable"), "{}", mixed.text);
            let mut single = query;
            single["path"] = json!("api.rb");
            let empty = search(&workspace, json!({"queries":[single]}), config).await;
            assert!(
                !empty.is_error && !empty.text.contains("unavailable"),
                "{}",
                empty.text
            );
            single["pattern"] = json!("unrelated");
            let hit = search(&workspace, json!({"queries":[single]}), config).await;
            assert_eq!(hit.is_error, !cfg!(feature = "full"), "{}", hit.text);
            assert_eq!(
                hit.text.contains("grammar 'ruby'"),
                !cfg!(feature = "full"),
                "{}",
                hit.text
            );
        }
    }
}

#[tokio::test]
async fn symbol_prefers_implementation_but_preserves_exact_test_lookups() {
    let workspace = TempWorkspace::new("symbol-implementation");
    workspace.write_file("src/a/tests.rs", "fn log_read_paging() {}\n");
    workspace.write_file("src/b.rs", "fn read_log_page() {}\n");
    workspace.write_file("src/paging.rs", "fn flush() {}\n");
    for config in [ToolRuntimeConfig::default(), warm()] {
        for (pattern, exclude, expected) in [
            ("log read", false, "read_log_page"),
            ("paging", false, "log_read_paging"),
            ("log_read_paging", false, "fn log_read_paging"),
            ("log read", true, "read_log_page"),
        ] {
            let args =
                json!({"queries":[{"type":"symbol","pattern":pattern,"exclude_tests":exclude}]});
            let result = search(&workspace, args, config).await;
            let top = result.text.lines().find(|line| line.contains(": fn "));
            assert!(
                top.is_some_and(|hit| hit.ends_with(expected)),
                "{}",
                result.text
            );
            if exclude {
                assert!(!result.text.contains("tests.rs"), "{}", result.text);
            }
        }
    }
}

#[tokio::test]
async fn symbol_word_boundaries_docs_paths_and_ast_children_match_cold_and_warm() {
    let workspace = TempWorkspace::new("symbol-cold-warm");
    workspace.write_file(
        "src/HttpGateway/handlers.rs",
        "struct Service;\r\nimpl Service {\r\n    /// Rehydrates session cookies.\r\n    /// SecretSecondLine\r\n    #[inline]\r\n    fn parse_HTTP_request() {}\r\n}\r\n",
    );
    workspace.write_file("src/z.rs", "fn ParseHttpRequest() {}\n");
    workspace.write_file("src/a.rs", "fn parse_http_request() {}\n");
    workspace.write_file("src/ignored.rs", "fn parseHttpRequest() {}\n");
    workspace.write_file(".gitignore", "src/ignored.rs\n");
    workspace.write_file("tests/check.rs", "fn parse_http_request() {}\n");
    workspace.write_file("src/b.rs", "fn run() { let parse_http_request = 3; }\n");
    let args = json!({"queries":[
        {"type":"symbol","pattern":"parseHttpRequest", "exclude_tests":true},
        {"type":"symbol","pattern":"gateway cookies prq", "path":"src", "file_type":"rust"},
        {"type":"symbol","pattern":"SecretSecondLine"},
        {"type":"symbol","pattern":"parse", "glob":"src/z.rs"},
    ]});
    let cold = search(&workspace, args.clone(), ToolRuntimeConfig::default()).await;
    assert!(!cold.is_error, "{}", cold.text);
    assert_eq!(cold.text.matches("[static]").count(), 4, "{}", cold.text);
    assert!(
        cold.text
            .contains("src/HttpGateway/handlers.rs:6: fn parse_HTTP_request"),
        "{}",
        cold.text
    );
    assert_eq!(
        cold.text.matches("src/HttpGateway/handlers.rs:6").count(),
        2,
        "{}",
        cold.text
    );
    assert_eq!(cold.text.matches("src/z.rs:1").count(), 2, "{}", cold.text);
    assert_eq!(
        cold.text.matches("(no symbols matched)").count(),
        1,
        "{}",
        cold.text
    );
    for absent in ["ignored.rs", "tests/check.rs", "src/b.rs"] {
        assert!(!cold.text.contains(absent), "{}", cold.text);
    }
    for _ in 0..2 {
        let indexed = search(&workspace, args.clone(), warm()).await;
        assert_eq!(cold.text, indexed.text);
    }
}

#[tokio::test]
async fn symbol_cached_rows_reuse_ast_and_invalidate_on_modify_rollback_and_delete() {
    let workspace = TempWorkspace::new("symbol-invalidation");
    let before = "/// Rehydrate\nfn parse_user() {}\n";
    let path = workspace.write_file("user.rs", before);
    let analyzer = Arc::new(MockAstAnalyzer::new());
    let engine = WorkspaceEngine::global();
    let lookup = |pattern: &str| {
        run_batch_search(
            json!({"queries":[{"type":"symbol","pattern":pattern}]}),
            &workspace.root,
            warm(),
            Arc::<MockAstAnalyzer>::clone(&analyzer),
        )
    };
    let first = lookup("rehydrate").await;
    assert!(
        first.text.contains("user.rs:2: fn parse_user"),
        "{}",
        first.text
    );
    let fingerprint = FileFingerprint::from_path(&path).unwrap();
    let index = engine
        .ast_cache()
        .get_symbol_index(&path, fingerprint)
        .unwrap();
    assert_eq!(index.rows[0].words, "parse user");
    assert_eq!(index.rows[0].doc_words, "rehydrate");
    assert!(lookup("pu").await.text.contains("parse_user"));
    assert_eq!(analyzer.call_count(), 1);
    assert!(Arc::ptr_eq(
        &index,
        &engine
            .ast_cache()
            .get_symbol_index(&path, fingerprint)
            .unwrap()
    ));
    workspace.write_file("user.rs", "/// Revive\nfn parse_user() {}\n");
    assert!(
        lookup("rehydrate")
            .await
            .text
            .contains("(no symbols matched)")
    );
    assert!(lookup("revive").await.text.contains("parse_user"));
    workspace.write_file("user.rs", "fn changed() {}\n");
    engine.notify_paths_mutated(std::slice::from_ref(&path));
    assert!(lookup("changed").await.text.contains("fn changed"));
    workspace.write_file("user.rs", before);
    engine.invalidate_paths(std::slice::from_ref(&path));
    assert_eq!(first.text, lookup("rehydrate").await.text);
    assert!(!lookup("changed").await.text.contains("fn changed"));
    fs::remove_file(&path).unwrap();
    engine.invalidate_paths(std::slice::from_ref(&path));
    assert!(lookup("parse").await.text.contains("(no symbols matched)"));
    assert!(
        engine
            .ast_cache()
            .get_symbol_index(&path, fingerprint)
            .is_none()
    );
}

#[tokio::test]
async fn direct_symbol_search_rechecks_index_and_ignored_outline_without_watcher_events() {
    static ENGINE: std::sync::OnceLock<WorkspaceEngine> = std::sync::OnceLock::new();
    let engine = ENGINE.get_or_init(WorkspaceEngine::new_default);
    let config = ToolRuntimeConfig::default().with_workspace_engine(Some(engine));
    let workspace = TempWorkspace::new("symbol-same-fingerprint");
    let before = "fn before_token() {}\n";
    let after = "fn latest_token() {}\n";
    workspace.write_file(".gitignore", "ignored.rs\n");
    let single = workspace.write_file("single.rs", before);
    let ignored = workspace.write_file("ignored.rs", before);
    let repo = engine.get_or_create_repo(&workspace.root);
    repo.sync_if_needed(true);
    assert!(!repo.read_state().watcher_active);
    assert!(!repo.read_state().path_to_idx.contains_key("ignored.rs"));

    let query = json!({"type":"symbol", "pattern":"token", "path":"single.rs"});
    let first = search(&workspace, json!({"queries":[query]}), config).await;
    assert!(first.text.contains("fn before_token"), "{}", first.text);
    let cache = engine.ast_cache();
    let single_fp = FileFingerprint::from_path(&single).unwrap();
    let ignored_fp = FileFingerprint::from_path(&ignored).unwrap();
    let canonical = agyrs_core::paths::canonicalize_best_effort(&ignored);
    cache.put_outline_canonical(
        &canonical,
        ignored_fp,
        Arc::from(before),
        Arc::from(TreeSitterAstAnalyzer.extract_symbols_from_str(&ignored, before)),
    );

    for (path, fp) in [(&single, single_fp), (&ignored, ignored_fp)] {
        let mtime = path.metadata().unwrap().modified().unwrap();
        fs::rename(path, path.with_extension("previous")).unwrap();
        fs::write(path, after).unwrap();
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        assert_eq!(FileFingerprint::from_path(path), Some(fp));
    }
    // Fingerprint-only callers can still inspect the old, uninvalidated snapshots.
    assert_eq!(
        cache.get_symbol_index(&single, single_fp).unwrap().rows[0].name,
        "before_token"
    );
    assert!(cache.get_symbol_index(&ignored, ignored_fp).is_none());
    assert_eq!(
        cache
            .get_outline_canonical(&canonical, ignored_fp)
            .unwrap()
            .source_text
            .as_ref(),
        before
    );

    let args = json!({"queries":[query, {
        "type":"symbol", "pattern":"token", "glob":"ignored.rs", "include_ignored":true
    }]});
    let result = search(&workspace, args, config).await;
    assert!(!result.is_error, "{}", result.text);
    for name in ["single.rs", "ignored.rs"] {
        assert!(
            result.text.contains(&format!("{name}:1: fn latest_token")),
            "{}",
            result.text
        );
    }
    assert!(!result.text.contains("before_token"), "{}", result.text);
}

#[tokio::test]
async fn symbol_first_doc_line_for_jsdoc_and_python_not_body_text() {
    let workspace = TempWorkspace::new("symbol-doc-formats");
    workspace.write_file("tasks.py", "def load_state():\n    \"\"\"\n    Refreshes cached credentials\n    NeverSecondLine\n    \"\"\"\n    return 42\n");
    workspace.write_file("tasks.ts", "/**\n * Refreshes cached credentials\n * NeverSecondLine\n */\nexport function loadState() {}\n");
    let result = search(
        &workspace,
        json!({"queries":[
            {"type":"symbol", "pattern":"credentials load"},
            {"type":"symbol", "pattern":"NeverSecondLine"},
        ]}),
        warm(),
    )
    .await;
    assert!(result.text.contains("tasks.py:1:"), "{}", result.text);
    assert!(result.text.contains("tasks.ts:5:"), "{}", result.text);
    assert_eq!(
        result.text.matches("(no symbols matched)").count(),
        1,
        "{}",
        result.text
    );
}

#[tokio::test]
async fn symbol_rank_is_total_and_limited_under_parallelism_and_byte_budget() {
    let workspace = TempWorkspace::new("symbol-budget");
    for number in (0..50).rev() {
        workspace.write_file(&format!("代码/file_{number:02}.rs"), "fn save_state() {}\n");
    }
    workspace.write_file("a.rs", "/// save state\nfn render() {}\n");
    workspace.write_file("b.rs", "fn saveStatePrefix() {}\n");
    let args = json!({"queries":[{"type":"symbol", "pattern":"save state", "max_results":2}]});
    let result = search(&workspace, args.clone(), warm()).await;
    assert!(
        result.text.contains("[static] [partial]"),
        "{}",
        result.text
    );
    assert!(
        result
            .text
            .contains("代码/file_00.rs:1: fn save_state\n代码/file_01.rs:1: fn save_state"),
        "{}",
        result.text
    );
    assert!(
        result.text.contains("showing 2 of 52 symbols"),
        "{}",
        result.text
    );
    for _ in 0..3 {
        assert_eq!(
            result.text,
            search(&workspace, args.clone(), warm()).await.text
        );
    }
    let config = ToolRuntimeConfig {
        inline_max_bytes: 1024,
        spill_enabled: false,
        ..warm()
    };
    let small = search(
        &workspace,
        json!({"max_chars":600, "queries":[{"type":"symbol", "pattern":"save state"}]}),
        config,
    )
    .await;
    assert!(
        !small.is_error && small.text.chars().count() <= 600 && small.text.len() <= 1024,
        "{}",
        small.text
    );
}

#[tokio::test]
async fn symbol_rejects_inapplicable_flags_invalid_queries_and_cancellation() {
    let workspace = TempWorkspace::new("symbol-invalid");
    for query in [
        json!({"type":"symbol", "pattern":"x", "case_sensitive":false}),
        json!({"type":"symbol", "pattern":"x", "definition_body":true}),
        json!({"type":"symbol", "pattern":"___"}),
        json!({"type":"symbol", "pattern":"request ".repeat(33)}),
    ] {
        let result = search(&workspace, json!({"queries":[query]}), warm()).await;
        assert!(
            result.is_error && result.text.contains("symbol"),
            "{}",
            result.text
        );
    }
    let cancel = CancellationToken::new();
    cancel.cancel();
    let result = run_batch_search_with_cancel(
        json!({"queries":[{"type":"symbol","pattern":"example"}]}),
        &workspace.root,
        warm(),
        Arc::new(TreeSitterAstAnalyzer),
        Some(cancel),
    )
    .await;
    assert!(
        result.is_error && result.text.contains("cancelled"),
        "{}",
        result.text
    );
}
