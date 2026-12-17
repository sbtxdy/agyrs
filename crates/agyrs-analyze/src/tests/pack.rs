use super::TempDirGuard;
use crate::pack::collect::{CollectResult, PackOrigin, PackedFile, SkippedFile};
use crate::pack::format::render_pack_context;
use crate::workspace_io::DualBudget;
use crate::{PackCompressMode, PackRequest, parse_pack_from_json, run_pack_context_request};
use agyrs_core::{AstAnalyzer, ToolRuntimeConfig};
use agyrs_outline::TreeSitterAstAnalyzer;
use proptest::prelude::*;
use serde_json::json;
use std::process::Command;
use std::sync::Arc;
use tokio::runtime::Runtime;

#[test]
fn pack_and_repo_map_share_optional_diff_rules() {
    for (args, diff, base, staged) in [
        (json!({}), false, None, false),
        (
            json!({"diff": false, "base": " ", "staged": null}),
            false,
            None,
            false,
        ),
        (json!({"diff": true}), true, None, false),
        (json!({"base": " HEAD "}), true, Some("HEAD"), false),
        (json!({"staged": "true"}), true, None, true),
    ] {
        let pack = parse_pack_from_json(&args).unwrap();
        let map = crate::parse_repo_map_from_json(&args).unwrap();
        let expected = (diff, base, staged);
        assert_eq!((pack.diff, pack.base.as_deref(), pack.staged), expected);
        assert_eq!((map.diff, map.base.as_deref(), map.staged), expected);
    }

    let conflict = "Error: 'base'/'staged' cannot be combined with diff=false.";
    for (args, error) in [
        (json!({"diff": false, "base": "HEAD"}), conflict),
        (json!({"diff": false, "staged": true}), conflict),
        (
            json!({"diff": {}, "base": 1}),
            "Error: 'diff' must be a boolean (got object).",
        ),
        (
            json!({"base": 1, "staged": 1}),
            "Error: 'base' must be a git ref string.",
        ),
        (
            json!({"staged": {}}),
            "Error: 'staged' must be a boolean (got object).",
        ),
    ] {
        assert_eq!(parse_pack_from_json(&args).unwrap_err().text, error);
        assert_eq!(
            crate::parse_repo_map_from_json(&args).unwrap_err().text,
            error
        );
    }
}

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
        None,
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

#[test]
fn pack_diff_with_directory_scope_only_packs_changed_files() {
    let dir = TempDirGuard::new("pack_diff_dir_scope");
    for i in 0..4 {
        dir.write(
            &format!("src/aaa_unchanged_{i}.ts"),
            &format!("export const unchanged_{i} = {i};\n"),
        );
    }
    dir.write(
        "src/zzz_changed.ts",
        "export function changedTarget(): number {\n  return 1;\n}\n",
    );
    dir.write("other/changed_outside.ts", "export const outside = 1;\n");

    run_git(dir.path(), &["init"]);
    run_git(dir.path(), &["config", "user.email", "test@example.com"]);
    run_git(dir.path(), &["config", "user.name", "Test User"]);
    run_git(dir.path(), &["add", "."]);
    run_git(dir.path(), &["commit", "-m", "init"]);

    // Clean repository with `--diff` and `paths: ["."]` must NOT fall back to walking `.`.
    let clean_dot = block_on(run_pack_context_request(
        PackRequest {
            paths: vec![".".to_string()],
            diff: true,
            ..PackRequest::default()
        },
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    ));
    assert!(!clean_dot.is_error, "{}", clean_dot.text);
    assert!(
        clean_dot.text.contains("No packable files matched."),
        "clean diff with paths=[\".\"] must report no matches:\n{}",
        clean_dot.text
    );
    assert!(
        !clean_dot.text.contains("aaa_unchanged"),
        "clean diff must not include unchanged files:\n{}",
        clean_dot.text
    );

    // Dirty repository: modify both `src/zzz_changed.ts` and `other/changed_outside.ts`.
    dir.write(
        "src/zzz_changed.ts",
        "export function changedTarget(): number {\n  return 99;\n}\n",
    );
    dir.write("other/changed_outside.ts", "export const outside = 2;\n");

    // Directory scope `src` with `max_files=1` must only pack `src/zzz_changed.ts`, never
    // evicted by lexicographically earlier unchanged files under `src/`.
    let scoped_dir = block_on(run_pack_context_request(
        PackRequest {
            paths: vec!["src".to_string()],
            diff: true,
            max_files: 1,
            ..PackRequest::default()
        },
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    ));
    assert!(!scoped_dir.is_error, "{}", scoped_dir.text);
    assert!(
        scoped_dir.text.contains("Pack Context: 1/1 files")
            && scoped_dir.text.contains("src/zzz_changed.ts")
            && !scoped_dir.text.contains("aaa_unchanged")
            && !scoped_dir.text.contains("other/changed_outside.ts"),
        "diff with directory scope must only pack changed files inside scope:\n{}",
        scoped_dir.text
    );

    // Explicit file paths under `--diff` must also intersect with git diff instead of forcing
    // unchanged files into candidates.
    let scoped_files = block_on(run_pack_context_request(
        PackRequest {
            paths: vec![
                "src/aaa_unchanged_0.ts".to_string(),
                "src/zzz_changed.ts".to_string(),
            ],
            diff: true,
            max_files: 1,
            ..PackRequest::default()
        },
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    ));
    assert!(!scoped_files.is_error, "{}", scoped_files.text);
    assert!(
        scoped_files.text.contains("Pack Context: 1/1 files")
            && scoped_files.text.contains("src/zzz_changed.ts")
            && !scoped_files.text.contains("aaa_unchanged_0.ts"),
        "diff with explicit file list must only pack changed files:\n{}",
        scoped_files.text
    );
}

