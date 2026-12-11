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
async fn run_analyze_dispatches_all_six_actions() {
    let ws = TempDirGuard::new("analyze-six-actions");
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
