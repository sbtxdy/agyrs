use super::TempDirGuard;
use agyrs_core::{AstAnalyzer, ToolRuntimeConfig};
use agyrs_outline::TreeSitterAstAnalyzer;
use serde_json::json;
use std::process::Command;
use std::sync::Arc;
use tokio::runtime::Runtime;

use crate::{RepoMapMode, RepoMapRequest, parse_repo_map_from_json, run_repo_map_request};

fn analyzer() -> Arc<dyn AstAnalyzer> {
    Arc::new(TreeSitterAstAnalyzer)
}

fn block_on<F: std::future::Future>(fut: F) -> F::Output {
    Runtime::new().expect("tokio runtime").block_on(fut)
}

fn run_git(dir: &std::path::Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn repo_map_global_and_focus_ranking_orders_core_hubs_and_seeds() {
    let dir = TempDirGuard::new("repomap_rank");
    dir.write(
        "package.json",
        "{\n  \"name\": \"repomap-test\",\n  \"private\": true\n}\n",
    );
    dir.write(
        "src/hub.ts",
        "export interface HubConfig { retries: number; }\nexport function initHub(cfg: HubConfig): void {}\n",
    );
    dir.write(
        "src/a.ts",
        "import { initHub } from './hub';\nexport function runA() { initHub({ retries: 1 }); }\n",
    );
    dir.write(
        "src/b.ts",
        "import { initHub } from './hub';\nexport function runB() { initHub({ retries: 2 }); }\n",
    );
    dir.write(
        "src/leaf.ts",
        "export function isolatedLeaf(x: string): string { return x; }\n",
    );
    dir.write(
        "tests/hub.test.ts",
        "import { initHub } from '../src/hub';\nexport function testHub() { initHub({ retries: 0 }); }\n",
    );

    let global_out = block_on(run_repo_map_request(
        RepoMapRequest {
            exclude_tests: true,
            ..RepoMapRequest::default()
        },
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    ));
    assert!(!global_out.is_error, "{}", global_out.text);
    let hub_pos = global_out.text.find("## src/hub.ts").expect("hub present");
    let leaf_pos = global_out
        .text
        .find("## src/leaf.ts")
        .expect("leaf present");
    assert!(
        hub_pos < leaf_pos,
        "global PageRank should rank imported hub before isolated leaf:\n{}",
        global_out.text
    );
    assert!(
        !global_out.text.contains("tests/hub.test.ts"),
        "exclude_tests must drop test files:\n{}",
        global_out.text
    );

    // Focus on src/leaf.ts promotes it to top seed even though in-degree is 0.
    let focus_out = block_on(run_repo_map_request(
        RepoMapRequest {
            focus: vec!["src/leaf.ts".to_string()],
            exclude_tests: true,
            ..RepoMapRequest::default()
        },
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    ));
    assert!(!focus_out.is_error, "{}", focus_out.text);
    let f_leaf_pos = focus_out
        .text
        .find("## src/leaf.ts [seed")
        .expect("leaf marked as seed");
    let f_hub_pos = focus_out.text.find("## src/hub.ts").expect("hub present");
    assert!(
        f_leaf_pos < f_hub_pos,
        "focused PageRank should rank seed before unrelated hub:\n{}",
        focus_out.text
    );
}

#[test]
fn repo_map_auto_mode_degrades_gracefully_under_tight_budget_and_supports_diff_seeds() {
    let dir = TempDirGuard::new("repomap_budget_diff");
    dir.write(
        "package.json",
        "{\n  \"name\": \"repomap-diff\",\n  \"private\": true\n}\n",
    );
    for i in 0..8 {
        dir.write(
            &format!("src/mod_{i}.ts"),
            &format!(
                "export function alpha_{i}(firstArg: string, secondArg: number): boolean {{ return true; }}\n\
                 export function beta_{i}(payload: Record<string, unknown>): void {{}}\n\
                 export class Service_{i} {{ handle(req: Request): Response {{ return new Response(); }} }}\n"
            ),
        );
    }
    run_git(dir.path(), &["init"]);
    run_git(dir.path(), &["config", "user.email", "test@example.com"]);
    run_git(dir.path(), &["config", "user.name", "Test User"]);
    run_git(dir.path(), &["add", "."]);
    run_git(dir.path(), &["commit", "-m", "init"]);

    // Modify one file so --diff picks it up as a seed.
    dir.write(
        "src/mod_7.ts",
        "export function alpha_7(firstArg: string, secondArg: number): boolean { return false; }\n\
         export function beta_7(payload: Record<string, unknown>): void {}\n",
    );

    let tight_out = block_on(run_repo_map_request(
        RepoMapRequest {
            diff: true,
            mode: RepoMapMode::Auto,
            max_chars: Some(900),
            ..RepoMapRequest::default()
        },
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    ));
    assert!(!tight_out.is_error, "{}", tight_out.text);
    assert!(
        tight_out.text.contains("## src/mod_7.ts [seed"),
        "diff changed file must become top seed:\n{}",
        tight_out.text
    );
    assert!(
        tight_out.text.contains("auto/adaptive") || tight_out.text.contains("auto/names"),
        "tight budget should trigger adaptive or names fallback:\n{}",
        tight_out.text
    );

    let bad = parse_repo_map_from_json(&json!({
        "max_files": 10,
        "exportedOnly": false
    }))
    .unwrap_err();
    assert!(
        bad.text.contains("did you mean 'exported_only'"),
        "{}",
        bad.text
    );

    // Non-graph diff (README.md only) must fall back to global PageRank without claiming `1 seed(s)`.
    run_git(dir.path(), &["add", "."]);
    run_git(dir.path(), &["commit", "-m", "clean"]);
    dir.write("README.md", "# Updated readme\n");
    let non_graph_diff = block_on(run_repo_map_request(
        RepoMapRequest {
            diff: true,
            ..RepoMapRequest::default()
        },
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    ));
    assert!(!non_graph_diff.is_error, "{}", non_graph_diff.text);
    assert!(
        non_graph_diff.text.contains("global PageRank")
            && !non_graph_diff.text.contains("personalized;"),
        "non-graph diff file must not claim personalized seeds:\n{}",
        non_graph_diff.text
    );

    // Cold vs warm WorkspaceEngine parity check.
    static MAP_TEST_ENGINE: std::sync::OnceLock<agyrs_core::workspace::WorkspaceEngine> =
        std::sync::OnceLock::new();
    let static_engine =
        MAP_TEST_ENGINE.get_or_init(agyrs_core::workspace::WorkspaceEngine::new_default);
    let cold_map = block_on(run_repo_map_request(
        RepoMapRequest {
            focus: vec!["src/mod_7.ts".to_string()],
            ..RepoMapRequest::default()
        },
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    ));
    let warm_map = block_on(run_repo_map_request(
        RepoMapRequest {
            focus: vec!["src/mod_7.ts".to_string()],
            ..RepoMapRequest::default()
        },
        dir.path(),
        ToolRuntimeConfig::default().with_workspace_engine(Some(static_engine)),
        analyzer(),
    ));
    assert!(!cold_map.is_error && !warm_map.is_error);
    assert_eq!(cold_map.text, warm_map.text);
}