#[tokio::test]
async fn pack_tight_limits_prioritize_explicit_files_in_request_order() {
    let dir = TempDirGuard::new("pack_explicit_priority");
    dir.write("package.json", "{}");
    let padding = "x".repeat(120);
    dir.write(
        "src/z.ts",
        &format!("import {{ dep }} from '../lib/dep';\nexport const z = dep + '{padding}';\n"),
    );
    for (path, name) in [("src/y.ts", "y"), ("src/a.ts", "a"), ("lib/dep.ts", "dep")] {
        dir.write(path, &format!("export const {name} = '{padding}';\n"));
    }

    // Directory discovery and the dependency both compete with the caller's z-before-y order.
    let explicit = [("z.ts".to_owned(), 2), ("y.ts".to_owned(), 1)];
    for (max_files, max_chars, shown, reason) in
        [(2, 1024, 2, "max_files"), (4, 720, 1, "output_budget")]
    {
        let args = json!({
            "action": "pack_context", "paths": ["src", "src/z.ts", "src/y.ts"],
            "include": ["src/*.ts"], "from_deps": 1, "line_numbers": false,
            "max_files": max_files, "max_chars": max_chars
        });
        let mut reads = Vec::new();
        let out = crate::with_pack_reads(
            crate::run_analyze(args, dir.path(), ToolRuntimeConfig::default(), analyzer()),
            |path, _, end| {
                reads.push((
                    path.file_name().unwrap().to_string_lossy().into_owned(),
                    end,
                ))
            },
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert!(out.text.chars().count() <= max_chars);
        assert_eq!(reads, explicit[..shown], "{}", out.text);
        assert_eq!(out.structured_content.unwrap()["reasons"], json!([reason]));
        if max_files == 4 {
            for status in [
                "y.ts [omitted] (seed)",
                "a.ts [omitted] (seed)",
                "dep.ts [omitted] (dep:1)",
            ] {
                assert!(out.text.contains(status), "{}", out.text);
            }
        }
    }
}

#[tokio::test]
async fn pack_analyze_reserves_the_prefix_before_accepting_the_last_file() {
    let dir = TempDirGuard::new("pack_prefix");
    dir.write("a.txt", "first");
    dir.write("b.txt", &format!("{}last", "b".repeat(600)));
    let cfg = ToolRuntimeConfig::default();
    let mut args = json!({
        "action": "pack_context", "paths": ["a.txt", "b.txt"], "line_numbers": false
    });
    let full = crate::run_analyze(args.clone(), dir.path(), cfg, analyzer()).await;
    assert!(full.text.contains("b.txt [full]") && full.text.contains("last"));
    // Without the outer prefix both blocks fit, including the tree label reserve.
    let limit = full.text.chars().count() - 1;
    args["max_chars"] = json!(limit);
    let mut reads = Vec::new();
    let out = crate::with_pack_reads(
        crate::run_analyze(args, dir.path(), cfg, analyzer()),
        |_, source, end| reads.push((source.to_owned(), end)),
    )
    .await;
    assert!(out.text.chars().count() <= limit);
    assert!(
        out.text.contains("a.txt [full]") && out.text.contains("b.txt [omitted]"),
        "{}",
        out.text
    );
    assert!(out.text.contains("1 more file(s) omitted by budget"));
    assert_eq!(reads, [(String::from("first"), 1)]);
    assert_eq!(out.structured_content.unwrap()["results_omitted"], true);
}

#[tokio::test]
async fn pack_wire_budget_counts_escaped_bytes_and_visible_numbered_rows() {
    let dir = TempDirGuard::new("pack_wire");
    let source = "row-中文\t\"\\\"\\\n".repeat(200);
    dir.write("dense.txt", &source);
    let cfg = ToolRuntimeConfig::with_inline_max_bytes(1024);
    let mut reads = Vec::new();
    let out = crate::with_pack_reads(
        crate::run_analyze(
            json!({"action":"pack_context", "paths":["dense.txt"], "max_chars":1024}),
            dir.path(),
            cfg,
            analyzer(),
        ),
        |_, original, end| {
            assert_eq!(original, source);
            reads.push(end);
        },
    )
    .await;
    assert_eq!(
        agyrs_core::budget::clamp_tool_output_to_wire_bytes(out.clone(), 1024),
        out
    );
    assert!(out.text.contains("dense.txt [partial]"), "{}", out.text);
    let visible = out.text.matches(" | row-").count();
    assert!((1..200).contains(&visible));
    assert_eq!(reads, [visible]);
    let metadata = out.structured_content.unwrap();
    assert_eq!(metadata["complete"], false);
    assert_eq!(metadata["reasons"], json!(["output_budget"]));
}

#[tokio::test]
async fn pack_partial_excludes_synthetic_markers_and_split_lines_from_reads() {
    let dir = TempDirGuard::new("pack_partial_rows");
    let marker = "... [truncated to fit budget; raise max_chars or read by line range]";
    let head = "a".repeat(300);
    let tail = "界".repeat(900);
    for (body, expected) in [
        (format!("{head}\n{marker}\n{tail}"), vec![1]),
        (tail, vec![]),
    ] {
        dir.write("a.txt", &body);
        let mut reads = Vec::new();
        let out = crate::with_pack_reads(
            crate::run_analyze(
                json!({"action":"pack_context", "paths":["a.txt"], "line_numbers":false, "max_chars":600}),
                dir.path(),
                ToolRuntimeConfig::default(),
                analyzer(),
            ),
            |_, _, end| reads.push(end),
        )
        .await;
        assert!(out.text.contains("a.txt [partial]"), "{}", out.text);
        assert_eq!(out.text.matches(marker).count(), 1);
        assert_eq!(reads, expected, "{}", out.text);
    }
}

#[tokio::test]
async fn pack_fences_follow_visible_source_and_preserve_read_ranges() {
    let dir = TempDirGuard::new("pack_fences");
    let markdown = "中文\n```rust\nfn demo() {}\n```\n  `````\t\n尾行";
    dir.write("a.md", markdown);
    dir.write("b.txt", "plain");
    let mut reads = Vec::new();
    let out = crate::with_pack_reads(
        crate::run_analyze(
            json!({"action":"pack_context", "paths":["a.md", "b.txt"], "line_numbers":false}),
            dir.path(),
            ToolRuntimeConfig::default(),
            analyzer(),
        ),
        |_, source, end| reads.push((source.to_owned(), end)),
    )
    .await;
    assert!(
        out.text
            .contains(&format!("\n``````markdown\n{markdown}\n``````\n")),
        "{}",
        out.text
    );
    assert!(out.text.ends_with("\n```\nplain\n```\n"), "{}", out.text);
    assert_eq!(reads, [(markdown.to_owned(), 6), ("plain".to_owned(), 1)]);

    for (source, expected) in [
        (format!("{markdown}\n{}", "`".repeat(900)), vec![6]),
        (format!("`````{}", "界".repeat(900)), vec![]),
        ("`".repeat(900), vec![]),
    ] {
        dir.write("a.md", &source);
        let mut reads = Vec::new();
        let out = crate::with_pack_reads(
            crate::run_analyze(
                json!({"action":"pack_context", "paths":["a.md"], "line_numbers":false, "max_chars":600}),
                dir.path(),
                ToolRuntimeConfig::default(),
                analyzer(),
            ),
            |_, original, end| {
                assert_eq!(original, source);
                reads.push(end);
            },
        )
        .await;
        assert!(out.text.chars().count() <= 600);
        assert!(out.text.contains("a.md [partial]"), "{}", out.text);
        let (prefix, body) = out.text.split_once("markdown\n").unwrap();
        let fence = prefix.lines().last().unwrap();
        assert!(
            fence.len() >= 6 && body.ends_with(&format!("\n{fence}\n")),
            "{}",
            out.text
        );
        let (visible, _) = body.split_once("\n... [truncated").unwrap();
        assert!(!visible.is_empty() && source.starts_with(visible));
        assert!(!visible.contains(fence));
        assert_eq!(reads, expected, "{}", out.text);
    }
}

fn arb_unicode_body() -> impl Strategy<Value = String> {
    proptest::collection::vec(
        prop_oneof![
            Just("fn demo() { let x = 1; }\n".to_string()),
            Just("中文注释内容🚀✨\n".to_string()),
            Just("const label = \"你好🌍测试\";\n".to_string()),
            any::<String>(),
        ],
        0..6,
    )
    .prop_map(|parts| parts.concat())
}

fn arb_extreme_dual_budget() -> impl Strategy<Value = DualBudget> {
    prop_oneof![
        Just(DualBudget::new(0, 0)),
        Just(DualBudget::new(0, 64)),
        Just(DualBudget::new(64, 0)),
        (1usize..=64, 1usize..=64).prop_map(|(c, b)| DualBudget::new(c, b)),
        (8usize..=120, 200usize..=1200).prop_map(|(c, b)| DualBudget::new(c, b)),
        (200usize..=1200, 8usize..=120).prop_map(|(c, b)| DualBudget::new(c, b)),
        (120usize..=1600, 120usize..=1600).prop_map(|(c, b)| DualBudget::new(c, b)),
    ]
}

proptest! {
    #[test]
    fn prop_render_pack_context_respects_extreme_dual_budgets(
        bodies in proptest::collection::vec(arb_unicode_body(), 0..5),
        skipped_count in 0usize..4,
        mode_idx in 0usize..3,
        scan_truncated in any::<bool>(),
        files_capped in any::<bool>(),
        graph_scanned in prop::option::of(0usize..500),
        budget in arb_extreme_dual_budget(),
    ) {
        let files: Vec<PackedFile> = bodies
            .into_iter()
            .enumerate()
            .map(|(idx, body)| PackedFile {
                rel_path: format!("src/模块_{idx}/file_{idx}.rs"),
                origin: if idx == 0 { PackOrigin::Seed } else { PackOrigin::Dep(idx) },
                lang_fence: "rust",
                skeletonized: idx % 2 == 1,
                lines: if body.is_empty() { 0 } else { body.split('\n').count() },
                bytes: body.len(),
                tokens_est: body.len() / 4 + 1,
                body,
                fallback_skeleton: None,
            })
            .collect();
        let skipped: Vec<SkippedFile> = (0..skipped_count)
            .map(|i| SkippedFile {
                rel_path: format!("skip/文件_{i}.lock"),
                reason: "lockfile",
            })
            .collect();
        let compress = match mode_idx {
            0 => PackCompressMode::None,
            1 => PackCompressMode::Deps,
            _ => PackCompressMode::Skeleton,
        };
        let result = CollectResult {
            total_candidates: files.len() + skipped.len(),
            files,
            skipped,
            missing_grammars: Default::default(),
            graph_scanned_files: graph_scanned,
            scan_truncated,
            files_capped,
        };

        let out = render_pack_context(&result, compress, budget).text;
        prop_assert!(
            out.chars().count() <= budget.chars && out.len() <= budget.bytes,
            "budget violated: chars={} > {} or bytes={} > {}",
            out.chars().count(),
            budget.chars,
            out.len(),
            budget.bytes
        );
    }
}

#[test]
fn pack_accepts_half_mib_and_reports_larger_files() {
    let dir = TempDirGuard::new("pack_half_mib");
    dir.write("limit.txt", &"a".repeat(512 * 1024));
    dir.write("large.txt", &"b".repeat(512 * 1024 + 1));
    let out = block_on(run_pack_context_request(
        PackRequest {
            paths: vec!["limit.txt".into(), "large.txt".into()],
            ..PackRequest::default()
        },
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    ));
    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.contains("limit.txt"));
    assert!(out.text.contains("exceeds 512 KiB limit"));
}

