use super::{TempWorkspace, spill_env};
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

#[tokio::test]
async fn source_notices_are_ordinary_hits_and_real_limits_are_reported() {
    let workspace = TempWorkspace::new("literal-notices");
    workspace.write_file(
        "source.txt",
        "hit ... [truncated: example]\nhit [incomplete scan: example]\n",
    );
    let query = json!({"type":"text", "pattern":"hit"});
    let all = search(&workspace, json!({"queries":[query]}), false).await;
    assert!(!all.text.contains("[partial]"), "{}", all.text);
    let metadata = all.structured_content.unwrap();
    assert_eq!(metadata["complete"], true, "{metadata}");
    assert_eq!(metadata["scan_complete"], true);
    assert_eq!(metadata["results_omitted"], false);

    let capped = search(
        &workspace,
        json!({"queries":[
            {"type":"text", "pattern":"hit", "max_results":1}
        ]}),
        false,
    )
    .await;
    assert!(capped.text.contains("[partial]"));
    let metadata = capped.structured_content.unwrap();
    assert_eq!(metadata["complete"], false);
    assert_eq!(metadata["results_omitted"], true);
    assert!(
        metadata["reasons"]
            .as_array()
            .unwrap()
            .contains(&json!("max_results"))
    );
}

#[test]
fn fused_scan_hashes_only_files_with_surviving_paged_hits_once() {
    use crate::ast::AstCaches;
    use crate::parse::paging::ResultPage;
    use crate::parse::types::{QueryBudget, SortBy, TextCost};
    use crate::parse::{format_query_header, parse_single_query};
    use crate::scan::engine::{SCAN_BATCH_SIZE, SOURCE_REV_COMPUTATIONS};
    use crate::scan::fused::{BatchWalkCache, FusedGroupKey, FusedQueryItem, run_fused_text_group};
    use agyrs_core::encoding::RequestedEncoding;
    use agyrs_core::rev::content_rev;

    let workspace = TempWorkspace::new("fused-rev");
    let first = "fn shared_start() {}\r\nfn shared_next() {}\r\n";
    workspace.write_file("a.rs", first);
    for i in 1..SCAN_BATCH_SIZE {
        workspace.write_file(&format!("m{i}.txt"), "shared_decoy\r\n");
    }
    // In the next chunk the text query only probes, and the regex filters out zz.rs.
    workspace.write_file("z.rs", "fn shared_last() {}\r\n");
    workspace.write_file("zz.rs", "// shared_last\r\n");
    let queries = [
        json!({"type":"text", "pattern":"shared_", "glob":"*.rs", "max_results":1}),
        json!({"type":"regex", "pattern":"shared_(start|last)", "exclude_comments":true}),
        json!({"type":"text", "pattern":"shared_", "output_mode":"summary"}),
    ];
    let page_budget = TextCost {
        chars: 8192,
        bytes: 8192,
    };
    let items = queries
        .into_iter()
        .enumerate()
        .map(|(slot_idx, raw)| {
            let raw = raw.as_object().unwrap();
            let mut query = parse_single_query(raw).unwrap();
            ResultPage::prepare(
                &mut query,
                raw.clone(),
                &Default::default(),
                &workspace.root,
                page_budget,
            )
            .unwrap();
            FusedQueryItem {
                slot_idx,
                header: format_query_header(slot_idx, raw),
                query,
                target_meta: workspace.root.metadata().unwrap(),
            }
        })
        .collect();
    let key = FusedGroupKey {
        search_root: workspace.root.clone(),
        explicit_path: false,
        include_ignored: false,
        max_depth: None,
        sort_by: SortBy::Path,
        encoding: RequestedEncoding::Auto,
    };
    // Keep the thread-local count isolated from concurrent tests and other Rayon workers.
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .unwrap();
    let (sections, computations) = pool.install(|| {
        let sections = run_fused_text_group(
            key,
            items,
            &workspace.root,
            &QueryBudget::from_timeout_secs(10),
            &TreeSitterAstAnalyzer,
            &AstCaches::new(),
            &BatchWalkCache::new(),
        );
        (sections, SOURCE_REV_COMPUTATIONS.get())
    });
    assert_eq!(computations, 2, "one revision each for a.rs and z.rs");
    let text = &sections[0].1.content_result.as_ref().unwrap().result;
    let regex = &sections[1].1.content_result.as_ref().unwrap().result;
    assert_eq!(text.omitted_files, ["z.rs", "zz.rs"]);
    assert_eq!(
        text.files[0].source_rev,
        content_rev(&first.replace("\r\n", "\n"))
    );
    assert_eq!(regex.files.len(), 2);
    assert_eq!(regex.files[0].file, "a.rs");
    assert_eq!(regex.files[0].source_rev, text.files[0].source_rev);
    assert_eq!(regex.files[1].file, "z.rs");
    assert_eq!(
        regex.files[1].source_rev,
        content_rev("fn shared_last() {}\n")
    );
}

