//! Unit tests for the unified `run_analyze` action dispatcher and spill wrapper.

use super::{TempDirGuard, run_git_sync};
use crate::run_analyze;
#[path = "../../../../tests/spill_env.rs"]
mod spill_env;
use agyrs_core::{AstAnalyzer, ToolRuntimeConfig};
use agyrs_outline::TreeSitterAstAnalyzer;
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;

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

fn analyzer() -> Arc<dyn AstAnalyzer> {
    Arc::new(TreeSitterAstAnalyzer)
}

#[tokio::test]
async fn pack_reports_collection_and_render_limits_without_parsing_source() {
    let ws = TempDirGuard::new("analyze-pack-coverage");
    let source = concat!(
        "// ... [truncated: sample]\n// more checks omitted\n",
        "// caller scan incomplete\n// [warning: git diff output truncated]\n",
        "// omitted by budget\n// mode: auto/adaptive\n",
    );
    ws.write("dispatch.rs", source);
    let mut args = json!({"action":"pack_context", "paths":["dispatch.rs"], "line_numbers":false});
    let full = run_analyze(
        args.clone(),
        ws.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    )
    .await;
    assert!(
        !full.is_error && full.text.contains(source.trim()),
        "{}",
        full.text
    );
    assert!(!full.text.contains("[partial]"), "{}", full.text);
    let metadata = full.structured_content.unwrap();
    assert_eq!(metadata["scan_complete"], true);
    assert_eq!(metadata["results_omitted"], false);
    assert_eq!(metadata["complete"], true);

    args["max_chars"] = json!(90);
    let partial = run_analyze(args, ws.path(), ToolRuntimeConfig::default(), analyzer()).await;
    assert!(
        partial.text.contains("[partial]") && partial.text.chars().count() <= 90,
        "{}",
        partial.text
    );
    let metadata = partial.structured_content.unwrap();
    assert_eq!(metadata["scan_complete"], true);
    assert_eq!(metadata["results_omitted"], true);
    assert_eq!(metadata["complete"], false);
}

#[tokio::test]
async fn dependency_graph_reports_cycle_limits_and_skipped_large_sources_cold_and_warm() {
    let ws = TempDirGuard::new("analyze-dependency-limits");
    for i in 0..21 {
        ws.write(&format!("src/a{i}.ts"), &format!("import './b{i}';\n"));
        ws.write(&format!("src/b{i}.ts"), &format!("import './a{i}';\n"));
    }
    let engine = agyrs_core::workspace::WorkspaceEngine::global();
    for index in [None, Some(engine), Some(engine)] {
        let out = run_analyze(
            json!({"action":"dep_graph", "paths":["src"], "detect_cycles":true}),
            ws.path(),
            ToolRuntimeConfig::with_inline_max_bytes(16_384).with_workspace_engine(index),
            analyzer(),
        )
        .await;
        let meta = out.structured_content.unwrap();
        assert_eq!(meta["results_omitted"], true, "{}", out.text);
        assert_eq!(meta["reasons"], json!(["cycle_limit"]));
    }
    ws.write(
        "big.ts",
        &format!("import './src/a0';\n//{}", "x".repeat(2 * 1024 * 1024)),
    );
    engine.invalidate_paths(&[ws.path().join("big.ts")]);
    for dir in ["deps", "both"] {
        for index in [None, Some(engine), Some(engine)] {
            let out = run_analyze(
                json!({"action":"dep_graph", "paths":["big.ts"], "direction":dir}),
                ws.path(),
                ToolRuntimeConfig::default().with_workspace_engine(index),
                analyzer(),
            )
            .await;
            let meta = out.structured_content.unwrap();
            assert_eq!(meta["scan_complete"], false, "{}", out.text);
            assert_eq!(meta["complete"], false);
        }
    }
}

#[tokio::test]
async fn spilled_analysis_collects_once_and_resumes_at_first_unseen_line() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingAnalyzer(AtomicUsize);
    impl AstAnalyzer for CountingAnalyzer {
        fn is_supported_path(&self, _: &std::path::Path) -> bool {
            true
        }

        fn extract_symbols(
            &self,
            path: &std::path::Path,
            _: &[&str],
        ) -> Vec<agyrs_core::OutlineSymbol> {
            self.0.fetch_add(1, Ordering::Relaxed);
            // A second collection would see a different source snapshot.
            std::fs::write(path, "pub fn changed_after_read() {}\n").unwrap();
            Vec::new()
        }
    }

    let ws = TempDirGuard::new("analyze-spill-once");
    let source: String = (0..100)
        .map(|idx| format!("pub fn read_once_{idx}() {{}} // ```\n"))
        .collect();
    ws.write("dispatch.rs", &source);
    let analyzer = Arc::new(CountingAnalyzer(AtomicUsize::new(0)));
    let config = ToolRuntimeConfig {
        inline_max_bytes: 1536,
        spill_enabled: true,
        ..ToolRuntimeConfig::default()
    };
    let mut reads = Vec::new();
    let result = crate::with_pack_reads(
        run_analyze(
            json!({"action":"pack_context", "paths":["dispatch.rs"]}),
            ws.path(),
            config,
            Arc::<CountingAnalyzer>::clone(&analyzer),
        ),
        |_, original, end| {
            assert_eq!(original, source);
            reads.push(end);
        },
    )
    .await;
    assert_eq!(analyzer.0.load(Ordering::Relaxed), 1);
    assert!(
        !result.is_error && result.text.contains("read_once_0"),
        "{}",
        result.text
    );
    if spill_env::available() {
        let path = extract_spill_path(&result.text).expect("spill path");
        let _cleanup = SpillFileGuard(Some(path.clone()));
        let full = std::fs::read_to_string(path).unwrap();
        assert!(full.contains("read_once_99") && !full.contains("changed_after_read"));
        assert!(full.contains("dispatch.rs [full]"));
        assert!(!result.text.contains("dispatch.rs [full]"));
        assert!(result.text.contains("````rust\n"));
        assert!(!agyrs_core::budget::FenceTracker::scan(&result.text).is_open());
        assert!(!agyrs_core::budget::FenceTracker::scan(&full).is_open());
        assert_eq!(reads, [result.text.matches("pub fn read_once_").count()]);
        assert_eq!(
            agyrs_core::budget::clamp_tool_output_to_wire_bytes(
                result.clone(),
                config.inline_max_bytes
            ),
            result
        );
        let meta = result.structured_content.unwrap();
        let start = meta["cursor"]["arguments"]["slices"][0]["start_line"]
            .as_u64()
            .unwrap() as usize;
        let preview = result.text.lines().take(start - 1).collect::<Vec<_>>();
        assert_eq!(preview, full.lines().take(start - 1).collect::<Vec<_>>());
        assert!(start > 1);
        assert!(
            full.lines()
                .nth(start - 1)
                .unwrap()
                .contains(&format!("read_once_{}()", reads[0]))
        );
        assert_eq!(meta["remaining"], full.lines().count() + 1 - start);
    }
}

#[tokio::test]
async fn run_analyze_rejects_invalid_payloads_missing_or_unknown_actions() {
    let ws = TempDirGuard::new("analyze-validation");
    let cfg = ToolRuntimeConfig::default();
    let ast = analyzer();

    let non_obj = run_analyze(json!(["diff_impact"]), ws.path(), cfg, Arc::clone(&ast)).await;
    assert!(non_obj.is_error, "{}", non_obj.text);

    let missing_action = run_analyze(json!({}), ws.path(), cfg, Arc::clone(&ast)).await;
    assert!(missing_action.is_error, "{}", missing_action.text);

    let null_action =
        run_analyze(json!({ "action": null }), ws.path(), cfg, Arc::clone(&ast)).await;
    assert!(null_action.is_error, "{}", null_action.text);

    let non_str_action =
        run_analyze(json!({ "action": 123 }), ws.path(), cfg, Arc::clone(&ast)).await;
    assert!(non_str_action.is_error, "{}", non_str_action.text);

    let unknown_action = run_analyze(
        json!({ "action": "unknown_engine" }),
        ws.path(),
        cfg,
        Arc::clone(&ast),
    )
    .await;
    assert!(
        unknown_action.is_error && unknown_action.text.contains("unknown_engine"),
        "{}",
        unknown_action.text
    );

    let misplaced = run_analyze(
        json!({"action":"task_context", "depth":2, "sinceRev":"rev"}),
        ws.path(),
        cfg,
        Arc::clone(&ast),
    )
    .await;
    for hint in [
        "'depth'",
        "dep_graph",
        "did you mean 'since_rev'",
        "allowed: [",
        "agyrs analyze task_context --help",
    ] {
        assert!(
            misplaced.is_error && misplaced.text.contains(hint),
            "{}",
            misplaced.text
        );
    }
    let retired = run_analyze(json!({ "action": "repo_map" }), ws.path(), cfg, ast).await;
    assert!(
        retired.is_error && retired.text.contains("is retired"),
        "{}",
        retired.text
    );
}

