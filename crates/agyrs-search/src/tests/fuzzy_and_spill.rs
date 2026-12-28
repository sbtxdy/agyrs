//! Tests for `type: "fuzzy"` validation, cold/warm index parity, and `batch_search` result spilling.

use super::{TempWorkspace, spill_env};
use crate::parse::parse_single_query;
use crate::{FuzzyFileSearch, QUERY_KEYS, run_batch_search};
use agyrs_core::workspace::WorkspaceEngine;
use agyrs_core::{NoopAstAnalyzer, ToolRuntimeConfig};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

struct SpillFileGuard(Option<PathBuf>);

fn set_ro_for_cleanup(path: &std::path::Path, ro: bool) {
    if let Ok(meta) = std::fs::metadata(path) {
        let mut perms = meta.permissions();
        perms.set_readonly(ro);
        let _ = std::fs::set_permissions(path, perms);
    }
}

impl Drop for SpillFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            set_ro_for_cleanup(&path, false);
            let _ = std::fs::remove_file(path);
        }
    }
}

fn extract_spill_path(text: &str) -> Option<PathBuf> {
    let prefix = "[full output spilled (";
    let start = text.find(prefix)?;
    let rest = &text[start + prefix.len()..];
    let after_meta = rest.split_once("): ")?.1;
    let raw_path = after_meta.split_once(" — read_slices by line range]")?.0;
    Some(PathBuf::from(raw_path.trim()))
}

fn hot_engine() -> &'static WorkspaceEngine {
    static ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
    ENGINE.get_or_init(WorkspaceEngine::new_default)
}

#[test]
fn fuzzy_rejects_inapplicable_text_fields_even_with_default_values() {
    assert!(QUERY_KEYS.contains(&"type"));
    let disallowed_cases: &[(&str, Value)] = &[
        ("multiline", json!(false)),
        ("context_lines", json!(0)),
        ("word_boundary", json!(false)),
        ("enclosing", json!(false)),
        ("definition_body", json!(false)),
        ("enclosing_role", json!("all")),
        ("exclude_comments", json!(false)),
        ("exclude_strings", json!(false)),
        ("encoding", json!("auto")),
        ("with_stats", json!(false)),
        ("kind", json!("file")),
        ("output_mode", json!("content")),
        ("sort_by", json!("path")),
        ("case_sensitive", json!(true)),
    ];

    for (field, val) in disallowed_cases {
        let mut obj = json!({
            "type": "fuzzy",
            "pattern": "worker",
        });
        obj.as_object_mut()
            .expect("object")
            .insert((*field).to_string(), val.clone());
        let err = parse_single_query(obj.as_object().expect("query object"))
            .expect_err("disallowed field must be rejected for fuzzy");
        assert!(
            err.contains("fuzzy") && err.contains(field),
            "expected clear error mentioning fuzzy and {field}, got: {err}"
        );
    }

    let allowed = json!({
        "type": "fuzzy",
        "pattern": "worker",
        "path": "src",
        "glob": "*.rs",
        "file_type": "rust",
        "include_ignored": false,
        "max_depth": 3,
        "max_results": 10,
        "max_line_chars": 120
    });
    let parsed = parse_single_query(allowed.as_object().expect("allowed query"))
        .expect("allowed fuzzy fields should parse cleanly");
    assert_eq!(parsed.pattern, "worker");
    assert_eq!(parsed.max_results, 10);
    assert_eq!(parsed.max_line_chars, 120);
}