#[test]
fn pack_budget_fallback_avoids_zero_files_and_skeleton_filters_exported() {
    let dir = TempDirGuard::new("pack_budget_fallback");
    let mut big_rs = String::from("pub fn api_entry(x: i32) -> i32 {\n    let mut sum = x;\n");
    for i in 0..180 {
        big_rs.push_str(&format!("    sum += {i};\n"));
    }
    big_rs.push_str("    sum\n}\n\nfn private_helper() -> i32 { 1 }\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() { assert_eq!(1, 1); }\n}\n");
    dir.write("src/a_big.rs", &big_rs);
    dir.write("src/b_small.rs", "pub fn tiny_ok() -> bool { true }\n");

    let tight_cfg = ToolRuntimeConfig {
        inline_max_bytes: 2_600,
        ..ToolRuntimeConfig::default()
    };
    let out = block_on(run_pack_context_request(
        PackRequest {
            paths: vec!["src".to_string()],
            compress: PackCompressMode::None,
            ..PackRequest::default()
        },
        dir.path(),
        tight_cfg,
        analyzer(),
    ));
    assert!(!out.is_error, "{}", out.text);
    assert!(
        out.text.contains("Pack Context: 2/2 files"),
        "big file should degrade to skeleton and include small sibling:\n{}",
        out.text
    );
    assert!(
        out.text.contains("skeleton (budget fallback)"),
        "expected budget fallback marker:\n{}",
        out.text
    );
    assert!(out.text.contains("a_big.rs [skeleton]"), "{}", out.text);
    assert!(out.text.contains("b_small.rs [full]"), "{}", out.text);
    assert!(out.text.contains("pub fn tiny_ok()"), "{}", out.text);

    // Non-AST oversized first file still emits truncated head rather than 0/N files, and second fits.
    let mut huge_md = String::from("# Big Doc\n");
    for i in 0..300 {
        huge_md.push_str(&format!("line {i}: padding text for budget test.\n"));
    }
    dir.write("docs/a_huge.md", &huge_md);
    dir.write("docs/b_short.md", "# Short\nhello\n");
    let md_out = block_on(run_pack_context_request(
        PackRequest {
            paths: vec!["docs".to_string()],
            compress: PackCompressMode::Skeleton,
            ..PackRequest::default()
        },
        dir.path(),
        tight_cfg,
        analyzer(),
    ));
    assert!(!md_out.is_error, "{}", md_out.text);
    assert!(
        !md_out.text.contains("Pack Context: 0/"),
        "must not abort with 0 files:\n{}",
        md_out.text
    );

    // Skeleton mode filters private + #[cfg(test)] when exported symbols exist, and omits --compress hint when already Skeleton.
    let skel_out = block_on(run_pack_context_request(
        PackRequest {
            paths: vec!["src/a_big.rs".to_string()],
            compress: PackCompressMode::Skeleton,
            ..PackRequest::default()
        },
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    ));
    assert!(!skel_out.is_error, "{}", skel_out.text);
    assert!(
        skel_out.text.contains("pub fn api_entry"),
        "{}",
        skel_out.text
    );
    assert!(
        !skel_out.text.contains("private_helper") && !skel_out.text.contains("mod tests"),
        "skeleton must omit private/test symbols when exported items exist:\n{}",
        skel_out.text
    );

    let omitted_skel = render_pack_context(
        &CollectResult {
            files: vec![
                PackedFile {
                    rel_path: "src/a.rs".into(),
                    origin: PackOrigin::Seed,
                    lang_fence: "rust",
                    skeletonized: true,
                    body: "pub fn a() {}\n".repeat(40),
                    fallback_skeleton: None,
                    lines: 40,
                    bytes: 560,
                    tokens_est: 140,
                },
                PackedFile {
                    rel_path: "src/b.rs".into(),
                    origin: PackOrigin::Seed,
                    lang_fence: "rust",
                    skeletonized: true,
                    body: "pub fn b() {}\n".repeat(80),
                    fallback_skeleton: None,
                    lines: 80,
                    bytes: 1120,
                    tokens_est: 280,
                },
            ],
            skipped: Vec::new(),
            total_candidates: 2,
            missing_grammars: Default::default(),
            graph_scanned_files: None,
            scan_truncated: false,
            files_capped: false,
        },
        PackCompressMode::Skeleton,
        DualBudget::new(900, 900),
    )
    .text;
    assert!(
        omitted_skel.contains("raise max_chars")
            && !omitted_skel.contains("set compress")
            && !omitted_skel.contains("--max-bytes")
            && !omitted_skel.contains("--out"),
        "unexpected skeleton omission hint:\n{omitted_skel}"
    );

    // Regression: when middle huge file is skipped and final file fills right up to budget,
    // reserve must account for the already-skipped file so omission footer is never dropped.
    let small_a = "pub fn a() {}\n".repeat(4);
    let huge_b = "pub fn b() {}\n".repeat(90);
    let small_c = "pub fn c() {}\n".repeat(4);
    let skipped_mid_res = CollectResult {
        files: vec![
            PackedFile {
                rel_path: "src/a.rs".into(),
                origin: PackOrigin::Seed,
                lang_fence: "rust",
                skeletonized: false,
                body: small_a.clone(),
                fallback_skeleton: None,
                lines: 4,
                bytes: small_a.len(),
                tokens_est: 14,
            },
            PackedFile {
                rel_path: "src/b.rs".into(),
                origin: PackOrigin::Seed,
                lang_fence: "rust",
                skeletonized: false,
                body: huge_b.clone(),
                fallback_skeleton: None,
                lines: 90,
                bytes: huge_b.len(),
                tokens_est: 315,
            },
            PackedFile {
                rel_path: "src/c.rs".into(),
                origin: PackOrigin::Seed,
                lang_fence: "rust",
                skeletonized: false,
                body: small_c.clone(),
                fallback_skeleton: None,
                lines: 4,
                bytes: small_c.len(),
                tokens_est: 14,
            },
        ],
        skipped: Vec::new(),
        total_candidates: 3,
        missing_grammars: Default::default(),
        graph_scanned_files: None,
        scan_truncated: false,
        files_capped: false,
    };
    let mut saw_one = false;
    let mut saw_two = false;
    for cap in (260..=560).step_by(8) {
        let mid_out = render_pack_context(
            &skipped_mid_res,
            PackCompressMode::None,
            DualBudget::new(cap, cap),
        )
        .text;
        if mid_out.contains("Pack Context: 1/3 files") {
            saw_one = true;
            assert!(
                mid_out.contains("more file(s) omitted"),
                "cap={cap}: omission footer dropped on 1/3 files:\n{mid_out}"
            );
        } else if mid_out.contains("Pack Context: 2/3 files") {
            saw_two = true;
            assert!(
                mid_out.contains("more file(s) omitted"),
                "cap={cap}: omission footer dropped on 2/3 files:\n{mid_out}"
            );
        }
    }
    assert!(
        saw_one && saw_two,
        "expected cap sweep to hit both 1/3 and 2/3 files (saw_one={saw_one}, saw_two={saw_two})"
    );
}