#[tokio::test]
async fn run_analyze_dispatches_all_static_actions() {
    let ws = TempDirGuard::new("analyze-static-actions");
    ws.write(
        "Cargo.toml",
        "[package]\nname = \"analyze-demo\"\nversion = \"0.1.0\"\n",
    );
    ws.write("src/math.rs", "pub fn compute(x: i32) -> i32 { x + 1 }\n");
    ws.write(
        "src/lib.rs",
        "pub mod math;\npub fn entry(v: i32) -> i32 { crate::math::compute(v) }\n",
    );
    ws.write(
        "tests/math_test.rs",
        "#[test]\nfn checks_compute() { assert_eq!(analyze_demo::entry(1), 2); }\n",
    );
    run_git_sync(ws.path(), &["init", "-q"]);
    run_git_sync(ws.path(), &["add", "."]);
    run_git_sync(ws.path(), &["commit", "-q", "-m", "init"]);

    // Dirty change for `diff_impact` and `affected_tests`.
    ws.write(
        "src/math.rs",
        "pub fn compute(x: i32, delta: i32) -> i32 { x + delta }\n",
    );

    let cfg = ToolRuntimeConfig::default();
    let ast = analyzer();

    for invalid in [
        json!({"action":"dep_graph"}),
        json!({"action":"symbol_refs"}),
        json!({"action":"symbol_refs","symbol":"compute","paths":[""]}),
        json!({"action":"diff_impact","base":42}),
        json!({"action":"affected_tests","paths":[""]}),
    ] {
        let error = run_analyze(invalid.clone(), ws.path(), cfg, Arc::clone(&ast)).await;
        assert!(error.is_error, "{}", error.text);
        let example = error.text.split_once("\nExample: ").unwrap().1;
        let retry: serde_json::Value = serde_json::from_str(example).unwrap();
        assert_eq!(retry["action"], invalid["action"]);
        let replay = run_analyze(retry, ws.path(), cfg, Arc::clone(&ast)).await;
        assert!(!replay.is_error, "{example} => {}", replay.text);
    }

    let diff_out = run_analyze(
        json!({ "action": "diff_impact" }),
        ws.path(),
        cfg,
        Arc::clone(&ast),
    )
    .await;
    assert!(!diff_out.is_error, "{}", diff_out.text);
    assert!(diff_out.text.contains("compute"), "{}", diff_out.text);

    let dep_out = run_analyze(
        json!({ "action": "dep_graph", "paths": ["src/lib.rs"] }),
        ws.path(),
        cfg,
        Arc::clone(&ast),
    )
    .await;
    assert!(!dep_out.is_error, "{}", dep_out.text);
    assert!(dep_out.text.contains("src/lib.rs"), "{}", dep_out.text);

    let tests_out = run_analyze(
        json!({ "action": "affected_tests" }),
        ws.path(),
        cfg,
        Arc::clone(&ast),
    )
    .await;
    assert!(!tests_out.is_error, "{}", tests_out.text);
    assert!(tests_out.text.contains("cargo test"), "{}", tests_out.text);

    let refs_out = run_analyze(
        json!({ "action": "symbol_refs", "symbol": "compute" }),
        ws.path(),
        cfg,
        Arc::clone(&ast),
    )
    .await;
    assert!(!refs_out.is_error, "{}", refs_out.text);
    assert!(refs_out.text.starts_with("[static] "));
    assert!(refs_out.text.contains("src/math.rs"), "{}", refs_out.text);

    let pack_out = run_analyze(
        json!({ "action": "pack_context", "paths": ["src/lib.rs"] }),
        ws.path(),
        cfg,
        ast,
    )
    .await;
    assert!(!pack_out.is_error, "{}", pack_out.text);
    assert!(pack_out.text.contains("pub fn entry"), "{}", pack_out.text);
    let overview = run_analyze(json!({"action":"task_context"}), ws.path(), cfg, analyzer()).await;
    assert!(overview.text.contains("src/lib.rs"), "{}", overview.text);
}

#[tokio::test]
async fn task_context_marks_omitted_definitions_before_comparing_revisions() {
    let ws = TempDirGuard::new("analyze-ambiguous-definitions");
    for i in 0..8 {
        ws.write(&format!("src/d{i}.rs"), "pub fn ping() {}\n");
    }
    let mut args = json!({"action":"task_context","symbol":"ping"});
    let first = run_analyze(
        args.clone(),
        ws.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    )
    .await;
    let (revision, _) = first
        .text
        .split_once("[view_rev:")
        .unwrap()
        .1
        .split_once(']')
        .unwrap();
    args["since_rev"] = json!(revision);
    ws.write("src/d8.rs", "pub fn ping() {}\n");
    let more = run_analyze(args, ws.path(), ToolRuntimeConfig::default(), analyzer()).await;
    assert!(
        !more.is_error && more.text.contains("+1 more definition"),
        "{}",
        more.text
    );
    assert!(
        !more.text.contains("Unchanged") && !more.text.contains("view_rev:"),
        "{}",
        more.text
    );
    let meta = more.structured_content.unwrap();
    assert_eq!(meta["complete"], false);
    assert_eq!(meta["scan_complete"], true);
    assert_eq!(meta["results_omitted"], true);
    assert_eq!(meta["reasons"], json!(["definition_limit"]));
}

#[tokio::test]
async fn task_context_separates_evidence_and_returns_changed_sections() {
    let ws = TempDirGuard::new("task-context");
    ws.write(
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    );
    ws.write(
        "src/lib.rs",
        "mod verify;\npub fn commit() { verify::apply_change(); }\n",
    );
    ws.write(
        "src/verify.rs",
        "pub fn apply_change() {\n    if options.rollback_on_verify_fail { restore(); }\n}\n",
    );
    ws.write("src/tests.rs", "#[test]\nfn rollback_on_verify_fail() {}\n");
    ws.write("specs/NON_GOALS.md", "验证失败回滚 requires opt-in.\n");
    ws.write("README.md", "Use rollback_on_verify_fail.\n");
    ws.write(".gitignore", "generated.rs\n");
    ws.write("generated.rs", "pub fn rollback_on_verify_fail() {}\n");
    let mut args = json!({"action":"task_context", "query":"验证失败回滚"});
    let cfg = ToolRuntimeConfig::default();
    let first = run_analyze(args.clone(), ws.path(), cfg, analyzer()).await;
    for expected in [
        "src/verify.rs:2  apply_change",
        "commit -> apply_change",
        "src/tests.rs:2",
        "specs/NON_GOALS.md:1",
        "cargo test",
        "README.md:1",
    ] {
        assert!(first.text.contains(expected), "{}", first.text);
    }
    assert!(!first.text.contains("generated.rs"), "{}", first.text);
    let rev = first
        .text
        .split_once("[view_rev:")
        .unwrap()
        .1
        .split(']')
        .next()
        .unwrap();
    args["since_rev"] = json!(rev);
    let warm = cfg.with_workspace_engine(Some(agyrs_core::workspace::WorkspaceEngine::global()));
    let repeat = run_analyze(args.clone(), ws.path(), warm, analyzer()).await;
    assert!(repeat.text.contains("Unchanged"), "{}", repeat.text);
    assert!(!repeat.text.contains("## Implementation"));
    ws.write("README.md", "Updated rollback_on_verify_fail.\n");
    let delta = run_analyze(args.clone(), ws.path(), warm, analyzer()).await;
    assert!(
        delta.text.contains("Changed sections") && delta.text.contains("Updated"),
        "{}",
        delta.text
    );
    assert!(!delta.text.contains("## Implementation"));
    args["query"] = json!("apply_change");
    let changed_query = run_analyze(args, ws.path(), cfg, analyzer()).await;
    assert!(changed_query.text.contains("## Implementation"));
}

#[tokio::test]
async fn task_context_ranks_actions_and_separates_method_callers_from_tests() {
    let ws = TempDirGuard::new("task-intent");
    ws.write(
        "src/cache.rs",
        "pub fn cache() {}\npub fn cached_result() {}\n",
    );
    ws.write("src/ast_cache.rs", "pub fn invalidate_path() {}\n");
    ws.write("src/lib.rs", "struct Engine;\nimpl Engine {\n    pub fn invalidate_paths(&self) { self.update(); }\n    pub fn committed(&self) { self.update(); }\n    fn update(&self) { self.cache.clear(); }\n}\nfn refresh(engine: Engine) { engine.invalidate_paths(); }\nfn rollback(engine: Engine) { engine.committed(); }\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn rescan() { engine.invalidate_paths(); }\n}\n");
    let cfg = ToolRuntimeConfig::default();
    for query in ["缓存失效", "帮我修复缓存失效的问题", "cache invalidation"] {
        let out = run_analyze(
            json!({"action":"task_context","query":query}),
            ws.path(),
            cfg,
            analyzer(),
        )
        .await;
        for expected in [
            "## Implementation\nsrc/lib.rs:3  invalidate_paths",
            "src/ast_cache.rs:1  invalidate_path",
            "refresh -> invalidate_paths",
            "rollback -> committed",
            "## Test callers\nsrc/lib.rs:12  rescan",
        ] {
            assert!(out.text.contains(expected), "{query}: {}", out.text);
        }
        assert!(!out.text.contains("src/cache.rs:"));
    }
    let broad = run_analyze(
        json!({"action":"task_context","query":"缓存"}),
        ws.path(),
        cfg,
        analyzer(),
    )
    .await;
    assert!(
        broad.text.contains("## Implementation\nsrc/cache.rs:1"),
        "{}",
        broad.text
    );
}

async fn task_query(ws: &TempDirGuard, query: &str) -> String {
    let out = run_analyze(
        json!({"action":"task_context", "query":query}),
        ws.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    )
    .await;
    assert!(
        !out.is_error && out.text.contains("[view_rev:"),
        "{query}: {}",
        out.text
    );
    out.text
}

#[tokio::test]
async fn task_context_ranks_optimization_hints_without_requiring_them_for_cache_reuse() {
    let ws = TempDirGuard::new("task-cache-reuse");
    ws.write("src/cache.rs", "pub fn optimize_cache() {}\n");
    ws.write(
        "src/shared.rs",
        "pub fn reuse_cache() {}\nfn load() { reuse_cache(); }\n",
    );
    ws.write(
        "src/locks.rs",
        "pub fn query_file_locks() {}\npub fn open_file_nonblocking() {}\n",
    );
    for query in [
        "优化缓存复用",
        "请帮我加速缓存重用",
        "缓存复用",
        "缓存复用性能优化",
        "cache reuse",
        "优化 cache reuse",
        "optimize cache reuse",
    ] {
        let text = task_query(&ws, query).await;
        assert!(
            text.contains("## Implementation\nsrc/shared.rs:1  reuse_cache")
                && text.contains("load -> reuse_cache")
                && !text.contains("src/cache.rs:"),
            "{query}: {text}"
        );
    }
    for query in ["优化性能", "性能优化", "optimize performance"] {
        let text = task_query(&ws, query).await;
        assert!(
            text.contains("## Implementation\nsrc/cache.rs:1  optimize_cache"),
            "{query}: {text}"
        );
    }
    let lock_text = task_query(&ws, "file lock").await;
    assert!(
        lock_text.contains("## Implementation\nsrc/locks.rs:1  query_file_locks")
            && !lock_text.contains("open_file_nonblocking"),
        "{lock_text}"
    );
    ws.write("src/speed.rs", "pub fn reuse_cache_fast_path() {}\n");
    for query in ["优化缓存复用", "optimize cache reuse"] {
        let text = task_query(&ws, query).await;
        assert!(
            text.contains("## Implementation\nsrc/speed.rs:1  reuse_cache_fast_path")
                && text.contains("src/shared.rs:1  reuse_cache"),
            "{query}: {text}"
        );
    }
}

