use super::TempDirGuard;
use crate::{PackCompressMode, PackRequest, parse_pack_from_json, run_pack_context_request};
use agyrs_core::{AstAnalyzer, ToolRuntimeConfig};
use agyrs_outline::TreeSitterAstAnalyzer;
use serde_json::json;
use std::process::Command;
use std::sync::Arc;
use tokio::runtime::Runtime;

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
fn pack_context_expands_deps_skeletonizes_deps_and_skips_binary_lockfiles() {
    let dir = TempDirGuard::new("pack_deps");
    dir.write(
        "package.json",
        "{\n  \"name\": \"pack-test\",\n  \"private\": true\n}\n",
    );
    dir.write("Cargo.lock", "# generated lockfile\nversion = 4\n");
    dir.write_bytes("src/blob.bin", &[0, 1, 2, 0, 255, 10]);
    dir.write(
        "src/entry.ts",
        "import { helperFn } from './helper';\nexport function runEntry() {\n  return helperFn(7);\n}\n",
    );
    dir.write(
        "src/helper.ts",
        "export function helperFn(n: number): number {\n  const internalSecret = n + 42;\n  return internalSecret;\n}\n",
    );
    dir.write(
        "tests/entry.test.ts",
        "import { runEntry } from '../src/entry';\nexport function testEntry() { return runEntry(); }\n",
    );

    let out = block_on(run_pack_context_request(
        PackRequest {
            paths: vec![
                "src/entry.ts".to_string(),
                "src/blob.bin".to_string(),
                "Cargo.lock".to_string(),
            ],
            from_deps: Some(1),
            compress: PackCompressMode::Deps,
            exclude_tests: true,
            ..PackRequest::default()
        },
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    ));
    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.contains("Pack Context: 2/"), "{}", out.text);
    assert!(out.text.contains("Tree:\n```text"), "{}", out.text);
    assert!(out.text.contains("Skipped (2):"), "{}", out.text);
    assert!(out.text.contains("Cargo.lock (lockfile)"), "{}", out.text);
    assert!(
        out.text.contains("src/blob.bin (binary or unreadable)"),
        "{}",
        out.text
    );
    // Seed keeps full numbered body; dep gets AST skeleton without internal implementation body.
    assert!(
        out.text
            .contains("1 | import { helperFn } from './helper';"),
        "seed must keep numbered source:\n{}",
        out.text
    );
    assert!(
        out.text.contains("## src/helper.ts [dep hop:1, skeleton"),
        "dep must be skeletonized:\n{}",
        out.text
    );
    assert!(
        out.text.contains("helperFn(n: number): number"),
        "skeleton must include signature:\n{}",
        out.text
    );
    assert!(
        !out.text.contains("internalSecret"),
        "deps compression must omit dependency function body:\n{}",
        out.text
    );
    assert!(
        !out.text.contains("tests/entry.test.ts"),
        "exclude_tests must drop tests:\n{}",
        out.text
    );
}

#[test]
fn pack_context_supports_globs_diff_seeds_and_skeleton_compress() {
    let dir = TempDirGuard::new("pack_diff_glob");
    dir.write(
        "package.json",
        "{\n  \"name\": \"pack-diff\",\n  \"private\": true\n}\n",
    );
    dir.write(
        "src/keep.ts",
        "export function kept(a: string): string {\n  const bodyOnly = 'hidden';\n  return a + bodyOnly;\n}\n",
    );
    dir.write("src/ignore_me.ts", "export function ignored(): void {}\n");
    run_git(dir.path(), &["init"]);
    run_git(dir.path(), &["config", "user.email", "test@example.com"]);
    run_git(dir.path(), &["config", "user.name", "Test User"]);
    run_git(dir.path(), &["add", "."]);
    run_git(dir.path(), &["commit", "-m", "init"]);

    dir.write(
        "src/keep.ts",
        "export function kept(a: string): string {\n  const changedSecret = 'v2';\n  return a + changedSecret;\n}\n",
    );

    let out = block_on(run_pack_context_request(
        PackRequest {
            include: vec!["*.ts".to_string()],
            exclude: vec!["*ignore*".to_string()],
            diff: true,
            compress: PackCompressMode::Skeleton,
            ..PackRequest::default()
        },
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    ));
    assert!(!out.is_error, "{}", out.text);
    assert!(
        out.text.contains("src/keep.ts [seed, skeleton"),
        "{}",
        out.text
    );
    assert!(out.text.contains("kept(a: string): string"), "{}", out.text);
    assert!(
        !out.text.contains("changedSecret") && !out.text.contains("ignore_me"),
        "{}",
        out.text
    );

    let bad = parse_pack_from_json(&json!({
        "paths": ["src"],
        "fromDeps": 1
    }))
    .unwrap_err();
    assert!(
        bad.text.contains("did you mean 'from_deps'"),
        "{}",
        bad.text
    );

    // Clean repo with --diff --include "*.ts" must NOT fall back to scanning all *.ts files.
    run_git(dir.path(), &["add", "."]);
    run_git(dir.path(), &["commit", "-m", "clean again"]);
    let clean_diff = block_on(run_pack_context_request(
        PackRequest {
            include: vec!["*.ts".to_string()],
            diff: true,
            ..PackRequest::default()
        },
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    ));
    assert!(!clean_diff.is_error, "{}", clean_diff.text);
    assert!(
        clean_diff.text.contains("No packable files matched."),
        "clean diff with include glob must not scan whole repo:\n{}",
        clean_diff.text
    );

    // Cold vs warm WorkspaceEngine parity check.
    static PACK_TEST_ENGINE: std::sync::OnceLock<agyrs_core::workspace::WorkspaceEngine> =
        std::sync::OnceLock::new();
    let static_engine =
        PACK_TEST_ENGINE.get_or_init(agyrs_core::workspace::WorkspaceEngine::new_default);
    let cold_pack = block_on(run_pack_context_request(
        PackRequest {
            paths: vec!["src/keep.ts".to_string()],
            compress: PackCompressMode::Skeleton,
            ..PackRequest::default()
        },
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    ));
    let warm_pack = block_on(run_pack_context_request(
        PackRequest {
            paths: vec!["src/keep.ts".to_string()],
            compress: PackCompressMode::Skeleton,
            ..PackRequest::default()
        },
        dir.path(),
        ToolRuntimeConfig::default().with_workspace_engine(Some(static_engine)),
        analyzer(),
    ));
    assert!(!cold_pack.is_error && !warm_pack.is_error);
    assert_eq!(cold_pack.text, warm_pack.text);

    // Git NUL record truncation surfaces an incomplete_reason for list_changed_repo_files callers.
    let truncated_out = agyrs_core::process::ExecOutput {
        exit_code: Some(0),
        stdout: "a.ts\0b.ts\0partial".to_string(),
        stderr: String::new(),
        timed_out: false,
        error: None,
    };
    let (paths, reason) = crate::diff_impact::git::parse_nul_path_records(
        &truncated_out,
        "git diff --name-only",
        "changed files",
        8,
    );
    assert_eq!(paths, vec!["a.ts".to_string(), "b.ts".to_string()]);
    assert!(
        reason
            .as_deref()
            .is_some_and(|r| r.contains("truncated at 8 bytes")),
        "expected truncation reason, got {reason:?}"
    );
}
