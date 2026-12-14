use super::{TempDirGuard, run_git_sync};
use crate::run_diff_impact;
use agyrs_core::ToolRuntimeConfig;
use agyrs_outline::TreeSitterAstAnalyzer;
use serde_json::json;
use std::sync::Arc;

#[tokio::test]
async fn historical_and_staged_powershell_callers_ignore_command_case() {
    let dir = TempDirGuard::new("powershell-endpoint");
    run_git_sync(dir.path(), &["init"]);
    for (version, command) in ["Read-Data", "Read-Result", "Read-Final"]
        .iter()
        .enumerate()
    {
        dir.write(
            "api.psm1",
            &format!("function {command} {{ return {version} }}\n"),
        );
        dir.write("run.ps1", "Import-Module .\\api.psm1\nREAD-data; READ-result\nWrite-Output READ-data READ-result\n");
        run_git_sync(dir.path(), &["add", "."]);
        if version < 2 {
            run_git_sync(dir.path(), &["commit", "-m", "update"]);
        }
    }
    dir.write("run.ps1", "Write-Output 'unrelated'\n");
    for query in [json!({"base":"HEAD~1..HEAD"}), json!({"staged":true})] {
        let out = run_diff_impact(
            query,
            dir.path(),
            ToolRuntimeConfig::default(),
            Arc::new(TreeSitterAstAnalyzer),
        )
        .await;
        assert!(
            !out.is_error && out.text.contains("run.ps1:2"),
            "{}",
            out.text
        );
        assert!(!out.text.contains("run.ps1:3"), "{}", out.text);
    }
}