#[tokio::test]
async fn task_context_keeps_named_parameters_paths_and_scoped_multifile_actions() {
    let ws = TempDirGuard::new("task-anchors");
    ws.write(
        "src/tools.rs",
        "fn schema() {\n    properties.insert(\"verify_record\", boolean());\n}\n",
    );
    ws.write("src/other.rs", "fn verify_tool_args_record() {}\n");
    ws.write("src/task_context.rs", "pub fn run() {}\n");
    ws.write("src/dispatch.rs", "fn other() { task_context::run(); }\n");
    ws.write("src/workspace/mod.rs", "pub fn invalidate_paths(paths: &[Path]) {\n    update(paths);\n}\nfn update(paths: &[Path]) { cache.clear(); }\n");
    ws.write("src/file_cache.rs", "pub fn invalidate_path() {}\n");
    ws.write(
        "src/watcher.rs",
        "// Invalidating cache for modified paths\n",
    );
    for (query, first) in [
        ("修改工具参数 verify_record", "src/tools.rs:2"),
        ("修复多文件缓存失效", "src/workspace/mod.rs:1"),
        (
            "分析一下 task_context 的中文定位逻辑，为什么长句查询找不到准确的入口",
            "src/task_context.rs:1",
        ),
        (
            "找出 src/task_context.rs 里的主入口",
            "src/task_context.rs:1",
        ),
    ] {
        let text = task_query(&ws, query).await;
        let hit = text
            .split_once("## Implementation\n")
            .unwrap()
            .1
            .lines()
            .next()
            .unwrap();
        assert!(hit.contains(first), "{query}: {text}");
    }
    let weak = task_query(&ws, "task_context 不确定领域 缺少证据").await;
    assert!(weak.contains("[weak match; missing:"), "{weak}");
    assert!(!weak.contains("other -> run"), "{weak}");
}

#[tokio::test]
async fn task_context_prefers_full_coverage_within_and_across_files_before_inference() {
    let ws = TempDirGuard::new("task-coverage");
    ws.write("src/trace.rs", "pub fn trace() {}\n");
    ws.write("src/call_graph.rs", "pub fn call_graph() {}\n");
    ws.write(
        "src/decoy.rs",
        "pub fn call_graph() {\n    // Pending trace support\n}\n",
    );
    ws.write(
        "src/links.rs",
        "fn call_graph() {}\npub fn trace_call_graph() {}\nfn refresh() { trace_call_graph(); }\n",
    );
    for query in ["Trace call graph", "Trace call_graph", "trace call_graph"] {
        let text = task_query(&ws, query).await;
        assert!(
            text.contains("## Implementation\nsrc/links.rs:2  trace_call_graph"),
            "{query}: {text}"
        );
        assert!(
            text.contains("refresh -> trace_call_graph"),
            "{query}: {text}"
        );
    }
}

#[tokio::test]
async fn task_context_finds_checkpoint_sweeps_ahead_of_test_name_lists() {
    let ws = TempDirGuard::new("task-sweep");
    ws.write(
        "src/storage.rs",
        "pub(crate) fn sweep_expired_checkpoints_with_ttl() {}\nfn reopen() { sweep_expired_checkpoints_with_ttl(); }\n",
    );
    ws.write(
        "scripts/check.js",
        "const checks = [\n  { name: 'checkpoint_reopen' },\n  { name: 'quota_eviction_expiry' },\n];\n",
    );
    ws.write(
        "tests/storage.rs",
        "fn live_sessions_survive() { sweep_expired_checkpoints_with_ttl(); }\n",
    );
    for query in [
        "清理过期检查点",
        "检查点过期清理",
        "sweep expired checkpoints",
    ] {
        let text = task_query(&ws, query).await;
        for expected in [
            "## Implementation\nsrc/storage.rs:1  sweep_expired_checkpoints_with_ttl",
            "reopen -> sweep_expired_checkpoints_with_ttl",
            "live_sessions_survive -> sweep_expired_checkpoints_with_ttl",
        ] {
            assert!(text.contains(expected), "{query}: {text}");
        }
        assert!(!text.contains("scripts/check.js"), "{query}: {text}");
    }
}

#[tokio::test]
async fn task_context_matches_chinese_port_wait_with_and_without_a_tool_name() {
    let ws = TempDirGuard::new("task-port-wait");
    ws.write(
        "src/jobs/port_wait.rs",
        "pub fn wait_for_port() {\n    if matches!(port.wait_reason, \"timeout\") { return; }\n}\n",
    );
    ws.write(
        "src/jobs/kill.rs",
        "fn stop() {\n    tokio::time::timeout(deadline, job.wait_finished());\n}\n",
    );
    ws.write("src/jobs/wait.rs", "fn observe() { wait_for_port(); }\n");
    for query in [
        "job_wait 端口等待超时",
        "作业端口等待超时",
        "job_wait port timeout",
    ] {
        let text = task_query(&ws, query).await;
        assert!(
            text.contains("## Implementation\nsrc/jobs/port_wait.rs:")
                && text.contains("observe -> wait_for_port"),
            "{query}: {text}"
        );
        assert!(!text.contains("kill.rs:"), "{query}: {text}");
    }
}

#[tokio::test]
async fn task_context_keeps_the_action_inside_a_branch_alongside_the_parser() {
    let ws = TempDirGuard::new("task-branch");
    ws.write(
        "src/slices/request.rs",
        "fn parse_read_slices() {\n    accept_field(\"dedup\");\n}\n",
    );
    ws.write(
        "src/slices/mod.rs",
        "fn execute() {\n    let file = read_group();\n    if request.dedup { skip_delivered(file); }\n}\n",
    );
    let text = task_query(&ws, "read_slices 去重").await;
    assert!(text.contains("mod.rs:3  execute"), "{text}");
    assert!(text.contains("request.rs:1  parse_read_slices"), "{text}");
}

#[tokio::test]
async fn task_context_matches_port_and_wait_at_identifier_boundaries() {
    let ws = TempDirGuard::new("task-boundaries");
    ws.write(
        "src/report.rs",
        "pub fn report_imports() {}\npub struct DoctorReport {}\n",
    );
    ws.write(
        "src/transport.rs",
        "fn send() { transport.send().await; }\n",
    );
    ws.write("src/task.rs", "pub fn wait_for_port() {}\n");
    ws.write("src/job.ts", "export function startPortWait() {}\n");
    for query in [
        "端口",
        "等待",
        "端口等待",
        "port",
        "wait",
        "port wait",
        "port 等待",
        "端口 wait",
    ] {
        let text = task_query(&ws, query).await;
        for expected in ["wait_for_port", "startPortWait"] {
            assert!(text.contains(expected), "{query}: {text}");
        }
        for noise in ["report.rs:", "transport.rs:"] {
            assert!(!text.contains(noise), "{query}: {text}");
        }
    }
}

#[tokio::test]
async fn task_context_ranks_the_verification_gate_and_its_matching_tests() {
    let ws = TempDirGuard::new("task-verify-gate");
    ws.write(
        "edits/src/format.rs",
        &format!(
            "const TOOL: &str = \"apply_edits\";\nfn verify() {{}}\n{}fn format_rollback_failure() {{}}\n",
            "\n".repeat(30)
        ),
    );
    ws.write(
        "edits/src/inline_verify.rs",
        "fn format_verify_rollback() {
    report_failure();
}
fn run_inline_verify() {
    if failed
        && ctx.rollback_on_verify_fail { restore(); }
}",
    );
    ws.write("edits/src/lib.rs", "fn commit() { run_inline_verify(); }\n");
    ws.write(
        "edits/src/types.rs",
        "struct ApplyEditsRequest {\n    rollback_on_verify_fail: bool,\n}\n",
    );
    ws.write(
        "edits/tests/transactions.rs",
        "fn rollback_on_verify_fail_restores_changes() {\n    run_apply_edits();\n}\n",
    );
    ws.write(
        "tests/edits_and_verify.rs",
        "fn apply_failure_rollback() {}\n",
    );
    ws.write(
        "tests/other.rs",
        "fn apply_edits_verify_failure_rollback() {}\n",
    );
    for query in [
        "apply_edits 验证失败回滚",
        "验证失败回滚",
        "rollback_on_verify_fail",
    ] {
        let text = task_query(&ws, query).await;
        let (_, body) = text.split_once("## Implementation\n").unwrap();
        let first = body.lines().next().unwrap();
        assert!(
            first.contains("inline_verify.rs:6  run_inline_verify"),
            "{query}: {text}"
        );
        assert!(
            text.contains("commit -> run_inline_verify"),
            "{query}: {text}"
        );
        assert!(text.contains("transactions.rs:1"), "{query}: {text}");
        if query.starts_with("apply_edits") {
            assert!(first.contains("[weak match; missing: apply]"), "{text}");
            assert!(!text.contains("format.rs:"), "{text}");
        }
    }
}

#[tokio::test]
async fn task_context_ranks_named_tests_ahead_of_copied_conditions() {
    let ws = TempDirGuard::new("task-named-tests");
    ws.write(
        "edits/src/render/verify.rs",
        "fn verify() {\n    if failed\n        && ctx.rollback_on_verify_fail { restore(); }\n}\n",
    );
    ws.write(
        "analyze/src/tests/fixtures.rs",
        concat!(
            "const SOURCE: &str = \"if failed\n    && ctx.rollback_on_verify_fail { restore(); }\";\n",
            "const QUERY: &str = \"rollback_on_verify_fail false\";\n",
        ),
    );
    ws.write(
        "edits/src/tests/validation.rs",
        "fn invalid_options() {\n    assert!(failed\n        && msg.contains(\"rollback_on_verify_fail\"));\n}\n",
    );
    ws.write(
        "edits/src/tests/transactions.rs",
        concat!(
            "fn rollback_on_verify_failure_is_reported() {}\n",
            "fn rollback_on_verify_fail_restores_changes() {\n",
            "    apply(json!({\"rollback_on_verify_fail\": true}));\n",
            "}\n",
            "fn keep_changes() {\n",
            "    apply(json!({\"rollback_on_verify_fail\": false}));\n",
            "}\n",
        ),
    );
    ws.write(
        "client/tests/options.rs",
        "fn client_rollback_on_verify_fail() { check_receipt(); }\n",
    );

    let text = task_query(&ws, "rollback_on_verify_fail").await;
    let (_, related) = text.split_once("## Related tests\n").unwrap();
    assert!(
        related.starts_with("edits/src/tests/transactions.rs:2 "),
        "{text}"
    );
    assert!(related.contains("client/tests/options.rs:1 "), "{text}");

    let text = task_query(&ws, "rollback_on_verify_fail false").await;
    assert!(
        text.contains("## Related tests\nedits/src/tests/transactions.rs:6 "),
        "{text}"
    );
}

#[tokio::test]
async fn task_context_does_not_join_unrelated_declarations_for_long_queries() {
    let ws = TempDirGuard::new("task-distant-terms");
    ws.write(
        "src/worker.rs",
        "fn delete_job_log() {}\nfn unrelated_file() {}\n",
    );
    let text = task_query(&ws, "删除作业日志文件").await;
    assert!(text.contains("## Implementation\n(no matches)"), "{text}");
}