#[test]
fn indexed_batch_hashes_each_matching_file_once_across_paged_queries() {
    use crate::ast::AstCaches;
    use crate::parse::paging::ResultPage;
    use crate::parse::types::{QueryBudget, TextCost};
    use crate::parse::{format_query_header, parse_single_query};
    use crate::runner::execute_indexed_batch;
    use crate::scan::engine::SOURCE_REV_COMPUTATIONS;
    use agyrs_core::rev::content_rev;

    let workspace = TempWorkspace::new("indexed-rev");
    let first = "fn shared_start() {}\r\nfn shared_next() {}\r\n";
    workspace.write_file("a.rs", first);
    workspace.write_file("z.rs", "fn shared_last() {}\r\n");
    workspace.write_file("zz.rs", "// shared_last\r\n");
    let queries = [
        json!({"type":"text", "pattern":"shared_", "exclude_comments":true, "max_results":1}),
        json!({"type":"regex", "pattern":"shared_(start|last)", "exclude_comments":true}),
        json!({"type":"text", "pattern":"shared_", "output_mode":"summary"}),
    ];
    let page_budget = TextCost {
        chars: 8192,
        bytes: 8192,
    };
    let candidates = queries
        .into_iter()
        .enumerate()
        .map(|(slot_idx, raw)| {
            let raw = raw.as_object().unwrap();
            let mut query = parse_single_query(raw).unwrap();
            ResultPage::prepare(
                &mut query,
                raw.clone(),
                &Default::default(),
                &workspace.root,
                page_budget,
            )
            .unwrap();
            (
                slot_idx,
                format_query_header(slot_idx, raw),
                query,
                workspace.root.clone(),
                workspace.root.metadata().unwrap(),
            )
        })
        .collect();
    let engine = WorkspaceEngine::new_default();
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .unwrap();
    let ((mut sections, fallbacks), computations) = pool.install(|| {
        let out = execute_indexed_batch(
            candidates,
            &workspace.root,
            &QueryBudget::from_timeout_secs(10),
            &TreeSitterAstAnalyzer,
            &AstCaches::new(),
            &engine,
        );
        (out, SOURCE_REV_COMPUTATIONS.get())
    });
    assert!(
        fallbacks.is_empty(),
        "indexed path should serve all queries"
    );
    assert_eq!(computations, 2, "one revision each for a.rs and z.rs");
    sections.sort_by_key(|(idx, _)| *idx);
    let text = &sections[0].1.content_result.as_ref().unwrap().result;
    let regex = &sections[1].1.content_result.as_ref().unwrap().result;
    assert!(text.truncated);
    assert_eq!(text.files.len(), 1);
    assert_eq!(text.files[0].file, "a.rs");
    assert_eq!(
        text.files[0].source_rev,
        content_rev(&first.replace("\r\n", "\n"))
    );
    assert_eq!(regex.files.len(), 2);
    assert_eq!(regex.files[0].file, "a.rs");
    assert_eq!(regex.files[0].source_rev, text.files[0].source_rev);
    assert_eq!(regex.files[1].file, "z.rs");
    assert_eq!(
        regex.files[1].source_rev,
        content_rev("fn shared_last() {}\n")
    );
}

