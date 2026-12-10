use agyrs_core::ToolRuntimeConfig;
use agyrs_core::workspace::WorkspaceEngine;
use agyrs_edits::{
    CheckpointDiffPreview, CheckpointFileDiff, CheckpointLabelInfo, CheckpointTimeline,
    CheckpointTxInfo, inspect_checkpoint_diff, inspect_checkpoint_timeline,
    run_apply_edits_with_provider, run_checkpoint,
};
use serde_json::json;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "agyrs-edits-ui-{tag}-{}-{}",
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

#[tokio::test]
async fn dry_run_attaches_ui_card_and_checkpoint_inspect_reads_timeline_and_diff() {
    let root = temp_dir("inspect");
    let target_file = root.join("src.txt");
    fs::write(&target_file, "alpha\nbeta\ngamma\n").expect("seed file");

    let engine = Box::leak(Box::new(WorkspaceEngine::new_default()));
    let cfg = ToolRuntimeConfig::with_inline_max_bytes(9_800).with_workspace_engine(Some(engine));

    // Dry-run emits ui_card while preserving effects & verify_status
    let dry_out = run_apply_edits_with_provider(
        json!({
            "dry_run": true,
            "edits": [{ "path": "src.txt", "target": "beta", "replacement": "BETA" }]
        }),
        &root,
        cfg,
        Some(Arc::new(agyrs_outline::TreeSitterAstAnalyzer)),
    )
    .await;
    assert!(!dry_out.is_error, "dry_run err: {}", dry_out.text);
    let sc = dry_out.structured_content.expect("structured_content");
    assert_eq!(sc["effects"], "none");
    assert_eq!(sc["verify_status"], "not_run");
    assert_eq!(sc["ui_card"]["kind"], "apply_edits_preview");
    assert_eq!(sc["ui_card"]["dry_run"], true);
    assert_eq!(sc["ui_card"]["files"][0]["status"], "modified");
    assert!(
        sc["ui_card"]["files"][0]["diff"]
            .as_str()
            .expect("diff string")
            .contains("+BETA")
    );

    // Real commit + checkpoint mark
    let write_out = run_apply_edits_with_provider(
        json!({
            "edits": [{ "path": "src.txt", "target": "beta", "replacement": "BETA" }]
        }),
        &root,
        cfg,
        Some(Arc::new(agyrs_outline::TreeSitterAstAnalyzer)),
    )
    .await;
    assert!(!write_out.is_error, "write err: {}", write_out.text);
    // Normal write without show_diff or dry_run stays compact without ui_card
    assert!(
        write_out
            .structured_content
            .as_ref()
            .and_then(|v| v.get("ui_card"))
            .is_none()
    );

    let mark_out = run_checkpoint(
        json!({ "action": "mark", "label": "after-beta" }),
        &root,
        cfg,
    )
    .await;
    assert!(!mark_out.is_error, "mark err: {}", mark_out.text);

    let timeline: CheckpointTimeline =
        inspect_checkpoint_timeline(&root, None).expect("inspect timeline");
    assert_eq!(timeline.floor_id, 0);
    let lbl: &CheckpointLabelInfo = &timeline.labels[0];
    assert_eq!(lbl.label, "after-beta");
    let tx: &CheckpointTxInfo = &timeline.transactions[0];
    assert_eq!(tx.id, "t001");
    assert_eq!(tx.paths, vec!["src.txt"]);

    let diff_preview: CheckpointDiffPreview =
        inspect_checkpoint_diff(&root, "t000", None, None, cfg).expect("inspect diff");
    assert_eq!(diff_preview.target, "t000");
    assert_eq!(diff_preview.files.len(), 1);
    let fd: &CheckpointFileDiff = &diff_preview.files[0];
    assert_eq!(fd.status, "modified");
    assert!(fd.unified_diff.contains("+BETA"), "{}", fd.unified_diff);

    let _ = fs::remove_dir_all(&root);
}
