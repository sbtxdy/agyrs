use super::TempWorkspace;
use crate::run_batch_search;
use agyrs_core::{NoopAstAnalyzer, ToolRuntimeConfig, workspace::WorkspaceEngine};
use serde_json::json;
use std::sync::Arc;

#[tokio::test]
async fn missing_query_path_suggests_a_close_sibling() {
    let ws = TempWorkspace::new("path-suggestion");
    ws.write_file("src/ignore_rules.rs", "pub fn keep() {}");

    let engine = WorkspaceEngine::global();
    engine.get_or_create_repo(&ws.root).sync_if_needed(false);
    let config = ToolRuntimeConfig::default().with_workspace_engine(Some(engine));
    let out = run_batch_search(
        json!({"queries":[{"type":"text","pattern":"keep","path":"src/ignroe_rules.rs"}]}),
        &ws.root,
        config,
        Arc::new(NoopAstAnalyzer),
    )
    .await;

    assert!(
        out.text
            .contains("Path does not exist: src/ignroe_rules.rs"),
        "{}",
        out.text
    );
    assert!(
        out.text.contains("Did you mean: src/ignore_rules.rs?"),
        "{}",
        out.text
    );
}