#[tokio::test]
async fn multi_query_cursors_replay_separately_and_reject_stale_sources() {
    let workspace = TempWorkspace::new("multi-page");
    let original = "alpha1 beta1\r\nalpha2 beta2\r\nalpha3 beta3\r\nalpha4 beta4\r\n";
    let path = workspace.write_file("source.txt", original);
    let queries = json!([
        {"type":"text", "pattern":"alpha", "max_results":2},
        {"type":"regex", "pattern":"beta[0-9]", "max_results":2},
        {"type":"text", "pattern":"absent"}
    ]);
    for indexed in [false, true] {
        let result = search(&workspace, json!({"queries":queries}), indexed).await;
        assert!(!result.is_error, "{}", result.text);
        let metadata = result.structured_content.unwrap();
        assert_eq!(metadata["complete"], false);
        assert!(metadata["cursor"].is_null());
        assert_eq!(metadata["queries"][2]["complete"], true, "{metadata}");
        let mut swapped = metadata["queries"][0]["cursor"]["arguments"].clone();
        swapped["expected_rev"] =
            metadata["queries"][1]["cursor"]["arguments"]["expected_rev"].clone();
        let mismatch = search(&workspace, swapped, indexed).await;
        assert!(
            mismatch.is_error && mismatch.text.contains("expected_rev"),
            "{}",
            mismatch.text
        );
        for index in 0..2 {
            let page = &metadata["queries"][index];
            assert_eq!(page["query_index"], index + 1);
            assert_eq!(page["cursor"]["tool"], "batch_search");
            let args = &page["cursor"]["arguments"];
            assert_eq!(args["queries"], json!([queries[index]]));
            assert_eq!(args["result_offset"], 2);
            workspace.write_file("source.txt", &original.replace("\r\n", "\n"));
            WorkspaceEngine::global().invalidate_paths(std::slice::from_ref(&path));
            let last = search(&workspace, args.clone(), indexed).await;
            assert!(
                !last.is_error
                    && last.text.contains("alpha3 beta3")
                    && !last.text.contains("alpha2 beta2"),
                "{}",
                last.text
            );
            assert_eq!(last.structured_content.unwrap()["complete"], true);
            workspace.write_file("source.txt", &format!("{original}changed\n"));
            WorkspaceEngine::global().invalidate_paths(std::slice::from_ref(&path));
            let stale = search(&workspace, args.clone(), indexed).await;
            assert!(
                stale.is_error && stale.text.contains("expected_rev"),
                "{}",
                stale.text
            );
            workspace.write_file("source.txt", original);
            WorkspaceEngine::global().invalidate_paths(std::slice::from_ref(&path));
        }
    }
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
        assert!(
            !second.text.contains("hit2") && second.text.contains("3- hit5"),
            "{}",
            second.text
        );
        let last = search(&workspace, next(second, 4), false).await;
        assert!(
            last.text.contains("3: hit5") && last.text.contains("2- hit4"),
            "{}",
            last.text
        );
        assert_eq!(
            last.structured_content.unwrap(),
            agyrs_core::continuation::Coverage::default().metadata()
        );
    }
}