#[test]
fn pack_tight_budget_caps_tree_and_never_starves_files() {
    let dir = TempDirGuard::new("pack_tight_tree_budget");
    for i in 0..32 {
        dir.write(
            &format!("src/domain/service/mod_{i:02}.rs"),
            &format!("pub fn service_fn_{i:02}(x: i32) -> i32 {{\n    x + {i}\n}}\n"),
        );
    }

    let out = block_on(run_pack_context_request(
        PackRequest {
            paths: vec!["src".to_string()],
            max_chars: Some(2_000),
            ..PackRequest::default()
        },
        dir.path(),
        ToolRuntimeConfig {
            inline_max_bytes: 2_000,
            ..ToolRuntimeConfig::default()
        },
        analyzer(),
    ));
    assert!(!out.is_error, "{}", out.text);
    assert!(
        out.text.chars().count() <= 2_000 && out.text.len() <= 2_000,
        "output exceeded 2000 budget (chars={}, bytes={})",
        out.text.chars().count(),
        out.text.len()
    );
    assert!(
        out.text.contains("omitted under tight budget"),
        "expected oversized tree to fall back to compact summary:\n{}",
        out.text
    );
    assert!(
        !out.text.contains("Pack Context: 0/"),
        "tight budget tree must never starve files to 0/N:\n{}",
        out.text
    );
    assert!(
        out.text.contains("## src/domain/service/"),
        "expected at least one file block rendered:\n{}",
        out.text
    );

    // Skipped section must also respect MIN_BODY_RESERVE so skipped entries cannot starve bodies.
    let files: Vec<PackedFile> = (0..30)
        .map(|i| PackedFile {
            rel_path: format!("src/pkg/item_{i:02}.rs"),
            origin: PackOrigin::Seed,
            lang_fence: "rust",
            skeletonized: false,
            body: format!("pub fn item_{i:02}() -> i32 {{ {i} }}\n"),
            fallback_skeleton: None,
            lines: 1,
            bytes: 34,
            tokens_est: 9,
        })
        .collect();
    let skipped: Vec<SkippedFile> = (0..10)
        .map(|i| SkippedFile {
            rel_path: format!("assets/very_long_skipped_archive_entry_{i:02}.bin"),
            reason: "binary or unreadable",
        })
        .collect();
    let rendered = render_pack_context(
        &CollectResult {
            total_candidates: 40,
            files,
            skipped,
            missing_grammars: Default::default(),
            graph_scanned_files: None,
            scan_truncated: false,
            files_capped: false,
        },
        PackCompressMode::None,
        DualBudget::new(600, 600),
    )
    .text;
    assert!(
        !rendered.contains("Pack Context: 0/") && rendered.contains("## src/pkg/"),
        "skipped section must not starve files under 600-char budget:\n{rendered}"
    );
}