#[tokio::test]
async fn task_context_scans_past_inner_blocks_without_crossing_declarations() {
    let ws = TempDirGuard::new("task-inner-blocks");
    ws.write(
        "src/port_wait.rs",
        "pub async fn wait_for_port_only() {\n    if cancelled {\n        return;\n    }\n    let timeout = deadline();\n}\n",
    );
    ws.write(
        "src/worker.rs",
        "impl Worker {\n    pub fn delete_job(&self) {\n        if self.disabled {\n            return;\n        }\n        self.clear_log();\n    }\n\n    pub fn unrelated_file(&self) {\n        self.open_file();\n    }\n}\n",
    );

    for query in ["port wait timeout", "端口等待超时"] {
        let text = task_query(&ws, query).await;
        assert!(
            text.contains("## Implementation\nsrc/port_wait.rs:1  wait_for_port_only"),
            "{query}: {text}"
        );
        assert!(!text.contains("[weak match;"), "{query}: {text}");
    }

    let matched = task_query(&ws, "删除作业日志").await;
    assert!(
        matched.contains("## Implementation\nsrc/worker.rs:2  delete_job"),
        "{matched}"
    );
    assert!(!matched.contains("[weak match;"), "{matched}");

    let crossed = task_query(&ws, "删除作业日志文件").await;
    assert!(
        crossed.contains("## Implementation\n(no matches)"),
        "{crossed}"
    );
}

#[tokio::test]
async fn powershell_scoped_callers_include_commands_and_exclude_arguments() {
    let ws = TempDirGuard::new("powershell-scoped-calls");
    ws.write("api.psm1", "function Script:Read-Data { return 1 }\n");
    ws.write("run.ps1", "Import-Module .\\api.psm1\nfunction Start-Task { & READ-data }\nread-data\nWrite-Output read-data\n$read_data = 'Read-Data'\n& $dynamic Read-Data\n");
    ws.write("other.ps1", "function READ-DATA { }\nRead-Data\n");
    ws.write("unrelated.ps1", ". ./other.ps1\nREAD-data\n");
    let engine = agyrs_core::workspace::WorkspaceEngine::global();
    for (action, index) in [
        ("task_context", None),
        ("symbol_refs", Some(engine)),
        ("task_context", Some(engine)),
    ] {
        let result = run_analyze(
            serde_json::json!({"action":action,"symbol":"read-DATA","def_file":"api.psm1"}),
            ws.path(),
            ToolRuntimeConfig::default().with_workspace_engine(index),
            analyzer(),
        )
        .await;
        assert!(result.text.contains("run.ps1:2"), "{}", result.text);
        assert!(result.text.contains("run.ps1:3"), "{}", result.text);
        if action == "task_context" {
            let callers = result.text.split("## Registrations").next().unwrap();
            assert!(!callers.contains("unrelated.ps1"), "{}", result.text);
        }
        for unwanted in ["other.ps1", "run.ps1:4", "run.ps1:5", "run.ps1:6"] {
            assert!(!result.text.contains(unwanted), "{}", result.text);
        }
    }
    let result = run_analyze(
        json!({"action":"task_context","symbol":"start-TASK"}),
        ws.path(),
        ToolRuntimeConfig::default().with_workspace_engine(Some(engine)),
        analyzer(),
    )
    .await;
    assert!(
        result.text.contains("run.ps1:2  Start-Task"),
        "{}",
        result.text
    );
}

#[tokio::test]
async fn task_context_finds_powershell_commands_at_module_scope() {
    let ws = TempDirGuard::new("task-powershell");
    ws.write("sync.ps1", "function Read-CandidateSchema {\n    param([string]$Name)\n    return $Name\n}\n$probe = Read-CandidateSchema -Name 'example'\n$other = 'Read-CandidateSchema'\n# Read-CandidateSchema\n");
    for action in ["task_context", "symbol_refs"] {
        let result = run_analyze(serde_json::json!({"action":action, "symbol":"Read-CandidateSchema", "def_file":"sync.ps1"}), ws.path(), ToolRuntimeConfig::default(), analyzer()).await;
        assert!(result.text.contains("sync.ps1:5"), "{}", result.text);
        assert!(
            !result.text.contains("sync.ps1:6") && !result.text.contains("sync.ps1:7"),
            "{}",
            result.text
        );
    }
}

#[tokio::test]
async fn pinned_free_functions_separate_registration_values_aliases_and_unresolved_uses() {
    let ws = TempDirGuard::new("named-module-binding");
    ws.write(
        "src/lib.rs",
        "mod route;\nmod other;\nmod dispatch;\nmod api;\n",
    );
    ws.write("src/api.rs", "pub use crate::route::run;\n");
    ws.write(
        "src/forward.rs",
        "fn forwarded() { crate::api::run(); }\nfn callback() { spawn(crate::run); }\n",
    );
    ws.write("src/route.rs", "pub async fn run() {}\n");
    ws.write("src/other.rs", "pub fn run() {}\nfn wrong() { run(); }\n");
    ws.write("src/dispatch.rs", "use crate::route::run as start;\nroutes! {\n  Route: \"route\" => crate::route::run,\n}\nfn keep() { let callback = crate::route::run; }\nasync fn enter() { start().await; }\nfn wrong() { crate::other::run(); }\n");
    ws.write(
        "src/local.rs",
        "use crate::other::run;\nfn invalid() { run(); }\n",
    );
    ws.write("src/grouped.rs", "use crate::{other::run as run_a, route::run as run_b};\nfn also_wrong() { run_a(); }\nasync fn chosen() { run_b().await; }\n");
    ws.write("src/unclear.rs", "fn maybe() { run(); }\n");
    ws.write(
        "src/scoped.rs",
        "use crate::route::run;\nfn outer() {\n    { let run = || {}; run(); }\n    run();\n}\n",
    );
    ws.write(
        "src/test.js",
        "wrapper(() => {\n  const run = () => {};\n  run();\n});\n",
    );
    for action in ["task_context", "symbol_refs"] {
        let result = run_analyze(
            json!({"action":action,"symbol":"run","def_file":"src/route.rs"}),
            ws.path(),
            ToolRuntimeConfig::default(),
            analyzer(),
        )
        .await;
        let text = result.text;
        for location in [
            "src/dispatch.rs:3",
            "src/dispatch.rs:5",
            "src/dispatch.rs:6",
            "src/unclear.rs:1",
            "src/grouped.rs:3",
            "src/scoped.rs:4",
            "src/forward.rs:1",
            "src/forward.rs:2",
        ] {
            assert!(text.contains(location), "{text}");
        }
        for unrelated in [
            "src/local.rs:",
            "src/dispatch.rs:7",
            "src/other.rs:",
            "src/grouped.rs:2",
            "src/scoped.rs:3",
            "src/test.js:3",
        ] {
            assert!(!text.contains(unrelated), "{text}");
        }
        if action == "task_context" {
            assert!(
                text.contains("## Registrations\nsrc/dispatch.rs:3"),
                "{text}"
            );
            assert!(
                text.contains("## Function values\nsrc/dispatch.rs:5"),
                "{text}"
            );
            assert!(text.contains("## Unconfirmed\nsrc/unclear.rs:1"), "{text}");
            assert!(text.contains("enter -> run"), "{text}");
        }
    }
}

#[tokio::test]
async fn task_context_matches_calls_per_occurrence_before_capping_sites() {
    let ws = TempDirGuard::new("task-call-sites");
    ws.write("src/lib.rs", "pub fn parse<T>() {}\nfn both() { obj.parse(); parse::<Vec<u8>>(); }\nfn other() { obj.parse::<T>(); }\nstruct A;\nimpl A {\n    fn run() {}\n}\n");
    ws.write(
        "src/calls.rs",
        &format!("{}fn right() {{ A::run(); }}\n", "B::run();\n".repeat(70)),
    );
    ws.write("app.ts", "parse<Map<string, number>>();\n");
    ws.write("app.py", "parse()\n");
    ws.write("app.go", "package app\nfunc work() { parse[[]int]() }\n");
    let cfg = ToolRuntimeConfig::default();
    let calls = run_analyze(
        json!({"action":"task_context","symbol":"parse", "def_file":"src/lib.rs"}),
        ws.path(),
        cfg,
        analyzer(),
    )
    .await;
    for expected in ["both -> parse", "app.ts:1", "app.py:1", "work -> parse"] {
        assert!(calls.text.contains(expected), "{}", calls.text);
    }
    assert!(!calls.text.contains("other -> parse"), "{}", calls.text);
    let methods = run_analyze(
        json!({"action":"task_context","symbol":"A::run"}),
        ws.path(),
        cfg,
        analyzer(),
    )
    .await;
    assert!(methods.text.contains("right -> run"), "{}", methods.text);
    assert!(
        !methods.text.contains("incomplete scan"),
        "{}",
        methods.text
    );
}

#[tokio::test]
async fn task_context_falls_back_only_when_full_matches_are_absent() {
    let ws = TempDirGuard::new("task-weak");
    ws.write("output.rs", "pub fn inline_budget() {}\n");
    ws.write("other.rs", "pub fn inline_only() {}\n");
    for query in ["调整输出预算", "调整 inline budget", "inline budget 未知词"] {
        let out = run_analyze(
            json!({"action":"task_context","query":query}),
            ws.path(),
            ToolRuntimeConfig::default(),
            analyzer(),
        )
        .await;
        assert!(out.text.contains("output.rs:1"), "{}", out.text);
        assert!(!out.text.contains("other.rs:"), "{}", out.text);
        assert_eq!(
            out.text.contains("[weak match; missing: 未知词]"),
            query.ends_with("未知词")
        );
    }
}

#[tokio::test]
async fn task_context_keeps_unknown_chinese_fragments_around_a_local_match() {
    let ws = TempDirGuard::new("task-phrase-gaps");
    ws.write(
        "src/log.rs",
        "fn read_page() {}\nfn other() { read_page(); }\n",
    );
    ws.write(
        "src/unrelated.rs",
        "//! log paging\nfn read_log() {}\nfn page() {}\n",
    );
    for query in ["排查日志翻页漏结果", "排查 log paging 漏结果"] {
        let text = task_query(&ws, query).await;
        assert!(
            text.contains(
                "## Implementation\n[weak match; missing: 排查, 漏结果] src/log.rs:1  read_page"
            ),
            "{query}: {text}"
        );
        assert!(
            !text.contains("unrelated.rs:") && !text.contains("other -> read_page"),
            "{text}"
        );
    }
    ws.write("src/ops.rs", "fn delete_log_page() {}\n");
    for query in [
        "排查日志卡住",
        "排查日志分页超时",
        "排查日志分页 missingword",
        "删除日志翻页漏结果",
        "排查删除日志翻页漏结果",
    ] {
        let text = task_query(&ws, query).await;
        assert!(
            text.contains("## Implementation\n(no matches)"),
            "{query}: {text}"
        );
    }
    ws.write("src/better.rs", "fn 排查_log_page() {}\n");
    let text = task_query(&ws, "排查日志翻页漏结果").await;
    assert!(
        text.contains("[weak match; missing: 漏结果] src/better.rs:1")
            && !text.contains("src/log.rs:"),
        "{text}"
    );
}