#[tokio::test]
async fn later_content_pages_report_caps_using_the_replayed_prefix() {
    let workspace = TempWorkspace::new("same-file-pages");
    workspace.write_file("target.txt", &"hit\n".repeat(6));
    let args = json!({"queries":[{"type":"text", "pattern":"hit", "max_results":2}]});
    let first = search(&workspace, args, false).await;
    let middle = search(&workspace, next(first, 2), false).await;
    let metadata = middle.structured_content.as_ref().unwrap();
    assert_eq!(metadata["results_omitted"], true);
    assert_eq!(metadata["reasons"], json!(["max_results"]));
    let last = search(&workspace, next(middle, 4), true).await;
    assert_eq!(last.structured_content.unwrap()["complete"], true);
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
            agyrs_core::continuation::Coverage::default().metadata()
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
async fn incomplete_page_arguments_do_not_echo_the_query() {
    let workspace = TempWorkspace::new("incomplete-page");
    let queries = json!([{"type":"text","pattern":"PRIVATE_PATTERN","path":"PRIVATE_PATH"}]);
    for args in [
        json!({"queries":queries,"result_offset":1}),
        json!({"queries":queries.to_string(),"expected_rev":"0123456789ab"}),
    ] {
        let out = search(&workspace, args, false).await;
        assert!(out.is_error, "{}", out.text);
        assert!(out.text.contains("## Query 1 (queries[0])"), "{}", out.text);
        assert!(out.text.contains("result_offset") && out.text.contains("expected_rev"));
        assert!(!out.text.contains("PRIVATE_"), "{}", out.text);
        if let Some(data) = out.structured_content {
            assert!(!data.to_string().contains("PRIVATE_"), "{data}");
        }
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
    let state = last.structured_content.unwrap();
    assert_eq!(state["complete"], false);
    assert!(state["remaining"].is_null() && state["cursor"].is_null());
    assert_eq!(state["results_omitted"], true);
}

#[tokio::test]
async fn text_output_includes_compact_next_page_cursor_matching_structured_args() {
    let workspace = TempWorkspace::new("text-cursor");
    workspace.write_file(
        "lib.rs",
        "fn load_one() {}\nfn load_two() {}\nfn load_three() {}\n",
    );
    workspace.write_file("many.py", &"test('中文')\n".repeat(120));

    let text_page = search(
        &workspace,
        json!({"queries":[{"type":"text","pattern":"load_","max_results":1}]}),
        false,
    )
    .await;
    assert!(!text_page.is_error, "{}", text_page.text);
    let text_meta = text_page.structured_content.as_ref().unwrap();
    let text_args = &text_meta["cursor"]["arguments"];
    let text_offset = text_args["result_offset"].as_u64().unwrap();
    let text_rev = text_args["expected_rev"].as_str().unwrap();
    let expected_text_hint =
        format!("[next page: result_offset={text_offset}, expected_rev={text_rev}]");
    assert!(
        text_page.text.contains(&expected_text_hint),
        "expected {expected_text_hint} in:\n{}",
        text_page.text
    );
    assert!(
        !text_page.text.contains("remaining="),
        "null remaining should be omitted:\n{}",
        text_page.text
    );

    let symbol_page = search(
        &workspace,
        json!({"queries":[{"type":"symbol","pattern":"load","max_results":1}]}),
        true,
    )
    .await;
    assert!(!symbol_page.is_error, "{}", symbol_page.text);
    let symbol_meta = symbol_page.structured_content.as_ref().unwrap();
    let symbol_args = &symbol_meta["cursor"]["arguments"];
    let symbol_offset = symbol_args["result_offset"].as_u64().unwrap();
    let symbol_rev = symbol_args["expected_rev"].as_str().unwrap();
    let symbol_remaining = symbol_meta["remaining"].as_u64().unwrap();
    let expected_symbol_hint = format!(
        "[next page: result_offset={symbol_offset}, expected_rev={symbol_rev}, remaining={symbol_remaining}]"
    );
    assert!(
        symbol_page.text.contains(&expected_symbol_hint),
        "expected {expected_symbol_hint} in:\n{}",
        symbol_page.text
    );

    let ast_page = search(
        &workspace,
        json!({"queries":[{"type":"ast","language":"py","pattern":"test($V)","max_results":200}],"max_chars":1200}),
        true,
    )
    .await;
    assert!(!ast_page.is_error, "{}", ast_page.text);
    assert!(ast_page.text.chars().count() <= 1200, "{}", ast_page.text);
    let ast_meta = ast_page.structured_content.as_ref().unwrap();
    let ast_args = &ast_meta["cursor"]["arguments"];
    let expected_ast_hint = format!(
        "[next page: result_offset={}, expected_rev={}]",
        ast_args["result_offset"].as_u64().unwrap(),
        ast_args["expected_rev"].as_str().unwrap()
    );
    assert!(
        ast_page.text.contains(&expected_ast_hint),
        "expected {expected_ast_hint} in:\n{}",
        ast_page.text
    );
    let default_wire = ToolRuntimeConfig::default().inline_max_bytes;
    let clamped = agyrs_core::budget::clamp_tool_output_to_wire_bytes(ast_page, default_wire);
    assert!(
        clamped.text.contains(&expected_ast_hint),
        "wire clamp must preserve text cursor:\n{}",
        clamped.text
    );
    assert_eq!(
        clamped.structured_content.as_ref().unwrap()["cursor"]["tool"],
        "batch_search"
    );

    let last = search(
        &workspace,
        json!({"queries":[{"type":"text","pattern":"load_three","max_results":5}]}),
        false,
    )
    .await;
    assert!(!last.is_error, "{}", last.text);
    assert!(
        !last.text.contains("[next page:"),
        "complete page must not emit next-page hint:\n{}",
        last.text
    );
}

#[tokio::test]
async fn spilled_paginated_output_places_text_cursor_before_spill_footer() {
    let workspace = TempWorkspace::new("spill-text-cursor");
    for index in 0..52 {
        workspace.write_file(
            &format!("source_{index:02}.rs"),
            &format!("pub fn page_spill_marker_{index:02}() {{}}\n"),
        );
    }
    let config = ToolRuntimeConfig {
        spill_enabled: true,
        spill_max_chars: 32_000,
        ..ToolRuntimeConfig::default()
    };
    let out = run_batch_search(
        json!({"queries":[{"type":"text","pattern":"page_spill_marker","max_results":40}],"max_chars":500}),
        &workspace.root,
        config,
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    assert!(
        out.text.chars().count() <= 500 && out.text.len() <= config.inline_max_bytes,
        "exceeded budget (chars={}, bytes={}):\n{}",
        out.text.chars().count(),
        out.text.len(),
        out.text
    );
    if spill_env::available() {
        let spill_path = out
            .text
            .find("[full output spilled (")
            .and_then(|start| out.text[start..].split_once("): "))
            .and_then(|(_, rest)| rest.split_once(" — read_slices by line range]"))
            .map(|(raw, _)| std::path::PathBuf::from(raw.trim()));
        struct Cleanup(Option<std::path::PathBuf>);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                fn set_readonly(path: &std::path::Path, readonly: bool) {
                    if let Ok(meta) = std::fs::metadata(path) {
                        let mut perms = meta.permissions();
                        perms.set_readonly(readonly);
                        let _ = std::fs::set_permissions(path, perms);
                    }
                }
                if let Some(path) = self.0.take() {
                    set_readonly(&path, false);
                    let _ = std::fs::remove_file(path);
                }
            }
        }
        let _cleanup = Cleanup(spill_path);
        let original_text = out.text.clone();
        let clamped =
            agyrs_core::budget::clamp_tool_output_to_wire_bytes(out, config.inline_max_bytes);
        assert_eq!(clamped.text, original_text);
        let meta = clamped.structured_content.as_ref().unwrap();
        let next_args = &meta["next_results"]["cursor"]["arguments"];
        let expected_hint = format!(
            "[next page: result_offset={}, expected_rev={}]",
            next_args["result_offset"].as_u64().unwrap(),
            next_args["expected_rev"].as_str().unwrap()
        );
        let hint_pos = clamped
            .text
            .find(&expected_hint)
            .unwrap_or_else(|| panic!("expected {expected_hint} in:\n{}", clamped.text));
        let spill_pos = clamped
            .text
            .find("[full output spilled (")
            .expect("expected spill footer");
        assert!(
            hint_pos < spill_pos,
            "next-page hint must precede spill footer:\n{}",
            clamped.text
        );
        assert!(
            clamped
                .text
                .lines()
                .next_back()
                .is_some_and(|line| line.starts_with("[full output spilled (")),
            "spill footer must remain the final line:\n{}",
            clamped.text
        );
    }
}
