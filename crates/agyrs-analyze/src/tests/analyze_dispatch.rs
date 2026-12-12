//! Unit tests for the unified `run_analyze` action dispatcher and spill wrapper.

use super::{TempDirGuard, run_git_sync};
use crate::run_analyze;
use agyrs_core::paths::resolve_plugin_data_dir;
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

    // Stripping `action` preserves each engine's strict `reject_unknown_keys` behavior.
    let unknown_param = run_analyze(
        json!({ "action": "repo_map", "bogus_flag": true }),
        ws.path(),
        cfg,
        ast,
    )
    .await;
    assert!(
        unknown_param.is_error && unknown_param.text.contains("bogus_flag"),
        "{}",
        unknown_param.text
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

    let map_out = run_analyze(
        json!({ "action": "repo_map" }),
        ws.path(),
        cfg,
        Arc::clone(&ast),
    )
    .await;
    assert!(!map_out.is_error, "{}", map_out.text);
    assert!(map_out.text.contains("src/lib.rs"), "{}", map_out.text);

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
    for expected in ["work -> compute", "check -> compute", "cargo test"] {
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
async fn run_analyze_spills_oversized_result_and_respects_smaller_user_max_chars() {
    let ws = TempDirGuard::new("analyze-spill");
    let mut lib_rs = String::new();
    for i in 0..30 {
        lib_rs.push_str(&format!("pub mod m{i:02};\n"));
        ws.write(
            &format!("src/m{i:02}.rs"),
            &format!(
                "/// Module {i} handler\npub fn handle_event_{i:02}(payload: &str, flags: u64) -> usize {{ payload.len() + flags as usize }}\n"
            ),
        );
    }
    ws.write("src/lib.rs", &lib_rs);

    let ast = analyzer();
    let spill_cfg = ToolRuntimeConfig {
        inline_max_bytes: 900,
        spill_enabled: true,
        spill_max_chars: 64_000,
        ..ToolRuntimeConfig::default()
    };
    let out = run_analyze(
        json!({ "action": "repo_map" }),
        ws.path(),
        spill_cfg,
        Arc::clone(&ast),
    )
    .await;
    let out = agyrs_core::budget::clamp_tool_output_to_wire_bytes(out, spill_cfg.inline_max_bytes);
    assert!(!out.is_error, "{}", out.text);
    assert!(
        out.text.len() <= spill_cfg.inline_max_bytes,
        "inline {} > {}",
        out.text.len(),
        spill_cfg.inline_max_bytes
    );

    if resolve_plugin_data_dir().is_some() {
        assert!(out.text.contains("[full output spilled ("), "{}", out.text);
        let spilled_path = extract_spill_path(&out.text).expect("extract spill path");
        let _cleanup = SpillFileGuard(Some(spilled_path.clone()));
        let meta = std::fs::metadata(&spilled_path).expect("spill metadata");
        assert!(meta.permissions().readonly(), "spill file must be readonly");
        let full = std::fs::read_to_string(&spilled_path).expect("read spilled analyze output");
        assert!(
            full.contains("handle_event_29") && full.len() > out.text.len(),
            "{full}"
        );
    }

    // When caller explicitly requests a smaller `max_chars` than `inline_max_bytes`,
    // `run_analyze` must preserve it rather than widening to `spill_max_chars`.
    let bounded_cfg = ToolRuntimeConfig {
        inline_max_bytes: 9_800,
        spill_enabled: true,
        spill_max_chars: 64_000,
        ..ToolRuntimeConfig::default()
    };
    let tiny = run_analyze(
        json!({"action":"repo_map", "max_chars":64}),
        ws.path(),
        bounded_cfg,
        Arc::clone(&ast),
    )
    .await;
    assert!(
        !tiny.is_error && tiny.text.chars().count() <= 64,
        "{}",
        tiny.text
    );
    let bounded_out = run_analyze(
        json!({ "action": "repo_map", "max_chars": 1_000 }),
        ws.path(),
        bounded_cfg,
        ast,
    )
    .await;
    assert!(!bounded_out.is_error, "{}", bounded_out.text);
    assert!(
        !bounded_out.text.contains("[full output spilled ("),
        "explicit smaller max_chars should not spill:\n{}",
        bounded_out.text
    );
}
