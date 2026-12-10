use agyrs_analyze::{query_dep_graph_structured, query_diff_impact_structured, run_analyze};
use agyrs_core::ToolRuntimeConfig;
use agyrs_core::workspace::WorkspaceEngine;
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "agyrs-analyze-ui-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("mkdir");
    dir
}

fn git_init_and_commit(root: &Path) {
    let run = |args: &[&str]| {
        let status = Command::new("git")
            .args(args)
            .current_dir(root)
            .status()
            .expect("run git");
        assert!(status.success(), "git {args:?} failed");
    };
    run(&["init"]);
    run(&["config", "user.email", "test@example.com"]);
    run(&["config", "user.name", "Test"]);
    run(&["add", "."]);
    run(&["commit", "-m", "init"]);
}

#[tokio::test]
async fn diff_impact_emits_ui_card_and_preserves_across_warm_cache_and_spill() {
    let root = temp_dir("diff-card");
    let src = root.join("src");
    fs::create_dir_all(&src).expect("mkdir src");
    fs::write(
        src.join("api.ts"),
        "export function computeTotal(a: number): number {\n  return a + 1;\n}\n",
    )
    .expect("api.ts");
    fs::write(
        src.join("use.ts"),
        "import { computeTotal } from './api';\nexport const x = computeTotal(5);\n",
    )
    .expect("use.ts");
    git_init_and_commit(&root);

    // Mutate signature + add many exported symbols to verify card + spill retention
    let mut extra = String::from(
        "export function computeTotal(a: number, b: number): number {\n  return a + b;\n}\n",
    );
    for i in 0..40 {
        extra.push_str(&format!(
            "export function extraHelperSymbolLongName_{i}(val: number): number {{ return val + {i}; }}\n"
        ));
    }
    fs::write(src.join("api.ts"), extra).expect("update api.ts");

    let engine = Box::leak(Box::new(WorkspaceEngine::new_default()));
    let analyzer = Arc::new(agyrs_outline::TreeSitterAstAnalyzer);

    // 1. Direct query_diff_impact_structured
    let cfg = ToolRuntimeConfig::with_inline_max_bytes(9_800).with_workspace_engine(Some(engine));
    let card_out = query_diff_impact_structured(
        json!({ "with_callers": true }),
        &root,
        cfg,
        Arc::clone(&analyzer) as Arc<dyn agyrs_core::AstAnalyzer>,
    )
    .await;
    assert!(!card_out.is_error, "err: {}", card_out.text);
    let sc1 = card_out.structured_content.expect("structured_content");
    assert_eq!(sc1["ui_card"]["kind"], "diff_impact");
    assert_eq!(sc1["ui_card"]["files"][0]["status"], "modified");

    // 2. Warm cache hit via analyze(action: "diff_impact") under tight inline budget + spill
    let mut spill_cfg =
        ToolRuntimeConfig::with_inline_max_bytes(450).with_workspace_engine(Some(engine));
    spill_cfg.spill_enabled = true;
    spill_cfg.spill_max_chars = 32_000;
    let analyze_out = run_analyze(
        json!({ "action": "diff_impact", "with_callers": true }),
        &root,
        spill_cfg,
        Arc::clone(&analyzer) as Arc<dyn agyrs_core::AstAnalyzer>,
    )
    .await;
    assert!(!analyze_out.is_error, "analyze err: {}", analyze_out.text);
    let sc2 = analyze_out
        .structured_content
        .expect("spill must preserve structured_content");
    assert_eq!(sc2["ui_card"]["kind"], "diff_impact");

    // 3. query_dep_graph_structured with cyclic imports
    fs::write(
        src.join("cyc_a.ts"),
        "import './cyc_b';\nexport const a = 1;\n",
    )
    .expect("cyc_a");
    fs::write(
        src.join("cyc_b.ts"),
        "import './cyc_a';\nexport const b = 2;\n",
    )
    .expect("cyc_b");
    let graph_out =
        query_dep_graph_structured(json!({ "detect_cycles": true }), &root, cfg, analyzer).await;
    assert!(!graph_out.is_error, "dep_graph err: {}", graph_out.text);
    let gsc = graph_out.structured_content.expect("graph structured");
    assert_eq!(gsc["ui_card"]["kind"], "dep_graph");
    let nodes = gsc["ui_card"]["nodes"].as_array().expect("nodes array");
    assert!(nodes.iter().any(|n| n["id"] == "src/cyc_a.ts"));
    assert!(
        !gsc["ui_card"]["cycles"]
            .as_array()
            .expect("cycles array")
            .is_empty()
    );

    let _ = fs::remove_dir_all(&root);
}