#[tokio::test]
async fn task_context_distinguishes_change_intent_from_the_feature_being_changed() {
    let ws = TempDirGuard::new("task-change-intent");
    ws.write(
        "src/output.rs",
        &format!(
            "pub fn redact_output_text() {{}}\n{}fn unrelated() {{ cache.remove(0); }}\n",
            "\n".repeat(30)
        ),
    );
    ws.write("src/other.rs", "pub fn remove_output_file() {}\n");
    ws.write("src/log.rs", "pub fn redact_log() {}\n");
    ws.write("tests/changes.rs", "fn remove_output_redaction() {}\n");
    ws.write("README.md", "删除输出脱敏\n");
    let cfg = ToolRuntimeConfig::default();
    for query in ["删除输出脱敏", "输出脱敏删除", "请删除输出脱敏"] {
        let out = run_analyze(
            json!({"action":"task_context", "query":query}),
            ws.path(),
            cfg,
            analyzer(),
        )
        .await;
        assert!(
            out.text.contains(
                "## Implementation\n[weak match; missing: 删除] src/output.rs:1  redact_output_text"
            ),
            "{query}: {}",
            out.text
        );
        assert!(!out.text.contains("src/other.rs:"), "{query}: {}", out.text);
        assert!(!out.text.contains("src/log.rs:"), "{query}: {}", out.text);
    }
    let mut args = json!({"action":"task_context", "query":"删除输出脱敏"});
    let first = run_analyze(args.clone(), ws.path(), cfg, analyzer()).await;
    for expected in [
        "## Implementation\n[weak match; missing: 删除] src/output.rs:1  redact_output_text",
        "## Related tests\ntests/changes.rs:1",
        "## Docs\nREADME.md:1",
    ] {
        assert!(first.text.contains(expected), "{}", first.text);
    }
    assert!(!first.text.contains("src/other.rs:"), "{}", first.text);
    assert!(!first.text.contains("src/log.rs:"), "{}", first.text);
    let rev = first
        .text
        .split_once("[view_rev:")
        .unwrap()
        .1
        .split(']')
        .next()
        .unwrap();
    args["since_rev"] = json!(rev);
    ws.write("src/change.rs", "pub fn delete_output_redaction() {}\n");
    let delta = run_analyze(args, ws.path(), cfg, analyzer()).await;
    assert!(delta.text.contains("Changed sections"), "{}", delta.text);
    assert!(delta.text.contains("src/change.rs:1"), "{}", delta.text);
    assert!(!delta.text.contains("weak match"), "{}", delta.text);
    assert!(!delta.text.contains("## Docs"), "{}", delta.text);
}

#[tokio::test]
async fn task_context_maps_chinese_technical_terms_and_preserves_unknown_topics() {
    let ws = TempDirGuard::new("task-technical-terms");
    ws.write("src/audit.rs", "pub fn redact_command() {}\n");
    ws.write("src/env.rs", "pub fn scrub_credentials() {}\n");
    ws.write("src/plugin.rs", "pub fn enable_workspace_hooks() {}\n");
    ws.write("src/other.rs", "pub fn remove_file() {}\n");
    ws.write("src/bitmask.rs", "pub fn set_mask() {}\n");
    ws.write("src/requests.rs", "pub fn delete_请求() {}\n");
    for (query, expected) in [
        ("脱敏", "src/audit.rs:1  redact_command"),
        ("审计命令脱敏", "src/audit.rs:1  redact_command"),
        ("环境变量凭据清洗", "src/env.rs:1  scrub_credentials"),
        ("启用工作区钩子", "src/plugin.rs:1  enable_workspace_hooks"),
        (
            "请开启工作区钩子",
            "src/plugin.rs:1  enable_workspace_hooks",
        ),
        ("请去掉请求", "src/requests.rs:1  delete_请求"),
        ("请求删除", "src/requests.rs:1  delete_请求"),
        ("删除蓝莓", "(no matches)"),
        ("蓝莓删除", "(no matches)"),
    ] {
        let out = run_analyze(
            json!({"action":"task_context", "query":query}),
            ws.path(),
            ToolRuntimeConfig::default(),
            analyzer(),
        )
        .await;
        assert!(!out.text.contains("src/bitmask.rs:"), "{}", out.text);
        assert!(
            out.text.contains(&format!("## Implementation\n{expected}")),
            "{query}: {}",
            out.text
        );
    }
    ws.write("src/cache.rs", "pub fn invalidate_cache() {}\n");
    let polite = run_analyze(
        json!({"action":"task_context", "query":"请排查缓存失效"}),
        ws.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    )
    .await;
    assert!(
        polite.text.contains("src/cache.rs:1  invalidate_cache"),
        "{}",
        polite.text
    );
    assert!(
        polite.text.contains("[weak match; missing: 排查]"),
        "{}",
        polite.text
    );
    assert!(!polite.text.contains("请排查"), "{}", polite.text);
}

#[tokio::test]
async fn task_context_keeps_unknown_terms_and_ranks_nearby_evidence() {
    let ws = TempDirGuard::new("task-phrases");
    ws.write("config.rs", "fn config() {}\n");
    ws.write("hooks.rs", "pub fn hook_config() {}\n");
    ws.write("custom.rs", "// 热重载\n// 蓝莓配置\n");
    ws.write("engine.rs", "pub fn rebuild() {\n    cache.index();\n}\n");
    for (query, expected) in [
        ("Please FIX the cache", "engine.rs:"),
        ("帮我修复热重载的问题", "custom.rs:"),
        ("钩子配置", "hooks.rs:"),
        ("蓝莓配置", "custom.rs:"),
        ("cache index rebuild", "engine.rs:1"),
    ] {
        let out = run_analyze(
            json!({"action":"task_context","query":query}),
            ws.path(),
            ToolRuntimeConfig::default(),
            analyzer(),
        )
        .await;
        assert!(out.text.contains(expected), "{query}: {}", out.text);
        assert!(!out.text.contains("config.rs:"), "{query}: {}", out.text);
    }
}

#[tokio::test]
async fn task_context_follows_a_public_crate_alias_to_a_reexport() {
    let ws = TempDirGuard::new("crate-alias");
    ws.write(
        "Cargo.toml",
        "[workspace]\nmembers = ['api', 'lib', 'app', 'other']\n",
    );
    for (dir, name) in [
        ("api", "api"),
        ("lib", "search-lib"),
        ("app", "app"),
        ("other", "other"),
    ] {
        ws.write(
            &format!("{dir}/Cargo.toml"),
            &format!("[package]\nname = '{name}'\nversion = '1.0.0'\n"),
        );
    }
    ws.write(
        "api/src/lib.rs",
        "pub extern crate search_lib as cli;\nextern crate search_lib as hidden;\npub(crate) extern crate search_lib as internal;\nmod nested { pub extern crate search_lib as sub; }\n",
    );
    ws.write(
        "lib/src/lib.rs",
        "mod pattern;\npub use crate::pattern::parse_input;\n",
    );
    ws.write("lib/src/pattern.rs", "pub fn parse_input() {}\n");
    ws.write(
        "other/src/lib.rs",
        "pub mod cli { pub fn parse_input() {} }\n",
    );
    ws.write(
        "app/src/main.rs",
        "fn main() {\n api::cli::parse_input();\n other::cli::parse_input();\n api::hidden::parse_input();\n api::internal::parse_input();\n api::sub::parse_input();\n}\n",
    );
    let out = run_analyze(
        json!({"action":"task_context","symbol":"parse_input","def_file":"lib/src/pattern.rs"}),
        ws.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    )
    .await;
    assert!(
        out.text.contains("app/src/main.rs:2  main -> parse_input"),
        "{}",
        out.text
    );
    assert!(
        !out.text.contains(" L3")
            && !out.text.contains(" L4")
            && !out.text.contains(" L5")
            && !out.text.contains(" L6"),
        "{}",
        out.text
    );
}

#[tokio::test]
async fn task_context_separates_js_builtin_calls_and_test_helpers() {
    let ws = TempDirGuard::new("js-receivers");
    ws.write(
        "lib/response.js",
        "export function stringify(x) {\n  return JSON.stringify(x)\n}\nJSON?.stringify(1)\nstringify(2)\nJSON.stringify(3); stringify(4)\n",
    );
    ws.write("lib/other.js", "JSON . stringify(5)\n");
    ws.write(
        "lib/user.js",
        "import * as JSON from './response.js'\nJSON.stringify(6)\n",
    );
    ws.write("test/helper.js", "stringify(7)\n");
    ws.write(
        "lib/local.js",
        "function f(JSON) { return JSON.stringify(1) }\nfunction g() {\n  const JSON = { stringify }\n  return JSON.stringify(2)\n}\nfunction h() { return JSON.stringify(3) }\n",
    );
    let out = run_analyze(
        json!({"action":"task_context","symbol":"stringify","def_file":"lib/response.js"}),
        ws.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    )
    .await;
    let calls = out
        .text
        .split("## Possible callers")
        .nth(1)
        .unwrap()
        .split("## Registrations")
        .next()
        .unwrap();
    for expected in [
        "lib/response.js:5 ",
        "lib/response.js:6 ",
        "lib/user.js:2 ",
        "lib/local.js:1 ",
        "lib/local.js:4 ",
    ] {
        assert!(calls.contains(expected), "{}", out.text);
    }
    for excluded in [
        "lib/response.js:2 ",
        "lib/response.js:4 ",
        "lib/other.js",
        "lib/local.js:6 ",
        "test/",
    ] {
        assert!(!calls.contains(excluded), "{}", out.text);
    }
    assert!(
        out.text.contains("## Test callers\ntest/helper.js:1 "),
        "{}",
        out.text
    );
}

#[tokio::test]
async fn task_context_distinguishes_recursion_from_a_shadowed_fallback() {
    let ws = TempDirGuard::new("shadowed-fallback");
    ws.write(
        "tools.js",
        r#"function stringify(obj, fallback) {
  try {
    return JSON.stringify(obj)
  } catch (err) {
    const stringify = fallback || this.safe
    return stringify(obj)
  }
}
function normal(obj) { return stringify(obj) }
function nested(obj) {
  { let stringify = custom; stringify(obj) }
  return stringify(obj)
}
"#,
    );
    let out = run_analyze(
        json!({"action":"task_context","symbol":"stringify","def_file":"tools.js"}),
        ws.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    )
    .await;
    assert!(
        out.text.contains("tools.js:9  normal -> stringify"),
        "{}",
        out.text
    );
    assert!(
        out.text.contains("tools.js:12  nested -> stringify"),
        "{}",
        out.text
    );
    assert!(!out.text.contains("stringify -> stringify"), "{}", out.text);
}

