use super::{TempWorkspace, block_on};
use crate::{run_quick_outline, run_read_slices};
use agyrs_core::{ToolRuntimeConfig, workspace::WorkspaceEngine};
use serde_json::json;

#[test]
fn outline_and_slices_suggest_a_close_sibling_path() {
    let ws = TempWorkspace::new("path-suggestion");
    ws.write("src/ignore_rules.rs", "pub fn keep() {}");

    let engine = WorkspaceEngine::global();
    engine.get_or_create_repo(&ws.dir).sync_if_needed(false);
    let config = ToolRuntimeConfig::default().with_workspace_engine(Some(engine));

    let outline = block_on(run_quick_outline(
        json!({"paths":["src/ignroe_rules.rs"]}),
        &ws.dir,
        config,
    ));
    assert!(
        outline
            .text
            .contains("Path does not exist: src/ignroe_rules.rs")
    );
    assert!(
        outline.text.contains("Did you mean: src/ignore_rules.rs?"),
        "{}",
        outline.text
    );

    let slices = block_on(run_read_slices(
        json!({"slices":[{"path":"src/ignroe_rules.rs","start_line":1}]}),
        &ws.dir,
        config,
    ));
    assert!(slices.is_error, "{}", slices.text);
    assert!(
        slices
            .text
            .contains("Path does not exist: src/ignroe_rules.rs")
    );
    assert!(
        slices.text.contains("Did you mean: src/ignore_rules.rs?"),
        "{}",
        slices.text
    );
}