#[tokio::test]
async fn historical_and_staged_callers_follow_the_diff_endpoint() {
    let dir = TempDirGuard::new("caller-endpoint");
    run_git_sync(dir.path(), &["init"]);
    dir.write("api.rs", "pub fn widget_cost() -> u32 { 1 }\n");
    run_git_sync(dir.path(), &["add", "."]);
    run_git_sync(dir.path(), &["commit", "-m", "base"]);
    dir.write("api.rs", "pub fn widget_cost(x: u32) -> u32 { x }\n");
    dir.write("旧 caller.rs", "fn historical() { widget_cost(1); }\n");
    run_git_sync(dir.path(), &["add", "."]);
    run_git_sync(dir.path(), &["commit", "-m", "right endpoint"]);

    run_git_sync(dir.path(), &["rm", "旧 caller.rs"]);
    dir.write(
        "api.rs",
        "pub fn widget_cost(x: u32, y: u32) -> u32 { x + y }\n",
    );
    dir.write("next.rs", "\nfn staged() { widget_cost(1, 2); }\n");
    run_git_sync(dir.path(), &["add", "."]);
    dir.write(
        "api.rs",
        "\n\npub fn widget_cost(x: u32, y: u32) -> u32 { x + y }\n",
    );
    dir.write("next.rs", "fn unrelated() {}\n");
    dir.write("local.rs", "fn worktree_only() { widget_cost(3, 4); }\n");

    for (query, expected) in [
        (
            json!({ "base": "HEAD~1..HEAD", "paths": ["api.rs"] }),
            "旧 caller.rs:1",
        ),
        (
            json!({ "base": "HEAD~1...HEAD", "paths": ["api.rs"] }),
            "旧 caller.rs:1",
        ),
        (json!({ "staged": true, "paths": ["api.rs"] }), "next.rs:2"),
    ] {
        let out = run_diff_impact(
            query,
            dir.path(),
            ToolRuntimeConfig::default(),
            Arc::new(TreeSitterAstAnalyzer),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        let callers = out
            .text
            .split_once("## Impacted Callers")
            .expect("caller section")
            .1;
        assert!(
            callers.contains("widget_cost (1 caller)") && callers.contains(expected),
            "{callers}"
        );
        assert!(
            !callers.contains("local.rs:") && !callers.contains("api.rs:"),
            "{callers}"
        );
    }
}

#[tokio::test]
async fn js_test_titles_are_changed_symbols_without_callers() {
    let dir = TempDirGuard::new("js-title-callers");
    run_git_sync(dir.path(), &["init"]);
    dir.write(
        "suite.mjs",
        "test('handles manual', () => {});\ndescribe('outer label', () => {});\n",
    );
    dir.write(
        "other.mjs",
        "export const manual = true;\nexport const label = 'ok';\n",
    );
    run_git_sync(dir.path(), &["add", "."]);
    run_git_sync(dir.path(), &["commit", "-m", "tests"]);
    dir.write("suite.mjs", "test('accepts input', () => {});\n");
    let out = run_diff_impact(
        json!({}),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert!(
        !out.is_error && out.text.contains("handles manual") && out.text.contains("outer label"),
        "{}",
        out.text
    );
    assert!(!out.text.contains("## Impacted Callers"), "{}", out.text);
}

#[tokio::test]
async fn diff_impact_scans_rust_python_ts_constructors_and_marks_noise_skipped() {
    let dir = TempDirGuard::new("diff-impact-b1-constructors");
    run_git_sync(dir.path(), &["init"]);

    dir.write(
        "src/config.rs",
        "\
pub struct Config {
    pub name: String,
}

impl Config {
    pub fn new(name: &str) -> Self {
        Self { name: name.to_string() }
    }

    pub fn default() -> Self {
        Self { name: String::new() }
    }
}
",
    );
    dir.write(
        "src/use_cfg.rs",
        "\
use crate::config::Config;

// Config::new(\"comment\")
pub fn boot() {
    let _a = Config::new(\"a\");
    let _b = Config::<i32>::new(\"b\");
}
",
    );
    dir.write(
        "src/store.py",
        "\
class Store(object):
    def __init__(self, name: str):
        self.name = name
",
    );
    dir.write(
        "src/use_store.py",
        "\
from store import Store
# Store(\"comment\")
def boot():
    return Store(\"db\")
",
    );
    dir.write(
        "src/service.ts",
        "\
export class Service {
  constructor(name: string) {}
}

export function render(x: string): string {
  return x;
}
",
    );
    dir.write(
        "src/use_service.ts",
        "\
import { Service } from './service';
// new Service(\"comment\")
export const s = new Service(\"a\");
export const g = new Service<string>(\"b\");
",
    );

    run_git_sync(dir.path(), &["add", "."]);
    run_git_sync(dir.path(), &["commit", "-m", "initial"]);

    dir.write(
        "src/config.rs",
        "\
pub struct Config {
    pub name: String,
}

impl Config {
    pub fn new(name: &str, _id: u64) -> Self {
        Self { name: name.to_string() }
    }

    pub fn default(_seed: u64) -> Self {
        Self { name: String::new() }
    }
}
",
    );
    dir.write(
        "src/store.py",
        "\
class Store(object):
    def __init__(self, name: str, port: int):
        self.name = name
        self.port = port
",
    );
    dir.write(
        "src/service.ts",
        "\
export class Service {
  constructor(name: string, id: number) {}
}

export function render(x: string, raw: boolean): string {
  return raw ? x : x.trim();
}
",
    );

    let out = run_diff_impact(
        json!({ "with_callers": true }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    let callers = out.text.split("## Impacted Callers").nth(1).unwrap_or("");
    for expected in [
        "### Config::new (2 callers)",
        "src/use_cfg.rs:5: let _a = Config::new(\"a\");",
        "src/use_cfg.rs:6: let _b = Config::<i32>::new(\"b\");",
        "### Store.__init__ (via Store(...)) (1 caller)",
        "src/use_store.py:4: return Store(\"db\")",
        "### Service.constructor (via new Service(...)) (2 callers)",
        "src/use_service.ts:3: export const s = new Service(\"a\");",
        "src/use_service.ts:4: export const g = new Service<string>(\"b\");",
        "Config::default [skipped: noise name]",
        "render [skipped: noise name]",
    ] {
        assert!(
            callers.contains(expected),
            "missing {expected:?} in Impacted Callers:\n{}",
            out.text
        );
    }
    for forbidden in [
        "### __init__ (0 callers found)",
        "src/store.py:1:",
        "src/store.py:2:",
        "src/use_cfg.rs:3:",
        "src/use_store.py:2:",
        "src/use_service.ts:2:",
    ] {
        assert!(
            !callers.contains(forbidden),
            "unexpected false hit {forbidden:?} in Impacted Callers:\n{}",
            out.text
        );
    }
}

#[tokio::test]
async fn diff_impact_accepts_absolute_paths_outside_base_cwd_and_hints_on_cross_repo() {
    let repo_a = TempDirGuard::new("diff-impact-b17-repo-a");
    run_git_sync(repo_a.path(), &["init"]);
    repo_a.write("src/a.rs", "pub fn a() -> i32 { 1 }\n");
    run_git_sync(repo_a.path(), &["add", "."]);
    run_git_sync(repo_a.path(), &["commit", "-m", "init a"]);

    let repo_b = TempDirGuard::new("diff-impact-b17-repo-b");
    run_git_sync(repo_b.path(), &["init"]);
    repo_b.write("src/lib.rs", "pub fn calc(x: i32) -> i32 { x }\n");
    run_git_sync(repo_b.path(), &["add", "."]);
    run_git_sync(repo_b.path(), &["commit", "-m", "init b"]);
    repo_b.write(
        "src/lib.rs",
        "pub fn calc(x: i32, y: i32) -> i32 { x + y }\n",
    );

    let non_git = TempDirGuard::new("diff-impact-b17-non-git");

    let abs_a = repo_a
        .path()
        .join("src/a.rs")
        .to_string_lossy()
        .into_owned();
    let abs_b = repo_b
        .path()
        .join("src/lib.rs")
        .to_string_lossy()
        .into_owned();
    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);

    // 1. base_cwd is repo_a, target is absolute path in repo_b.
    let from_repo_a = run_diff_impact(
        json!({ "paths": [&abs_b], "with_callers": false }),
        repo_a.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(
        !from_repo_a.is_error,
        "unexpected error: {}",
        from_repo_a.text
    );
    assert!(
        from_repo_a.text.contains("src/lib.rs")
            && from_repo_a.text.contains("fn calc [SIG CHANGED]"),
        "expected diff_impact to infer repo_b from absolute path:\n{}",
        from_repo_a.text
    );

    // 2. base_cwd is not even a git repository, target is absolute path in repo_b.
    let from_non_git = run_diff_impact(
        json!({ "paths": [&abs_b], "with_callers": false }),
        non_git.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(
        !from_non_git.is_error,
        "unexpected error from non-git cwd: {}",
        from_non_git.text
    );
    assert!(
        from_non_git.text.contains("fn calc [SIG CHANGED]"),
        "{}",
        from_non_git.text
    );

    // 3. Cross-repository paths must fail with an actionable cwd hint.
    let cross = run_diff_impact(
        json!({ "paths": [&abs_a, &abs_b], "with_callers": false }),
        repo_a.path(),
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(
        cross.is_error,
        "expected cross-repo error, got:\n{}",
        cross.text
    );
    assert!(
        cross.text.contains("outside the git repository root")
            && cross
                .text
                .contains("Pass 'cwd' pointing to the target repository root."),
        "expected actionable cwd hint:\n{}",
        cross.text
    );
}

#[tokio::test]
async fn diff_impact_includes_untracked_code_files_in_changed_symbols() {
    let dir = TempDirGuard::new("diff-impact-nf1-untracked");
    run_git_sync(dir.path(), &["init"]);
    dir.write("src/lib.rs", "pub fn existing() -> i32 { 1 }\n");
    run_git_sync(dir.path(), &["add", "."]);
    run_git_sync(dir.path(), &["commit", "-m", "initial"]);

    // Only untracked files in worktree (no tracked git diff yet).
    dir.write(
        "src/newmod.rs",
        "\
pub struct Widget {
    pub id: u32,
}

pub fn build_widget(id: u32) -> Widget {
    Widget { id }
}
",
    );
    dir.write("Cargo.lock", "version = 3\n");
    std::fs::write(dir.path().join("src/blob.rs"), [0x00u8, 0x01, 0x02]).expect("write binary");

    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);
    let only_untracked = run_diff_impact(
        json!({ "with_callers": false }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(
        !only_untracked.is_error,
        "unexpected error: {}",
        only_untracked.text
    );
    assert!(
        !only_untracked
            .text
            .contains("No git diff changes detected."),
        "untracked code files must enter Changed Symbols instead of returning empty diff:\n{}",
        only_untracked.text
    );
    for expected in [
        "Symbols: +2 added",
        "### src/newmod.rs (Added, untracked,",
        "- + struct Widget",
        "- + fn build_widget",
    ] {
        assert!(
            only_untracked.text.contains(expected),
            "missing {expected:?} in untracked diff_impact output:\n{}",
            only_untracked.text
        );
    }
    assert!(
        !only_untracked.text.contains("Untracked files (")
            && !only_untracked.text.contains("Cargo.lock")
            && !only_untracked.text.contains("src/blob.rs"),
        "analyzed untracked file must not be duplicated, and lockfile/binary must be filtered:\n{}",
        only_untracked.text
    );

    // Combining a tracked modification with the untracked new module shows both cleanly.
    dir.write(
        "src/lib.rs",
        "pub fn existing(delta: i32) -> i32 { 1 + delta }\n",
    );
    let combined = run_diff_impact(
        json!({ "with_callers": false }),
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(!combined.is_error, "unexpected error: {}", combined.text);
    assert!(
        combined.text.contains("lib.rs (Modified,")
            && combined.text.contains("fn existing [SIG CHANGED]")
            && combined.text.contains("newmod.rs (Added, untracked,")
            && combined.text.contains("- + fn build_widget"),
        "expected both tracked and untracked files in Changed Symbols:\n{}",
        combined.text
    );
}