#[test]
fn task_context_js_shadowing_respects_switch_loop_and_method_boundaries() {
    let source = r#"function stringify(x) { return x }
function run(xs, m) {
  switch (m) { case 1: const stringify = g; return stringify(1) }
  for (stringify of xs) { stringify(2) }
  for (let stringify of xs) { stringify(3) }
  for (var JSON of xs) {}
  return stringify(JSON.stringify(4))
}
class C {
  [stringify(5)](stringify) { return stringify(6) }
  [stringify(7)]() { var stringify = g; return stringify(8) }
}
JSON.stringify(9)
"#;
    let expected = source
        .lines()
        .enumerate()
        .filter(|(index, _)| matches!(index + 1, 3 | 5 | 10 | 11 | 13))
        .map(|(index, line)| (index + 1, line.rfind("stringify").unwrap()))
        .collect::<Vec<_>>();
    for file in ["probe.js", "probe.ts", "probe.tsx"] {
        assert_eq!(
            analyzer().js_module_call_exclusions(file.as_ref(), source),
            expected,
            "{file}"
        );
    }
}

#[tokio::test]
async fn task_context_distinguishes_global_json_from_scoped_receivers() {
    let ws = TempDirGuard::new("scoped-json");
    ws.write("lib/api.js", "export function stringify(x) { return x }\n");
    ws.write(
        "lib/calls.js",
        r#"log(JSON)
class C {
  #JSON;
  a(JSON) { return JSON.stringify(1) }
  b() { return JSON.stringify(2) }
  c() { return this.#JSON.stringify(3) }
}
function f({ codec: JSON }) { return JSON.stringify(4) }
function g() { const [JSON] = list; return JSON.stringify(5) }
JSON
  .stringify(6)
function twice() { stringify(7); stringify(8) }
"#,
    );
    let out = run_analyze(
        json!({"action":"task_context","symbol":"stringify","def_file":"lib/api.js"}),
        ws.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    )
    .await;
    let calls = out
        .text
        .split("## Possible callers")
        .nth(1)
        .unwrap()
        .split("## Registrations")
        .next()
        .unwrap();
    for line in [4, 6, 8, 9, 12] {
        assert!(
            calls.contains(&format!("lib/calls.js:{line} ")),
            "{}",
            out.text
        );
    }
    assert!(
        !calls.contains("other caller") && !calls.contains(" L12"),
        "{}",
        out.text
    );
}

#[tokio::test]
async fn task_context_preserves_caller_clues_and_reports_omissions() {
    let ws = TempDirGuard::new("caller-clues");
    ws.write("src/core.js", "export function advanceCursor() {}\n");
    ws.write(
        "src/reader.js",
        "import { advanceCursor as advance } from './core.js'\nfunction read() {\n  advance()\n  advance()\n}\nadvance()\n",
    );
    ws.write(
        "src/other.js",
        "function a() { advanceCursor() }\nfunction b() { advanceCursor() }\nfunction c() { advanceCursor() }\nfunction d() { advanceCursor() }\nfunction e() { advanceCursor() }\n",
    );
    ws.write(
        "test/reader.js",
        "import { advanceCursor as next } from '../src/core.js'\nfunction check() {\n  next(1)\n  next(2)\n}\n",
    );
    let mut args =
        json!({"action":"task_context","symbol":"advanceCursor","def_file":"src/core.js"});
    let out = run_analyze(
        args.clone(),
        ws.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    )
    .await;
    for expected in [
        "src/reader.js:3  read -> advanceCursor [import hint] L4  advance()",
        "[L1 ./core.js advanceCursor as advance]",
        "[L1 ../src/core.js advanceCursor as next] [test path]",
        "## Test callers\ntest/reader.js:3  check -> advanceCursor [import hint] L4  next(1)",
        "a -> advanceCursor [other candidate]",
        "<module> -> advanceCursor [import hint]  advance()",
        "+2 other callers (more refs: analyze action=symbol_refs)",
    ] {
        assert!(out.text.contains(expected), "{}", out.text);
    }
    args["max_chars"] = json!(512);
    let small = run_analyze(args, ws.path(), ToolRuntimeConfig::default(), analyzer()).await;
    for expected in [
        "read -> advanceCursor L4 [import?]",
        "a -> advanceCursor [weak]",
        "c -> advanceCursor",
        "+2 other callers (more refs: analyze action=symbol_refs)",
        "[partial]",
    ] {
        assert!(small.text.contains(expected), "{}", small.text);
    }
    assert!(small.text.chars().count() <= 512);
    assert!(!small.text.contains("[L1 "), "{}", small.text);
}

#[tokio::test]
async fn task_context_shows_require_aliases_only_for_unambiguous_receivers() {
    let ws = TempDirGuard::new("require-clues");
    ws.write(
        "lib.js",
        "exports.compute = compute\nfunction compute() {}\n",
    );
    ws.write("client.js", "const run = require('./lib').compute\nrun()\n");
    ws.write(
        "test/client.js",
        "const api = require('../lib')\napi.compute()\n",
    );
    ws.write(
        "other.js",
        "const api = require('./lib')\nobj.api.compute()\n",
    );
    let out = run_analyze(
        json!({"action":"task_context","symbol":"compute","def_file":"lib.js"}),
        ws.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    )
    .await;
    for expected in [
        "client.js:2 ",
        "run() [L1 run=require('./lib').compute]",
        "api.compute() [L1 api=require('../lib')] [test path]",
    ] {
        assert!(out.text.contains(expected), "{}", out.text);
    }
    assert!(
        !out.text.contains("[L1 api=require('./lib')]"),
        "{}",
        out.text
    );
}

#[tokio::test]
async fn task_context_keeps_local_calls_ahead_of_weak_directory_imports() {
    let ws = TempDirGuard::new("weak-directory-clues");
    ws.write(
        "index.js",
        "exports.compute = compute\nfunction compute() {}\nfunction local() { compute() }\n",
    );
    for i in 0..5 {
        ws.write(
            &format!("client{i}/use.js"),
            "const api = require('..')\nconst unrelated = require('../index')\napi.compute()\n",
        );
    }
    let out = run_analyze(
        json!({"action":"task_context","symbol":"compute","def_file":"index.js"}),
        ws.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    )
    .await;
    assert!(
        out.text
            .contains("index.js:3  local -> compute [same file]"),
        "{}",
        out.text
    );
    assert!(
        out.text
            .contains("[other candidate]  api.compute() [L1 api=require('..') ?]"),
        "{}",
        out.text
    );
    assert!(out.text.contains("+1 other caller"), "{}", out.text);
}

#[tokio::test]
async fn task_context_resolves_unique_require_members_with_or_without_clues() {
    let ws = TempDirGuard::new("require-members");
    ws.write(
        "lib.js",
        "exports.compute = compute\nfunction compute() {}\n",
    );
    ws.write("client.js", "const run = require('./lib').compute\nrun()\n");
    ws.write(
        "ambiguous.js",
        "const run = require('./lib').compute\n{\n  const run = require('other').compute // shadow\n  run()\n}\n",
    );
    ws.write(
        "mixed.js",
        "import { compute as run } from './lib'\n{\n  const run = require('other').compute\n  run()\n}\n",
    );
    for args in [
        json!({"action":"task_context","query":"compute"}),
        json!({"action":"task_context","symbol":"compute","def_file":"lib.js"}),
    ] {
        let out = run_analyze(args, ws.path(), ToolRuntimeConfig::default(), analyzer()).await;
        assert!(
            out.text.contains("client.js:2  <module> -> compute"),
            "{}",
            out.text
        );
        assert!(!out.text.contains("ambiguous.js:4 "), "{}", out.text);
        assert!(!out.text.contains("mixed.js:4 "), "{}", out.text);
    }
}

#[tokio::test]
async fn task_context_checks_the_require_binding_when_both_modules_are_imported() {
    let ws = TempDirGuard::new("require-targets");
    for file in ["lib.js", "other.js"] {
        ws.write(file, "exports.compute = compute\nfunction compute() {}\n");
    }
    for (client, declaration, call) in [
        ("client.js", "run = require('./other').compute", "run()"),
        (
            "named.js",
            "compute = require('./other').compute",
            "compute()",
        ),
        ("ns.js", "api = require('./other')", "api.compute()"),
    ] {
        ws.write(
            client,
            &format!("const {declaration}\nconst unrelated = require('./lib')\n{call}\n"),
        );
    }
    for file in ["lib.js", "other.js"] {
        let out = run_analyze(
            json!({"action":"task_context","symbol":"compute","def_file":file}),
            ws.path(),
            ToolRuntimeConfig::default(),
            analyzer(),
        )
        .await;
        for site in ["client.js:3 ", "named.js:3 ", "ns.js:3 "] {
            assert_eq!(out.text.contains(site), file == "other.js", "{}", out.text);
        }
    }
}

#[tokio::test]
async fn task_context_checks_the_python_alias_when_both_modules_are_imported() {
    let ws = TempDirGuard::new("python-targets");
    for file in ["lib.py", "other.py"] {
        ws.write(file, "def compute(): pass\n");
    }
    ws.write(
        "client.py",
        "from other import compute as run\nimport lib\nrun()\n",
    );
    ws.write(
        "named.py",
        "from other import compute\nimport lib\ncompute()\n",
    );
    ws.write("module.py", "import other\nimport lib\nother.compute()\n");
    for file in ["lib.py", "other.py"] {
        let out = run_analyze(
            json!({"action":"task_context","symbol":"compute","def_file":file}),
            ws.path(),
            ToolRuntimeConfig::default(),
            analyzer(),
        )
        .await;
        for site in ["client.py:3 ", "named.py:3 ", "module.py:3 "] {
            assert_eq!(out.text.contains(site), file == "other.py", "{}", out.text);
        }
    }
}

#[tokio::test]
async fn task_context_keeps_calls_through_possible_forwarders() {
    let ws = TempDirGuard::new("forwarder-calls");
    ws.write("lib.js", "export function compute() {}\n");
    ws.write("facade.js", "export { compute } from './lib'\n");
    ws.write(
        "client.js",
        "import { compute } from './facade'\ncompute()\n",
    );
    ws.write("index.js", "exports.compute = require('./lib').compute\n");
    ws.write(
        "consumer.js",
        "const api = require('./index')\napi.compute()\n",
    );
    let out = run_analyze(
        json!({"action":"task_context","symbol":"compute","def_file":"lib.js"}),
        ws.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    )
    .await;
    for site in ["client.js:2 ", "consumer.js:2 "] {
        assert!(out.text.contains(site), "{}", out.text);
    }
}

#[tokio::test]
async fn task_context_export_from_does_not_shadow_local_calls() {
    let ws = TempDirGuard::new("export-from");
    ws.write("other.js", "export function other() {}\n");
    ws.write("lib.js", "export { other as compute } from './other'\nfunction compute() {}\nfunction f() { compute() }\n");
    let out = run_analyze(
        json!({"action":"task_context","symbol":"compute","def_file":"lib.js"}),
        ws.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    )
    .await;
    assert!(
        out.text.contains("lib.js:3  f -> compute [same file]"),
        "{}",
        out.text
    );
}

#[tokio::test]
async fn task_context_distinguishes_local_delegation_and_same_line_values() {
    let ws = TempDirGuard::new("delegate-value");
    ws.write("other.js", "export function compute() {}\n");
    ws.write(
        "lib.js",
        "import { compute as base } from './other'\nexport function compute() {}\nfunction f() { base() }\n",
    );
    ws.write(
        "client.js",
        "import { compute as run } from './other'\nimport { compute as real } from './lib'\nrun(real)\n",
    );
    for file in ["lib.js", "other.js"] {
        let out = run_analyze(
            json!({"action":"task_context","symbol":"compute","def_file":file}),
            ws.path(),
            ToolRuntimeConfig::default(),
            analyzer(),
        )
        .await;
        assert_eq!(
            out.text.contains("lib.js:3  f -> compute"),
            file == "other.js",
            "{}",
            out.text
        );
        assert_eq!(
            out.text.contains("client.js:3  <module> -> compute"),
            file == "other.js",
            "{}",
            out.text
        );
        assert_eq!(
            out.text
                .contains("## Function values\nclient.js:3  run(real)"),
            file == "lib.js",
            "{}",
            out.text
        );
    }
}

#[tokio::test]
async fn task_context_keeps_python_aliases_from_distinct_importers() {
    let ws = TempDirGuard::new("python-import-clues");
    ws.write("pkg/__init__.py", "");
    ws.write("pkg/utils.py", "def compute(value):\n    return value\n");
    ws.write(
        "pkg/a.py",
        "from .utils import compute\n\
         def a(): return compute(1)\n\
         def b(): return compute(2)\n\
         def c(): return compute(3)\n\
         def d(): return compute(4)\n\
         def e(): return compute(5)\n",
    );
    ws.write(
        "pkg/z.py",
        "from .utils import compute as run\ndef use(): return run(6)\n",
    );
    let out = run_analyze(
        json!({"action":"task_context","symbol":"compute","def_file":"pkg/utils.py"}),
        ws.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    )
    .await;
    assert!(out.text.contains("pkg/z.py:2 "), "{}", out.text);
    assert!(
        out.text.contains("run(6) [L1 .utils.compute as run]"),
        "{}",
        out.text
    );
    assert!(out.text.contains("more refs:"), "{}", out.text);
}

#[tokio::test]
async fn task_context_distinguishes_module_aliases_in_one_caller() {
    let ws = TempDirGuard::new("module-clues");
    ws.write("src/lib.rs", "mod fast;\nmod slow;\nuse crate::fast as selected;\nuse crate::slow as backup;\nfn run() {\n    backup::compute();\n    selected::compute();\n}\n");
    ws.write("src/slow.rs", "pub fn compute() {}\n");
    ws.write("src/fast.rs", "pub fn compute() {}\n#[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    fn check() { compute(); }\n    fn unknown() { super::compute(); }\n}\n");
    let out = run_analyze(
        json!({"action":"task_context","symbol":"compute","def_file":"src/fast.rs"}),
        ws.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    )
    .await;
    for expected in [
        "src/lib.rs:7 ",
        "selected::compute(); [L3 crate::fast as selected]",
        "## Test callers\nsrc/fast.rs:6 ",
        "## Unconfirmed\nsrc/fast.rs:7 ",
        "[inline test L",
    ] {
        assert!(out.text.contains(expected), "{}", out.text);
    }
    assert!(!out.text.contains("as backup]"), "{}", out.text);
}

#[tokio::test]
async fn task_context_keeps_other_callers_when_one_has_many_lines() {
    let ws = TempDirGuard::new("many-call-lines");
    let calls = "  advanceCursor()\n".repeat(55);
    let mut source = format!("export function advanceCursor() {{}}\nfunction a() {{\n{calls}}}\n");
    for name in ["b", "c", "d", "e", "f"] {
        source.push_str(&format!("function {name}() {{ advanceCursor() }}\n"));
    }
    ws.write("processing_pipeline.js", &source);
    let out = run_analyze(
        json!({"action":"task_context","symbol":"advanceCursor","max_chars":512}),
        ws.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    )
    .await;
    for expected in [
        "a -> advanceCursor +54 lines [local]",
        "e -> advanceCursor",
        "+1 other caller (more refs: analyze action=symbol_refs)",
    ] {
        assert!(out.text.contains(expected), "{}", out.text);
    }
    assert!(out.text.chars().count() <= 512);

    // Long caller names can push the last rows past the truncation boundary.
    ws.write(
        "processing_pipeline.js",
        &source.replace("\nfunction ", "\nfunction processLongerCaller_"),
    );
    let truncated = run_analyze(
        json!({"action":"task_context","symbol":"advanceCursor","max_chars":512}),
        ws.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    )
    .await;
    for expected in ["+54 lines [local]", "action=symbol_refs", "[truncated:"] {
        assert!(truncated.text.contains(expected), "{}", truncated.text);
    }
    assert!(truncated.text.chars().count() <= 512);
}

#[tokio::test]
async fn task_context_folded_lines_offer_continuation_without_omitted_callers() {
    let ws = TempDirGuard::new("folded-lines");
    let calls = "  advanceCursor()\n".repeat(48);
    ws.write(
        "src/core.js",
        &format!("export function advanceCursor() {{}}\nfunction read() {{\n{calls}}}\n"),
    );
    // At 600 the compact report fits, but its line count still hides locations.
    for limit in [512, 600] {
        let out = run_analyze(
            json!({"action":"task_context","symbol":"advanceCursor","max_chars":limit}),
            ws.path(),
            ToolRuntimeConfig::default(),
            analyzer(),
        )
        .await;
        assert!(
            out.text.contains("read -> advanceCursor +47 lines [local]"),
            "{}",
            out.text
        );
        assert!(out.text.contains("action=symbol_refs"), "{}", out.text);
        assert!(!out.text.contains("other caller"), "{}", out.text);
        assert!(out.text.chars().count() <= limit);
        assert!(!out.text.contains("view_rev"), "{}", out.text);
        let metadata = out.structured_content.unwrap();
        assert_eq!(metadata["scan_complete"], true);
        assert_eq!(metadata["results_omitted"], true);
    }
}

#[tokio::test]
async fn task_context_preserves_test_location_with_many_multibyte_callers() {
    let ws = TempDirGuard::new("multiple-callers");
    ws.write("src/core.js", "export function advanceCursor() {}\n");
    for name in ["alpha", "bravo", "charlie", "delta", "echo"] {
        ws.write(
            &format!("src/处理流程/{name}.js"),
            &format!("function processLongerCaller_{name}() {{ advanceCursor() }}\n"),
        );
    }
    ws.write("test/读取.js", "function check() { advanceCursor() }\n");
    let args = json!({"action":"task_context","symbol":"advanceCursor","max_chars":512});
    let cfg = ToolRuntimeConfig {
        inline_max_bytes: 512,
        ..ToolRuntimeConfig::default()
    };
    let out = run_analyze(args, ws.path(), cfg, analyzer()).await;
    for expected in [
        "src/core.js:1",
        "src/处理流程/alpha.js:1",
        "## Test callers\ntest/读取.js:1",
    ] {
        assert!(out.text.contains(expected), "{}", out.text);
    }
    assert!(out.text.len() <= 512);
    assert_eq!(out.structured_content.unwrap()["results_omitted"], true);
}

#[tokio::test]
async fn task_context_capped_callers_cannot_return_an_unchanged_view() {
    let ws = TempDirGuard::new("capped-view");
    let mut source = "export function advanceCursor() {}\n".to_owned();
    for name in ["a", "b", "c", "d", "e"] {
        source.push_str(&format!("function {name}() {{ advanceCursor() }}\n"));
    }
    ws.write("core.js", &source);
    let mut args = json!({"action":"task_context","symbol":"advanceCursor"});
    let cfg = ToolRuntimeConfig::default();
    let full = run_analyze(args.clone(), ws.path(), cfg, analyzer()).await;
    let rev = full
        .text
        .split_once("[view_rev:")
        .unwrap()
        .1
        .split(']')
        .next()
        .unwrap();
    args["since_rev"] = json!(rev);
    for gap in ["", "\n"] {
        ws.write(
            "core.js",
            &format!("{source}{gap}function f() {{ advanceCursor() }}\n"),
        );
        let out = run_analyze(args.clone(), ws.path(), cfg, analyzer()).await;
        assert!(!out.text.contains("view_rev") && !out.text.contains("Unchanged"));
        assert!(out.text.contains("+1 other caller"), "{}", out.text);
        let meta = out.structured_content.unwrap();
        assert_eq!(meta["results_omitted"], true);
        assert_eq!(meta["scan_complete"], true);
        assert!(
            meta["reasons"]
                .as_array()
                .unwrap()
                .contains(&json!("caller_limit"))
        );
    }
}

#[tokio::test]
async fn task_context_small_report_keeps_test_evidence_after_a_long_definition() {
    let ws = TempDirGuard::new("compact-test-callers");
    let path = format!("src/{}/core.js", "nested/".repeat(20));
    ws.write(&path, "export function advanceCursor() {}\n");
    ws.write(
        "src/run.js",
        "function start() { advanceCursor() }\nexports.step = advanceCursor\n",
    );
    ws.write(
        "test/run.js",
        "function check() {\n  advanceCursor()\n  advanceCursor()\n  advanceCursor()\n}\n",
    );
    let out = run_analyze(
        json!({"action":"task_context","symbol":"advanceCursor","max_chars":512}),
        ws.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    )
    .await;
    for expected in [
        "[partial]",
        "src/run.js:1",
        "## Test callers\ntest/run.js:2",
        "+2 lines [weak]",
        "action=symbol_refs",
    ] {
        assert!(out.text.contains(expected), "{}", out.text);
    }
    assert!(out.text.chars().count() <= 512);
    assert!(!out.text.contains("view_rev"));
}

#[tokio::test]
async fn task_context_previews_a_unique_target_without_git() {
    let ws = TempDirGuard::new("task-pre-edit");
    ws.write("Cargo.toml", "[package]\nname='preview'\nversion='0.1.0'\n");
    ws.write(
        "src/lib.rs",
        "pub fn compute() {}\nfn work() { compute(); }\n",
    );
    ws.write("src/other.rs", "pub fn compute() {}\n");
    ws.write("tests/check.rs", "fn check() { compute(); }\n");
    let cfg = ToolRuntimeConfig::default();
    let mut args = json!({"action":"task_context","symbol":"compute"});
    let ambiguous = run_analyze(args.clone(), ws.path(), cfg, analyzer()).await;
    assert!(
        ambiguous.text.contains("Ambiguous target") && !ambiguous.text.contains("Possible callers"),
        "{}",
        ambiguous.text
    );
    args["def_file"] = json!("src/lib.rs");
    let out = run_analyze(args, ws.path(), cfg, analyzer()).await;
    for expected in [
        "work -> compute [same file]",
        "check -> compute",
        "cargo test",
    ] {
        assert!(out.text.contains(expected), "{}", out.text);
    }
    for invalid in [
        json!({"symbol":"compute","query":"foo"}),
        json!({"def_file":"src/lib.rs"}),
        json!({"symbol":"compute","def_file":"missing.rs"}),
    ] {
        let mut args = invalid;
        args["action"] = json!("task_context");
        assert!(run_analyze(args, ws.path(), cfg, analyzer()).await.is_error);
    }
}

#[tokio::test]
async fn task_context_map_uses_package_metadata_and_local_production_dependencies() {
    let ws = TempDirGuard::new("task-modules");
    ws.write("crates/runner/Cargo.toml", "[package]\nname = 'runner'\ndescription = 'Runs jobs' # role\n[dependencies]\ncore.workspace = true\nexternal = '1'\n[dev-dependencies]\nmock.workspace = true\n");
    ws.write("crates/runner/src/lib.rs", "pub mod jobs;\n");
    ws.write("crates/runner/src/jobs.rs", "pub fn run() {}\n");
    ws.write("crates/runner/src/jobs_tests.rs", "fn run_test() {}\n");
    ws.write("crates/core/Cargo.toml", "[package]\nname='core'\n");
    ws.write(
        "crates/core/src/lib.rs",
        "//! Shared types\n#[test]\nfn inline() {}\n",
    );
    ws.write("crates/mock/Cargo.toml", "[package]\nname='mock'\n");
    ws.write(
        "crates/client/Cargo.toml",
        "[package]\nname='client'\n[dependencies]\ncore.path='../core'\nrunner.version='1'\n",
    );
    ws.write("crates/client/src/main.rs", "fn main() {}\n");
    ws.write("scripts/main.py", "\"\"\"Module description.\"\"\"\n");
    ws.write(
        "packages/web/package.json",
        r#"{"name":"web","description":"Web client","dependencies":{"ui":"*","core":"*"}}"#,
    );
    ws.write("packages/ui/package.json", r#"{"name":"ui"}"#);
    ws.write("packages/web/index.ts", "export function main() {}\n");
    let out = run_analyze(
        json!({"action":"task_context"}),
        ws.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    )
    .await;
    for expected in [
        "crates/runner (2)  crates/runner/src/lib.rs  Runs jobs  deps: core  test files (1): crates/runner/src/jobs_tests.rs",
        "Shared types  inline tests: crates/core/src/lib.rs",
        "Web client  deps: ui",
        "deps: core, runner",
        "scripts/main.py  Module description.",
    ] {
        assert!(out.text.contains(expected), "{}", out.text);
    }
    assert!(!out.text.contains("\"\"\""), "{}", out.text);
}

#[tokio::test]
async fn task_context_handles_limits_and_ambiguous_references() {
    let ws = TempDirGuard::new("task-limits");
    ws.write("src/log.rs", "pub fn log_page() {}\nfn wrapped() { log_page(); }\nfn unrelated() { let callback = log_page; }\n");
    let cfg = ToolRuntimeConfig::default();
    let mut args = json!({"action":"task_context", "query":"日志分页"});
    let result = run_analyze(args.clone(), ws.path(), cfg, analyzer()).await;
    assert!(
        result.text.contains("wrapped -> log_page"),
        "{}",
        result.text
    );
    assert!(!result.text.contains("unrelated -> log_page"));
    ws.write("src/help.rs", "const HELP: &str = \"log paging\";\n");
    ws.write("src/log.rs", "pub fn log_page() {}\n#[cfg(test)]\nmod tests {\n    fn log_paging_works() { log_page(); }\n}\n");
    let english = run_analyze(
        json!({"action":"task_context", "query":"log paging"}),
        ws.path(),
        cfg,
        analyzer(),
    )
    .await;
    assert!(
        english.text.contains("## Implementation\nsrc/log.rs:1"),
        "{}",
        english.text
    );
    assert!(
        english.text.contains("## Related tests\nsrc/log.rs:4"),
        "{}",
        english.text
    );
    args["max_chars"] = json!(90);
    let small = run_analyze(args, ws.path(), cfg, analyzer()).await;
    assert!(
        small.text.chars().count() <= 90 && small.text.contains("[partial]"),
        "{}",
        small.text
    );
    assert!(!small.text.contains("view_rev"));
    for invalid in [
        json!({"query":"  "}),
        json!({"query":false}),
        json!({"paths":["src"]}),
        json!({"since_rev":12}),
    ] {
        let mut args = invalid;
        args["action"] = json!("task_context");
        assert!(run_analyze(args, ws.path(), cfg, analyzer()).await.is_error);
    }
}

#[tokio::test]
async fn task_context_zh_en_mixed_paraphrase_and_boundary_contract_matrix() {
    let outer = TempDirGuard::new("task-context-contract-matrix");
    // Place repo under an ancestor `tests/` directory to also guard against absolute-path
    // misclassifications in `task_context::Context::owner`.
    let repo = outer.path().join("tests").join("demo-repo");
    std::fs::create_dir_all(repo.join("src")).expect("mkdir src");
    std::fs::create_dir_all(repo.join("tests")).expect("mkdir tests");
    std::fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"demo-repo\"\nversion = \"0.1.0\"\n",
    )
    .expect("write Cargo.toml");
    std::fs::write(
        repo.join("src/cache.rs"),
        "pub fn invalidate_cache() {}\nfn refresh() { invalidate_cache(); }\n",
    )
    .expect("write cache.rs");
    std::fs::write(
        repo.join("src/verify.rs"),
        "pub fn rollback_on_verify_fail() {}\n",
    )
    .expect("write verify.rs");
    std::fs::write(
        repo.join("src/port_wait.rs"),
        "pub fn wait_port_ready(port: u16) { let _ = port; }\n",
    )
    .expect("write port_wait.rs");
    std::fs::write(
        repo.join("src/report_import.rs"),
        "pub async fn report_import_export() { let _ = async { 1 }.await; }\n",
    )
    .expect("write report_import.rs");
    std::fs::write(
        repo.join("src/log_paging.rs"),
        "pub fn read_log_page() {}\n",
    )
    .expect("write log_paging.rs");
    std::fs::write(
        repo.join("src/audit.rs"),
        "pub fn redact_audit_command() {}\n",
    )
    .expect("write audit.rs");
    std::fs::write(
        repo.join("src/env_scrub.rs"),
        "pub fn scrub_env_credentials() {}\n",
    )
    .expect("write env_scrub.rs");
    std::fs::write(repo.join("src/hooks.rs"), "pub fn load_hook_config() {}\n")
        .expect("write hooks.rs");
    std::fs::write(
        repo.join("src/reload.rs"),
        "pub fn hot_reload_server() {}\n",
    )
    .expect("write reload.rs");
    std::fs::write(
        repo.join("tests/smoke_test.rs"),
        "#[test]\nfn verifies_port_wait_and_cache_invalidation() {}\n",
    )
    .expect("write smoke_test.rs");
    std::fs::write(
        repo.join("README.md"),
        "Cache invalidation, port wait, log paging, audit redaction, env scrub, hot reload.\n",
    )
    .expect("write README.md");

    let cases: &[(&[&str], &str, &[&str])] = &[
        (
            &[
                "缓存失效",
                "请帮我修复缓存失效的问题",
                "cache invalidation",
                "cache 失效",
            ],
            "src/cache.rs:1",
            &["src/report_import.rs:"],
        ),
        (
            &["验证失败回滚", "verify fail rollback", "verify 失败回滚"],
            "src/verify.rs:1",
            &["src/report_import.rs:"],
        ),
        (
            &["端口等待", "请排查端口等待", "port wait", "port 等待"],
            "src/port_wait.rs:1",
            &["src/report_import.rs:"],
        ),
        (
            &["日志分页", "日志翻页", "log paging", "log 分页", "log 翻页"],
            "src/log_paging.rs:1",
            &["src/report_import.rs:"],
        ),
        (
            &["修复日志分页漏结果", "修复日志翻页漏结果"],
            "[weak match; missing: 漏结果] src/log_paging.rs:1",
            &["src/report_import.rs:"],
        ),
        (
            &["审计命令脱敏", "请删除审计命令脱敏", "audit command redact"],
            "src/audit.rs:1",
            &["src/report_import.rs:"],
        ),
        (
            &["环境变量凭据清洗", "env credential scrub", "env 凭据清洗"],
            "src/env_scrub.rs:1",
            &["src/report_import.rs:"],
        ),
        (
            &["钩子配置", "hook config", "hook 配置"],
            "src/hooks.rs:1",
            &["src/report_import.rs:"],
        ),
        (
            &["热重载", "帮我修复热重载的问题", "hot reload"],
            "src/reload.rs:1",
            &["src/report_import.rs:"],
        ),
    ];

    let cfg = ToolRuntimeConfig::default();
    let ast = analyzer();
    for &(queries, expected_top, forbidden) in cases {
        for &query in queries {
            let out = run_analyze(
                json!({ "action": "task_context", "query": query }),
                &repo,
                cfg,
                Arc::clone(&ast),
            )
            .await;
            assert!(!out.is_error, "{query}: {}", out.text);
            let impl_section = out
                .text
                .split_once("## Implementation\n")
                .map(|(_, rest)| rest.lines().next().unwrap_or(""))
                .unwrap_or("");
            assert!(
                impl_section.contains(expected_top),
                "query `{query}` expected `{expected_top}` first in ## Implementation, got `{impl_section}`\nfull:\n{}",
                out.text
            );
            if expected_top == "src/cache.rs:1" {
                assert!(
                    out.text.contains("## Possible callers")
                        && out.text.contains("refresh -> invalidate_cache"),
                    "query `{query}` under ancestor tests/ dir must keep prod callers out of test classification:\n{}",
                    out.text
                );
            }
            for &ban in forbidden {
                assert!(
                    !out.text.contains(ban),
                    "query `{query}` must not hit decoy `{ban}`:\n{}",
                    out.text
                );
            }
        }
    }
}