#[tokio::test]
async fn fuzzy_cold_and_indexed_engine_match_identically_with_filters() {
    let ws = TempWorkspace::new("fuzzy-parity");
    ws.write_file(".gitignore", "ignored_dir/\n");
    ws.write_file("src/worker.rs", "pub fn work() {}\n");
    ws.write_file("src/nested/deep/worker_helper.rs", "pub fn help() {}\n");
    ws.write_file("src/worker.ts", "export const w = 1;\n");
    ws.write_file("docs/worker_notes.md", "# notes\n");
    ws.write_file("ignored_dir/worker_secret.rs", "pub fn secret() {}\n");

    let queries = json!({
        "queries": [
            { "type": "fuzzy", "pattern": "worker", "file_type": "rust" },
            { "type": "fuzzy", "pattern": "worker", "glob": "src/*.rs", "max_depth": 2 },
            { "type": "fuzzy", "pattern": "wh", "path": "src", "file_type": "rust", "max_results": 5 }
        ]
    });

    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(NoopAstAnalyzer);
    let cold_out = run_batch_search(
        queries.clone(),
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!cold_out.is_error, "cold fuzzy failed: {}", cold_out.text);

    let hot_cfg = ToolRuntimeConfig::default().with_workspace_engine(Some(hot_engine()));
    let _warmup = run_batch_search(queries.clone(), &ws.root, hot_cfg, Arc::clone(&analyzer)).await;
    let warm_out = run_batch_search(queries, &ws.root, hot_cfg, Arc::clone(&analyzer)).await;
    assert!(!warm_out.is_error, "warm fuzzy failed: {}", warm_out.text);
    assert_eq!(cold_out.text, warm_out.text);
    assert!(warm_out.text.contains("src/worker.rs"), "{}", warm_out.text);
    assert!(!warm_out.text.contains("worker.ts"), "{}", warm_out.text);
    assert!(
        !warm_out.text.contains("worker_secret.rs"),
        "{}",
        warm_out.text
    );

    // `include_ignored: true` must fall back cleanly to cold disk traversal.
    let ignored_out = run_batch_search(
        json!({
            "queries": [
                { "type": "fuzzy", "pattern": "secret", "include_ignored": true }
            ]
        }),
        &ws.root,
        hot_cfg,
        analyzer,
    )
    .await;
    assert!(!ignored_out.is_error, "{}", ignored_out.text);
    assert!(
        ignored_out.text.contains("ignored_dir/worker_secret.rs"),
        "{}",
        ignored_out.text
    );
}

#[tokio::test]
async fn fuzzy_cold_and_indexed_ranking_parity_for_stem_segments_and_tests() {
    let ws = TempWorkspace::new("fuzzy-ranking-parity");
    ws.write_file("a_crate/tests/worker.rs", "fn t() {}\n");
    ws.write_file("a_crate/tests/worker_test.rs", "fn wt() {}\n");
    ws.write_file("src/worker.rs", "pub fn work() {}\n");
    ws.write_file("src/worker_helper.rs", "pub fn help() {}\n");
    ws.write_file("crates/agyrs-edits/src/plan/matcher.rs", "pub fn m() {}\n");
    ws.write_file("crates/agyrs-edits/src/matcher/mod.rs", "pub fn m() {}\n");
    ws.write_file("crates/dead_items/src/matcher.rs", "pub fn d() {}\n");
    ws.write_file("crates/agyrs-lsp/src/client.rs", "pub fn c() {}\n");
    ws.write_file("crates/agyrs-lsp/src/client/mod.rs", "pub fn c() {}\n");

    let queries = json!({
        "queries": [
            { "type": "fuzzy", "pattern": "worker", "file_type": "rust" },
            { "type": "fuzzy", "pattern": "edits/matcher", "file_type": "rust" },
            { "type": "fuzzy", "pattern": "lsp/client", "file_type": "rust" },
            { "type": "fuzzy", "pattern": "worker_test", "file_type": "rust" },
            { "type": "fuzzy", "pattern": "worker", "file_type": "rust", "max_results": 2 }
        ]
    });

    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(NoopAstAnalyzer);
    let cold_out = run_batch_search(
        queries.clone(),
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!cold_out.is_error, "cold fuzzy failed: {}", cold_out.text);

    let hot_cfg = ToolRuntimeConfig::default().with_workspace_engine(Some(hot_engine()));
    let _warmup = run_batch_search(queries.clone(), &ws.root, hot_cfg, Arc::clone(&analyzer)).await;
    let warm_out = run_batch_search(queries, &ws.root, hot_cfg, analyzer).await;
    assert!(!warm_out.is_error, "warm fuzzy failed: {}", warm_out.text);
    assert_eq!(
        cold_out.text, warm_out.text,
        "cold and warm fuzzy rankings must match identically"
    );

    let starts: Vec<usize> = (1..=5)
        .map(|i| {
            warm_out
                .text
                .find(&format!("## Query {i} "))
                .unwrap_or_else(|| panic!("missing ## Query {i} in:\n{}", warm_out.text))
        })
        .collect();
    let sec = |idx: usize| -> &str {
        let end = starts.get(idx + 1).copied().unwrap_or(warm_out.text.len());
        &warm_out.text[starts[idx]..end]
    };

    let q1 = sec(0);
    let pos_prod = q1.find("src/worker.rs").expect("src/worker.rs");
    let pos_test_same = q1
        .find("a_crate/tests/worker.rs")
        .expect("a_crate/tests/worker.rs");
    let pos_helper = q1
        .find("src/worker_helper.rs")
        .expect("src/worker_helper.rs");
    let pos_test_prefix = q1
        .find("a_crate/tests/worker_test.rs")
        .expect("a_crate/tests/worker_test.rs");
    assert!(
        pos_prod < pos_test_same && pos_test_same < pos_helper && pos_helper < pos_test_prefix,
        "expected exact-stem prod > exact-stem test > prefix prod > prefix test:\n{q1}"
    );

    let q2 = sec(1);
    let pos_plan = q2
        .find("crates/agyrs-edits/src/plan/matcher.rs")
        .expect("plan/matcher.rs");
    let pos_mod = q2
        .find("crates/agyrs-edits/src/matcher/mod.rs")
        .expect("matcher/mod.rs");
    let pos_dead = q2
        .find("crates/dead_items/src/matcher.rs")
        .expect("dead_items/src/matcher.rs");
    assert!(
        pos_plan < pos_mod && pos_mod < pos_dead,
        "expected segment basename > segment dir > weak full-path subseq:\n{q2}"
    );

    let q3 = sec(2);
    let pos_lsp_client = q3
        .find("crates/agyrs-lsp/src/client.rs")
        .expect("lsp/client.rs");
    let pos_lsp_mod = q3
        .find("crates/agyrs-lsp/src/client/mod.rs")
        .expect("lsp/client/mod.rs");
    assert!(
        pos_lsp_client < pos_lsp_mod,
        "expected basename tail before dir tail:\n{q3}"
    );

    let q4 = sec(3);
    let first_q4_line = q4.lines().nth(1).unwrap_or("");
    assert_eq!(first_q4_line, "a_crate/tests/worker_test.rs", "q4:\n{q4}");

    let q5 = sec(4);
    assert!(
        q5.contains("src/worker.rs")
            && q5.contains("a_crate/tests/worker.rs")
            && !q5.contains("worker_helper.rs")
            && !q5.contains("worker_test.rs"),
        "max_results=2 pruning should retain top-2 exact stem hits:\n{q5}"
    );
}