#[test]
fn pack_small_rust_file_degrades_to_fallback_skeleton_under_tight_budget() {
    let dir = TempDirGuard::new("pack_small_fallback_skeleton");
    let make_medium_rs = |name: &str| {
        format!(
            "pub fn {name}(input: i32) -> i32 {{\n\
             \x20   let step_one = input.saturating_mul(3);\n\
             \x20   let step_two = step_one.saturating_add(17);\n\
             \x20   let step_three = step_two.wrapping_mul(5);\n\
             \x20   let step_four = step_three.saturating_sub(9);\n\
             \x20   let step_five = step_four ^ 0x5a;\n\
             \x20   let step_six = step_five.saturating_add(11);\n\
             \x20   let step_seven = step_six.saturating_mul(2);\n\
             \x20   let step_eight = step_seven.saturating_sub(4);\n\
             \x20   let step_nine = step_eight.saturating_add(19);\n\
             \x20   let step_ten = step_nine.saturating_mul(3);\n\
             \x20   step_ten\n\
             }}\n"
        )
    };

    let medium_a = make_medium_rs("compute_alpha");
    let medium_b = make_medium_rs("compute_beta");
    assert!(
        medium_a.len() > 400 && medium_a.len() < 800,
        "expected ~500-700B medium Rust fixture, got {}",
        medium_a.len()
    );
    dir.write("src/a_first.rs", "pub fn tiny_seed() -> i32 { 1 }\n");
    dir.write("src/b_medium.rs", &medium_a);
    dir.write("src/c_medium.rs", &medium_b);

    let out = block_on(run_pack_context_request(
        PackRequest {
            paths: vec!["src".to_string()],
            compress: PackCompressMode::None,
            max_chars: Some(1_024),
            ..PackRequest::default()
        },
        dir.path(),
        ToolRuntimeConfig {
            inline_max_bytes: 1_024,
            ..ToolRuntimeConfig::default()
        },
        analyzer(),
    ));
    assert!(!out.is_error, "{}", out.text);
    assert!(
        out.text.contains("Pack Context: 3/3 files"),
        "expected ~600-700B Rust siblings to degrade to fallback skeletons instead of omission:\n{}",
        out.text
    );
    assert!(
        out.text
            .contains("src/b_medium.rs [seed, skeleton (budget fallback)")
            && out
                .text
                .contains("src/c_medium.rs [seed, skeleton (budget fallback)"),
        "expected skeleton (budget fallback) markers on medium files:\n{}",
        out.text
    );
    assert!(
        out.text.contains("compute_alpha") && out.text.contains("compute_beta"),
        "fallback skeletons should retain exported signatures:\n{}",
        out.text
    );
}