#[test]
fn fuzzy_file_search_run_filtered_preserves_cli_and_supports_filters() {
    let ws = TempWorkspace::new("fuzzy-cli-filtered");
    ws.write_file("src/alpha_runner.rs", "fn a() {}\n");
    ws.write_file("src/alpha_runner.ts", "export const a = 1;\n");
    ws.write_file("docs/alpha_runner.md", "doc\n");

    let searcher = FuzzyFileSearch {
        pattern: "alpha",
        path: None,
        include_ignored: false,
        max_depth: None,
        max_results: 10,
    };
    let plain = searcher.run(&ws.root, 10).expect("plain run");
    assert!(plain.contains("src/alpha_runner.rs"), "{plain}");
    assert!(plain.contains("src/alpha_runner.ts"), "{plain}");

    let filtered = searcher
        .run_filtered(&ws.root, Some("src/**"), Some("rust"), 10)
        .expect("filtered run");
    assert!(filtered.contains("src/alpha_runner.rs"), "{filtered}");
    assert!(!filtered.contains("src/alpha_runner.ts"), "{filtered}");
    assert!(!filtered.contains("docs/alpha_runner.md"), "{filtered}");
}

#[tokio::test]
async fn spill_and_result_limit_preserve_both_continuations() {
    let workspace = TempWorkspace::new("result-and-spill");
    for index in 0..52 {
        workspace.write_file(
            &format!("source_{index:02}.rs"),
            &format!("pub fn query_marker_{index:02}() {{}}\n"),
        );
    }
    let config = ToolRuntimeConfig {
        spill_enabled: true,
        spill_max_chars: 32_000,
        ..ToolRuntimeConfig::default()
    };
    let out = run_batch_search(
        json!({"queries":[{"type":"text", "pattern":"query_marker", "max_results":40}],"max_chars":500}),
        &workspace.root, config, Arc::new(NoopAstAnalyzer),
    ).await;
    if spill_env::available() {
        let _cleanup = SpillFileGuard(extract_spill_path(&out.text));
        let meta = out.structured_content.expect("spill and result cursors");
        assert_eq!(meta["cursor"]["tool"], "read_slices", "{meta}");
        let next = &meta["next_results"]["cursor"];
        assert_eq!(next["tool"], "batch_search", "{meta}");
        assert_eq!(next["arguments"]["result_offset"], 40);
        let resumed = run_batch_search(
            next["arguments"].clone(),
            &workspace.root,
            ToolRuntimeConfig::default(),
            Arc::new(NoopAstAnalyzer),
        )
        .await;
        assert!(
            resumed.text.contains("query_marker_40") && !resumed.text.contains("query_marker_39"),
            "{}",
            resumed.text
        );
    }
}

#[tokio::test]
async fn batch_search_spills_oversized_results_and_respects_budget() {
    let ws = TempWorkspace::new("batch-spill");
    for idx in 0..45 {
        ws.write_file(
            &format!("src/item_{idx:02}.rs"),
            &format!("pub fn batch_spill_marker_{idx:02}() {{}}\n"),
        );
    }

    let cfg = ToolRuntimeConfig {
        inline_max_bytes: 900,
        spill_enabled: true,
        spill_max_chars: 32_000,
        ..ToolRuntimeConfig::default()
    };
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "batch_spill_marker", "max_results": 50 }
            ]
        }),
        &ws.root,
        cfg,
        Arc::new(NoopAstAnalyzer),
    )
    .await;

    assert!(!out.is_error, "{}", out.text);
    assert!(
        out.text.len() <= cfg.inline_max_bytes,
        "inline bytes {} exceeded {}",
        out.text.len(),
        cfg.inline_max_bytes
    );

    let out = agyrs_core::budget::clamp_tool_output_to_wire_bytes(out, cfg.inline_max_bytes);
    if spill_env::available() {
        assert!(
            out.text.contains("[full output spilled ("),
            "expected spill footer in:\n{}",
            out.text
        );
        let spilled_path = extract_spill_path(&out.text).expect("extract spilled path");
        let metadata = out
            .structured_content
            .as_ref()
            .expect("structured continuation");
        assert_eq!(metadata["complete"], false);
        assert_eq!(metadata["cursor"]["tool"], "read_slices");
        let range = &metadata["cursor"]["arguments"]["slices"][0];
        assert_eq!(range["path"], json!(spilled_path));
        let _cleanup = SpillFileGuard(Some(spilled_path.clone()));
        let meta = std::fs::metadata(&spilled_path).expect("spilled file metadata");
        assert!(
            meta.permissions().readonly(),
            "spilled file must be readonly"
        );
        let full = std::fs::read_to_string(&spilled_path).expect("read spilled file");
        assert_eq!(range["expected_rev"], agyrs_core::rev::content_rev(&full));
        assert!(
            full.contains("item_00.rs") && full.contains("item_44.rs"),
            "{full}"
        );
    }
}

#[tokio::test]
async fn batch_search_spill_locates_hidden_queries_without_skipping_prefix_rows() {
    if !spill_env::available() {
        return;
    }
    let ws = TempWorkspace::new("spill-query-nav");
    // A filename can look exactly like another query header in the result body.
    let decoy = "## Query 2 [text] beta [lexical]";
    ws.write_file(decoy, &format!("alpha {}\n", "界".repeat(32)).repeat(32));
    ws.write_file("tail.txt", "beta second_result\ngamma third_result\n");
    let config = ToolRuntimeConfig {
        inline_max_bytes: 2_400,
        spill_enabled: true,
        spill_max_chars: 32_000,
        ..ToolRuntimeConfig::default()
    };
    let max_chars = 730;
    let out = run_batch_search(
        json!({
            "max_chars": max_chars,
            "queries": [
                {"type":"text", "pattern":"alpha"},
                {"type":"text", "pattern":"beta"},
                {"type":"text", "pattern":"gamma"}
            ]
        }),
        &ws.root,
        config,
        Arc::new(NoopAstAnalyzer),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    let path = extract_spill_path(&out.text).expect("spill path");
    let _cleanup = SpillFileGuard(Some(path.clone()));
    let full = std::fs::read_to_string(&path).unwrap();
    let rows: Vec<_> = full.lines().collect();
    let out = agyrs_core::budget::clamp_tool_output_to_wire_bytes(out, config.inline_max_bytes);
    assert!(out.text.len() <= config.inline_max_bytes && out.text.chars().count() <= max_chars);

    let seen = full
        .lines()
        .zip(out.text.lines())
        .take_while(|(a, b)| a == b)
        .count();
    assert!(rows[..seen].contains(&decoy), "{}", out.text);
    let meta = out.structured_content.unwrap();
    assert_eq!(meta["cursor"]["tool"], "read_slices");
    let slice = &meta["cursor"]["arguments"]["slices"][0];
    assert_eq!(slice["path"], json!(path));
    assert_eq!(slice["start_line"], seen + 1);
    assert_eq!(slice["end_line"], rows.len());
    assert_eq!(slice["expected_rev"], agyrs_core::rev::content_rev(&full));

    let q2 = rows
        .iter()
        .rposition(|s| s.starts_with("## Query 2 "))
        .unwrap()
        + 1;
    let q3 = rows
        .iter()
        .rposition(|s| s.starts_with("## Query 3 "))
        .unwrap()
        + 1;
    assert!(q2 > seen && q3 > q2);
    assert!(rows[q3 - 3].ends_with("second_result"));
    assert!(rows.last().unwrap().ends_with("third_result"));
    let nav = format!("[spill Q2 L{q2}-{}, Q3 L{q3}-{}]", q3 - 2, rows.len());
    assert!(out.text.contains(&nav), "expected {nav} in {}", out.text);
}

#[tokio::test]
async fn tiny_budget_spills_query_cursors_without_losing_replay_or_source_binding() {
    if !spill_env::available() {
        return;
    }
    let ws = TempWorkspace::new("spill-multi-page");
    let source = "alpha1 beta1\nalpha2 beta2\nalpha3 beta3\nalpha4 beta4\n";
    ws.write_file("page.txt", source);
    let config = ToolRuntimeConfig {
        inline_max_bytes: 1024,
        spill_enabled: true,
        ..ToolRuntimeConfig::default()
    };
    let queries = json!([
        {"type":"text", "pattern":"alpha", "max_results":2},
        {"type":"text", "pattern":"beta", "max_results":2}
    ]);
    let out = run_batch_search(
        json!({"queries":queries}),
        &ws.root,
        config,
        Arc::new(NoopAstAnalyzer),
    )
    .await;
    let out = agyrs_core::budget::clamp_tool_output_to_wire_bytes(out, config.inline_max_bytes);
    let meta = out.structured_content.expect("readable spill metadata");
    assert_eq!(meta["cursor"]["tool"], "read_slices", "{meta}");
    let slice = &meta["cursor"]["arguments"]["slices"][0];
    let path = std::path::PathBuf::from(slice["path"].as_str().unwrap());
    let _cleanup = SpillFileGuard(Some(path.clone()));
    let full = std::fs::read_to_string(path).unwrap();
    assert_eq!(slice["expected_rev"], agyrs_core::rev::content_rev(&full));
    assert_eq!(meta["next_results"]["format"], "jsonl");
    let start = meta["next_results"]["start_line"].as_u64().unwrap() as usize;
    assert_eq!(meta["next_results"]["end_line"], start + 1);
    for idx in 0..2 {
        let row = full.lines().nth(start + idx - 1).unwrap();
        let page: serde_json::Value = serde_json::from_str(row).unwrap();
        assert_eq!(page["query_index"], idx + 1);
        let args = &page["cursor"]["arguments"];
        assert_eq!(args["queries"][0], queries[idx]);
        let next =
            run_batch_search(args.clone(), &ws.root, config, Arc::new(NoopAstAnalyzer)).await;
        assert!(
            !next.is_error && next.text.contains("alpha3 beta3"),
            "{}",
            next.text
        );
        ws.write_file("page.txt", &format!("{source}drift\n"));
        let stale =
            run_batch_search(args.clone(), &ws.root, config, Arc::new(NoopAstAnalyzer)).await;
        assert!(stale.is_error && stale.text.contains("expected_rev"));
        ws.write_file("page.txt", source);
    }
    let long_pattern = "x".repeat(900);
    ws.write_file("large.txt", &format!("{long_pattern}\n").repeat(5));
    let result = run_batch_search(
        json!({"queries":[{"type":"text", "pattern":long_pattern, "max_results":2}]}),
        &ws.root,
        config,
        Arc::new(NoopAstAnalyzer),
    )
    .await;
    let metadata = result.structured_content.unwrap();
    let path = std::path::PathBuf::from(
        metadata["cursor"]["arguments"]["slices"][0]["path"]
            .as_str()
            .unwrap(),
    );
    let _cleanup = SpillFileGuard(Some(path.clone()));
    let full = std::fs::read_to_string(path).unwrap();
    let page: serde_json::Value = serde_json::from_str(full.lines().last().unwrap()).unwrap();
    let replay = &page["cursor"]["arguments"];
    assert_eq!(replay["result_offset"], 2);
    assert_eq!(replay["queries"][0]["pattern"], long_pattern);
}

#[tokio::test]
async fn ast_long_query_spills_whole_rows_and_replays_in_a_tiny_budget() {
    let ws = TempWorkspace::new("spill-ast-page");
    let name = "f".repeat(960);
    ws.write_file("src/many.py", &format!("{name}(1)\n{name}(2)\n{name}(3)\n"));
    let config = ToolRuntimeConfig {
        inline_max_bytes: 1024,
        spill_enabled: true,
        ..ToolRuntimeConfig::default()
    };
    for path in ["src/many.py", "src"] {
        let query = json!({
            "type":"ast", "language":"py", "pattern":format!("{name}($V)"),
            "path":path, "max_results":2
        });
        let mut args = json!({"queries":[query]});
        for (expected, more) in [(vec![1, 2], true), (vec![3], false)] {
            let output = run_batch_search(
                args.clone(),
                &ws.root,
                config,
                Arc::new(agyrs_outline::TreeSitterAstAnalyzer),
            )
            .await;
            assert!(!output.is_error, "{}", output.text);
            let output = agyrs_core::budget::clamp_tool_output_to_wire_bytes(
                output,
                config.inline_max_bytes,
            );
            let meta = output.structured_content.unwrap();
            assert_eq!(meta["scan_complete"], true, "{meta}");
            if !spill_env::available() {
                break;
            }
            assert_eq!(meta["cursor"]["tool"], "read_slices", "{meta}");
            let slice = &meta["cursor"]["arguments"]["slices"][0];
            let spill = PathBuf::from(slice["path"].as_str().unwrap());
            let _cleanup = SpillFileGuard(Some(spill.clone()));
            let full = std::fs::read_to_string(spill).unwrap();
            assert_eq!(slice["expected_rev"], agyrs_core::rev::content_rev(&full));
            let rows: Vec<Value> = full
                .lines()
                .filter(|line| line.starts_with('{'))
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            let hits: Vec<_> = rows.iter().filter_map(|row| row["line"].as_u64()).collect();
            assert_eq!(hits, expected);
            assert_eq!(meta["results_omitted"], more);
            if more {
                assert_eq!(meta["next_results"]["format"], "jsonl");
                assert_eq!(meta["next_results"]["start_line"], full.lines().count());
                args = rows.last().unwrap()["cursor"]["arguments"].clone();
                assert_eq!(args["result_offset"], 2);
                assert_eq!(args["queries"][0], query);
            }
        }
    }
}

#[tokio::test]
async fn batch_search_spill_respects_explicit_max_chars_and_preserves_truncated_summary() {
    let ws = TempWorkspace::new("batch-spill-max-chars");
    for idx in 0..45 {
        ws.write_file(
            &format!("src/item_{idx:02}.rs"),
            &format!("pub fn spill_char_budget_marker_{idx:02}() {{}}\n"),
        );
    }

    let max_chars = 600;
    let cfg = ToolRuntimeConfig {
        inline_max_bytes: 9_800,
        spill_enabled: true,
        spill_max_chars: 32_000,
        ..ToolRuntimeConfig::default()
    };
    let out = run_batch_search(
        json!({
            "max_chars": max_chars,
            "queries": [
                { "type": "text", "pattern": "spill_char_budget_marker", "max_results": 50 }
            ]
        }),
        &ws.root,
        cfg,
        Arc::new(NoopAstAnalyzer),
    )
    .await;

    assert!(!out.is_error, "{}", out.text);
    assert!(
        out.text.chars().count() <= max_chars && out.text.len() <= cfg.inline_max_bytes,
        "output exceeded explicit max_chars={max_chars} (chars={}, bytes={}):\n{}",
        out.text.chars().count(),
        out.text.len(),
        out.text
    );

    if spill_env::available() {
        let spilled_path = extract_spill_path(&out.text).expect("extract spilled path");
        let _cleanup = SpillFileGuard(Some(spilled_path));
        assert!(
            out.text.contains("[truncated:"),
            "expected preserved truncation summary line alongside spill footer:\n{}",
            out.text
        );
        assert!(
            out.text.contains("[full output spilled ("),
            "expected spill footer:\n{}",
            out.text
        );
    }
}

#[tokio::test]
async fn fuzzy_leading_single_slash_anchors_root_top_level_cold_and_hot() {
    let ws = TempWorkspace::new("fuzzy-root-slash");
    ws.write_file("worker.rs", "pub fn top() {}\n");
    ws.write_file("worker_extra.rs", "pub fn extra() {}\n");
    ws.write_file("src/worker.rs", "pub fn nested() {}\n");
    ws.write_file("src/nested/worker.rs", "pub fn deep() {}\n");

    let queries = json!({
        "queries": [
            { "type": "fuzzy", "pattern": "/worker.rs" },
            { "type": "fuzzy", "pattern": "/worker" },
            { "type": "fuzzy", "pattern": "/worker.rs", "path": "src" },
            { "type": "fuzzy", "pattern": "/src/worker.rs" }
        ]
    });

    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(NoopAstAnalyzer);
    let cold = run_batch_search(
        queries.clone(),
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    let hot_cfg = ToolRuntimeConfig::default().with_workspace_engine(Some(hot_engine()));
    let _warm = run_batch_search(queries.clone(), &ws.root, hot_cfg, Arc::clone(&analyzer)).await;
    let hot = run_batch_search(queries, &ws.root, hot_cfg, analyzer).await;

    assert!(!cold.is_error, "{}", cold.text);
    assert!(!hot.is_error, "{}", hot.text);
    assert_eq!(cold.text, hot.text, "cold/hot leading-slash mismatch");

    let bodies: Vec<Vec<&str>> = hot
        .text
        .split("## Query ")
        .skip(1)
        .map(|sec| {
            sec.split_once('\n')
                .map_or("", |(_, b)| b)
                .trim()
                .lines()
                .collect()
        })
        .collect();
    assert_eq!(
        bodies[0],
        vec!["worker.rs", "worker_extra.rs"],
        "q1:\n{}",
        hot.text
    );
    assert_eq!(
        bodies[1],
        vec!["worker.rs", "worker_extra.rs"],
        "q2:\n{}",
        hot.text
    );
    assert_eq!(bodies[2], vec!["src/worker.rs"], "q3:\n{}", hot.text);
    assert_eq!(
        bodies[3].first().copied(),
        Some("src/worker.rs"),
        "q4:\n{}",
        hot.text
    );
}

#[test]
fn indexed_fuzzy_direct_call_aligns_windows_mismatched_subdir_casing() {
    static WIN_FUZZY_ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
    let engine = WIN_FUZZY_ENGINE.get_or_init(WorkspaceEngine::new_default);

    let ws = TempWorkspace::new("indexed-fuzzy-win-case");
    ws.write_file("crates/core/worker.rs", "pub fn w() {}\n");
    ws.write_file("other/worker.rs", "pub fn o() {}\n");

    let repo = engine.get_or_create_repo(&ws.root);
    repo.sync_if_needed(false);

    let mut q = crate::SearchQuery::new(crate::SearchQueryType::Fuzzy, "worker");
    q.path = Some("Crates/Core".to_string());
    let budget = crate::parse::types::QueryBudget::from_timeout_secs(10);
    let search_root = ws.root.join("Crates/Core");

    let with_pre = crate::scan::indexed::try_run_indexed_fuzzy(
        &q,
        &search_root,
        &ws.root,
        &budget,
        engine,
        Some(&repo),
        Some("Crates/Core"),
    )
    .expect("direct indexed_fuzzy with unaligned pre_sub_prefix should hit warm index")
    .expect("ok")
    .text;
    assert!(
        with_pre.contains("worker.rs") && !with_pre.contains("other/worker.rs"),
        "{with_pre}"
    );

    let direct = crate::scan::indexed::try_run_indexed_fuzzy(
        &q,
        &search_root,
        &ws.root,
        &budget,
        engine,
        None,
        None,
    )
    .expect("direct indexed_fuzzy without pre-sync should hit warm index")
    .expect("ok")
    .text;
    assert!(
        direct.contains("worker.rs") && !direct.contains("other/worker.rs"),
        "{direct}"
    );
}
