use super::{TempDirGuard, run_git_sync};
use crate::diff_impact::MAX_DIFF_IMPACT_PATHS;
use crate::diff_impact::callers::{CallerMatchKind, CallerSource, CallerTarget, scan_callers};
use crate::diff_impact::diff_parse::{FileDiffStatus, parse_unified_diff};
use crate::diff_impact::git::{
    BaseRefSpec, ContentSource, fetch_file_content, validate_git_base_ref,
};
use crate::diff_impact::signature::extract_signature_fingerprint;
use crate::{DiffImpactRequest, run_diff_impact, run_diff_impact_request};
use agyrs_core::{AstAnalyzer, NoiseSpan, NoopAstAnalyzer, OutlineSymbol, ToolRuntimeConfig};
use agyrs_outline::TreeSitterAstAnalyzer;
use serde_json::json;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[test]
fn validates_git_base_refs_and_blocks_flag_injection() {
    assert_eq!(
        validate_git_base_ref("HEAD~1").expect("valid single ref"),
        BaseRefSpec::Single("HEAD~1".to_string())
    );
    assert_eq!(
        validate_git_base_ref("origin/main").expect("valid remote ref"),
        BaseRefSpec::Single("origin/main".to_string())
    );
    assert_eq!(
        validate_git_base_ref("HEAD@{1}").expect("valid reflog ref"),
        BaseRefSpec::Single("HEAD@{1}".to_string())
    );
    assert_eq!(
        validate_git_base_ref("main...HEAD").expect("valid 3-dot range"),
        BaseRefSpec::ThreeDot {
            raw: "main...HEAD".to_string(),
            left: "main".to_string(),
            right: "HEAD".to_string(),
        }
    );
    assert_eq!(
        validate_git_base_ref("v1.0..v2.0").expect("valid 2-dot range"),
        BaseRefSpec::TwoDot {
            raw: "v1.0..v2.0".to_string(),
            left: "v1.0".to_string(),
            right: "v2.0".to_string(),
        }
    );

    let hostile = [
        "",
        "   ",
        "..",
        "...",
        "--exec=calc",
        "--output=/tmp/x",
        "-p",
        "HEAD..--output=/tmp/x",
        "HEAD...--ext-diff",
        "--left..HEAD",
        "--left...HEAD",
    ];
    for bad in hostile {
        assert!(
            validate_git_base_ref(bad).is_err(),
            "expected hostile base ref to be rejected: {bad:?}"
        );
    }
}

#[test]
fn parses_unified_diff_statuses_ranges_and_counts() {
    let raw = "\
diff --git a/src/lib.rs b/src/lib.rs
index 1111111..2222222 100644
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,2 +1,3 @@
-pub fn calc(a: i32) -> i32 {
-    a + 1
+pub fn calc(a: i32, b: i32) -> i32 {
+    let sum = a + b;
+    sum
diff --git a/src/new_file.rs b/src/new_file.rs
new file mode 100644
--- /dev/null
+++ b/src/new_file.rs
@@ -0,0 +1,2 @@
+pub fn hello() {}
+pub fn world() {}
diff --git a/src/old name.rs b/src/new name.rs
similarity index 100%
rename from src/old name.rs
rename to src/new name.rs
diff --git a/assets/logo.png b/assets/logo.png
Binary files a/assets/logo.png and b/assets/logo.png differ
";

    let files = parse_unified_diff(raw);
    assert_eq!(files.len(), 4);
    assert_eq!(files[0].status, FileDiffStatus::Modified);
    assert_eq!(files[0].new_path, "src/lib.rs");
    assert_eq!((files[0].added_lines, files[0].removed_lines), (3, 2));
    assert_eq!(files[0].old_ranges.len(), 1);
    assert_eq!(
        (files[0].old_ranges[0].start, files[0].old_ranges[0].end),
        (1, 2)
    );
    assert_eq!(
        (files[0].new_ranges[0].start, files[0].new_ranges[0].end),
        (1, 3)
    );

    assert_eq!(files[1].status, FileDiffStatus::Added);
    assert_eq!(files[1].new_path, "src/new_file.rs");
    assert_eq!(files[1].added_lines, 2);

    assert_eq!(files[2].status, FileDiffStatus::Renamed);
    assert_eq!(files[2].old_path, "src/old name.rs");
    assert_eq!(files[2].new_path, "src/new name.rs");
    assert!(files[3].is_binary);

    // Octal UTF-8 escapes ("中文.rs") and mixed quoting (`a/plain "b/quoted \"name\".rs"`)
    let quoted_raw = "\
diff --git a/plain.rs \"b/\\344\\270\\255\\346\\226\\207 \\\"name\\\".rs\"
@@ -1,1 +1,1 @@
-fn a() {}
+fn b() {}
";
    let quoted_files = parse_unified_diff(quoted_raw);
    assert_eq!(quoted_files.len(), 1);
    assert_eq!(quoted_files[0].old_path, "plain.rs");
    assert_eq!(quoted_files[0].new_path, "中文 \"name\".rs");
}

#[test]
fn extracts_normalized_signature_fingerprints_across_languages() {
    let rust_single = [
        "#[inline]",
        "pub fn calc(a: i32, b: i32) -> i32 {",
        "    a + b",
        "}",
    ];
    let rust_multi = [
        "#[allow(dead_code)]",
        "pub fn calc(",
        "    a: i32, // first",
        "    b: i32",
        ") -> i32 {",
        "    a + b",
        "}",
    ];
    let (sig_s, end_s) = extract_signature_fingerprint(&rust_single, 1, 4);
    let (sig_m, end_m) = extract_signature_fingerprint(&rust_multi, 1, 7);
    assert_eq!(sig_s, "pub fn calc(a: i32, b: i32) -> i32");
    assert_eq!(sig_s, sig_m);
    assert_eq!((end_s, end_m), (2, 5));

    let ts_destructured = [
        "export function render({ title, count }: Props): string {",
        "  return title;",
        "}",
    ];
    let (ts_sig, _) = extract_signature_fingerprint(&ts_destructured, 1, 3);
    assert_eq!(
        ts_sig,
        "export function render({ title, count }: Props): string"
    );

    let py_decorated = [
        "@staticmethod",
        "def compute(x: int, y: int) -> int: # doc",
        "    return x + y",
    ];
    let (py_sig, _) = extract_signature_fingerprint(&py_decorated, 1, 3);
    assert_eq!(py_sig, "def compute(x: int, y: int) -> int:");
}

#[tokio::test]
async fn diff_impact_detects_sig_changes_add_remove_callers_staged_and_rejects_hostile_base() {
    let dir = TempDirGuard::new("diff-impact");
    run_git_sync(dir.path(), &["init"]);

    dir.write(
        "src/math.rs",
        "pub fn calc(a: i32) -> i32 {\n    a * 2\n}\n\npub fn legacy_helper(x: i32) -> i32 {\n    x + 1\n}\n\npub fn stable_body(x: i32) -> i32 {\n    x + 10\n}\n",
    );
    dir.write(
        "src/caller.rs",
        "use crate::math::calc;\n\n// Mentioning calc in a comment must be ignored by caller scan\npub fn run_flow() -> i32 {\n    let note = \"calc inside string literal must be ignored\";\n    let _ = note;\n    calc(21)\n}\n",
    );
    dir.write(
        "src/util.ts",
        "export function formatPrice(amount: number): string {\n  return `$${amount}`;\n}\n",
    );
    dir.write(
        "src/consumer.ts",
        "import { formatPrice } from './util';\n// formatPrice mentioned in comment must be ignored\nexport function renderBill(): string {\n  return formatPrice(99);\n}\n",
    );

    run_git_sync(dir.path(), &["add", "."]);
    run_git_sync(dir.path(), &["commit", "-m", "initial commit"]);

    dir.write(
        "src/math.rs",
        "pub fn calc(a: i32, b: i32) -> i32 {\n    a * b\n}\n\npub fn added_fn(v: i32) -> i32 {\n    v * 3\n}\n\npub fn stable_body(x: i32) -> i32 {\n    x + 20\n}\n",
    );
    dir.write(
        "src/util.ts",
        "export function formatPrice(amount: number, currency: string): string {\n  return `${currency}${amount}`;\n}\n",
    );

    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);
    let out = run_diff_impact(
        json!({ "with_callers": true }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    for expected in [
        "fn calc [SIG CHANGED]",
        "before: pub fn calc(a: i32) -> i32",
        "after:  pub fn calc(a: i32, b: i32) -> i32",
        "+ fn added_fn",
        "- fn legacy_helper",
        "fn stable_body [body]",
        "formatPrice [SIG CHANGED]",
        "## Impacted Callers",
        "src/caller.rs:7: calc(21)",
        "src/consumer.ts:4: return formatPrice(99);",
    ] {
        assert!(
            out.text.contains(expected),
            "missing {expected:?} in:\n{}",
            out.text
        );
    }
    for filtered in ["src/caller.rs:3:", "src/caller.rs:5:", "src/consumer.ts:2:"] {
        assert!(
            !out.text.contains(filtered),
            "noise {filtered:?} leaked:\n{}",
            out.text
        );
    }

    // Stage only src/math.rs and verify `staged: true` scopes exclusively to staged changes.
    run_git_sync(dir.path(), &["add", "src/math.rs"]);
    let staged_out = run_diff_impact(
        json!({ "staged": true, "with_callers": false }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!staged_out.is_error, "staged error: {}", staged_out.text);
    assert!(staged_out.text.contains("scope: staged"));
    assert!(staged_out.text.contains("src/math.rs"));
    assert!(staged_out.text.contains("fn calc [SIG CHANGED]"));
    assert!(!staged_out.text.contains("src/util.ts"));
    assert!(!staged_out.text.contains("## Impacted Callers"));

    // Verify hostile `base` and invalid staged range are rejected.
    for payload in [
        json!({ "base": "--exec=calc" }),
        json!({ "staged": true, "base": "HEAD~1..HEAD" }),
    ] {
        let res = run_diff_impact(
            payload,
            dir.path(),
            ToolRuntimeConfig::default(),
            Arc::clone(&analyzer),
        )
        .await;
        assert!(res.is_error, "expected error, got: {}", res.text);
    }
}

#[tokio::test]
async fn diff_impact_skips_lockfiles_and_filters_doc_config_from_caller_scans() {
    let dir = TempDirGuard::new("diff-impact-noise-filter");
    run_git_sync(dir.path(), &["init"]);

    dir.write(
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n\n[dependencies]\nalpha = \"1.0\"\n",
    );
    dir.write(
        "Cargo.lock",
        "[[package]]\nname = \"alpha\"\nversion = \"1.0.0\"\ndependencies = [\n \"beta\",\n]\n",
    );
    dir.write(
        "README.md",
        "# Demo\n\n## Usage Guide\nCall `compute_score` for scoring.\n",
    );
    dir.write(
        "src/core.rs",
        "pub fn compute_score(x: i32) -> i32 {\n    x * 2\n}\n",
    );
    dir.write(
        "src/app.rs",
        "use crate::core::compute_score;\npub fn run() -> i32 {\n    compute_score(10)\n}\n",
    );

    run_git_sync(dir.path(), &["add", "."]);
    run_git_sync(dir.path(), &["commit", "-m", "initial"]);

    dir.write(
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n\n[dependencies]\nalpha = \"1.1\"\nbeta = \"2.0\"\n",
    );
    dir.write(
        "Cargo.lock",
        "[[package]]\nname = \"alpha\"\nversion = \"1.1.0\"\ndependencies = [\n \"beta\",\n \"gamma\",\n]\n",
    );
    dir.write(
        "README.md",
        "# Demo\n\n## Updated Reference\nStill mentions `compute_score` in docs.\n",
    );
    dir.write(
        "src/core.rs",
        "pub fn compute_score(x: i32, weight: i32) -> i32 {\n    x * weight\n}\n",
    );

    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);
    let out = run_diff_impact(
        json!({ "with_callers": true }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    // Common lockfiles are excluded upfront via git pathspec unless explicitly requested.
    assert!(
        !out.text.contains("Cargo.lock") && !out.text.contains("array-table package"),
        "expected Cargo.lock to be excluded upfront from default diff_impact, got:\n{}",
        out.text
    );

    // Explicit lockfile path still hits the post-parse fallback and reports `skipped: lockfile`.
    let explicit_lock = run_diff_impact(
        json!({ "paths": ["Cargo.lock"], "with_callers": false }),
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(
        !explicit_lock.is_error,
        "unexpected explicit lockfile error: {}",
        explicit_lock.text
    );
    assert!(
        explicit_lock.text.contains("Cargo.lock (Modified,")
            && explicit_lock.text.contains("skipped: lockfile"),
        "expected explicit Cargo.lock to be skipped cleanly as lockfile, got:\n{}",
        explicit_lock.text
    );

    let callers_section = out
        .text
        .split("## Impacted Callers")
        .nth(1)
        .unwrap_or_default();
    assert!(
        callers_section.contains("### compute_score (2 callers)")
            && callers_section.contains("src/app.rs:1: use crate::core::compute_score;")
            && callers_section.contains("src/app.rs:3: compute_score(10)"),
        "expected real code callers for compute_score, got:\n{}",
        out.text
    );
    for noise in [
        "### package",
        "### name",
        "### dependencies",
        "### Guide",
        "README.md",
        "Cargo.lock",
    ] {
        assert!(
            !callers_section.contains(noise),
            "noise `{noise}` leaked:\n{}",
            out.text
        );
    }
}

#[tokio::test]
async fn diff_impact_request_enforces_constraints_and_runs_typed_request() {
    let dir = TempDirGuard::new("diff-impact-typed-req");
    run_git_sync(dir.path(), &["init"]);
    dir.write("src/lib.rs", "pub fn alpha() -> i32 { 1 }\n");
    run_git_sync(dir.path(), &["add", "."]);
    run_git_sync(dir.path(), &["commit", "-m", "init"]);

    let cfg = ToolRuntimeConfig::default();
    let noop: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(NoopAstAnalyzer);

    // Direct typed requests must enforce all security and limit boundaries without JSON parsing.
    let bad_base = run_diff_impact_request(
        DiffImpactRequest {
            base: Some("--exec=calc".to_string()),
            ..Default::default()
        },
        dir.path(),
        cfg,
        Arc::clone(&noop),
    )
    .await;
    assert!(bad_base.is_error);

    let bad_staged_range = run_diff_impact_request(
        DiffImpactRequest {
            base: Some("HEAD~1..HEAD".to_string()),
            staged: true,
            ..Default::default()
        },
        dir.path(),
        cfg,
        Arc::clone(&noop),
    )
    .await;
    assert!(bad_staged_range.is_error);

    let too_many_paths = run_diff_impact_request(
        DiffImpactRequest {
            paths: (0..=MAX_DIFF_IMPACT_PATHS)
                .map(|i| format!("f{i}.rs"))
                .collect(),
            ..Default::default()
        },
        dir.path(),
        cfg,
        Arc::clone(&noop),
    )
    .await;
    assert!(too_many_paths.is_error && too_many_paths.text.contains("limit exceeded"));

    let clean = run_diff_impact_request(DiffImpactRequest::default(), dir.path(), cfg, noop).await;
    assert!(!clean.is_error, "unexpected error: {}", clean.text);
    assert!(clean.text.contains("No git diff changes detected."));
}

#[tokio::test]
async fn diff_impact_allows_dash_prefixed_paths() {
    let dir = TempDirGuard::new("diff-impact-dash-paths");
    run_git_sync(dir.path(), &["init"]);
    dir.write("-feature/mod.rs", "pub fn calc(a: i32) -> i32 { a + 1 }\n");
    run_git_sync(dir.path(), &["add", "--", "-feature/mod.rs"]);
    run_git_sync(dir.path(), &["commit", "-m", "initial"]);

    dir.write(
        "-feature/mod.rs",
        "pub fn calc(a: i32, b: i32) -> i32 { a + b }\n",
    );

    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);
    let out = run_diff_impact(
        json!({ "paths": ["-feature/mod.rs"], "with_callers": false }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!out.is_error, "unexpected error: {}", out.text);
    assert!(out.text.contains("-feature/mod.rs"), "{}", out.text);
    assert!(out.text.contains("fn calc [SIG CHANGED]"), "{}", out.text);

    // Unmatched flag-like pathspec passes safely after `--` without flag injection or error.
    let unmatched = run_diff_impact(
        json!({ "paths": ["--ext-diff"], "with_callers": false }),
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(!unmatched.is_error, "unexpected error: {}", unmatched.text);
    assert!(
        unmatched.text.contains("No git diff changes detected."),
        "{}",
        unmatched.text
    );
}

#[tokio::test]
async fn fetch_file_content_reports_errors_instead_of_swallowing() {
    let dir = TempDirGuard::new("diff-impact-fetch-err");
    run_git_sync(dir.path(), &["init"]);
    dir.write("src/ok.rs", "pub fn ok() {}\n");
    run_git_sync(dir.path(), &["add", "."]);
    run_git_sync(dir.path(), &["commit", "-m", "initial"]);

    let deadline = Instant::now() + Duration::from_secs(10);

    let bad_ref = fetch_file_content(
        dir.path(),
        &ContentSource::GitRef("nonexistent-ref-xyz".to_string()),
        "src/ok.rs",
        deadline,
    )
    .await;
    assert!(
        bad_ref.is_err(),
        "expected Err for missing git ref blob, got: {bad_ref:?}"
    );

    let missing_blob = fetch_file_content(
        dir.path(),
        &ContentSource::GitRef("HEAD".to_string()),
        "src/does_not_exist.rs",
        deadline,
    )
    .await;
    assert!(
        missing_blob.is_err(),
        "expected Err for missing path in HEAD blob, got: {missing_blob:?}"
    );

    let good_blob = fetch_file_content(
        dir.path(),
        &ContentSource::GitRef("HEAD".to_string()),
        "src/ok.rs",
        deadline,
    )
    .await;
    assert_eq!(
        good_blob.expect("valid blob").as_deref(),
        Some("pub fn ok() {}\n")
    );

    let not_found = fetch_file_content(
        dir.path(),
        &ContentSource::Worktree,
        "src/absent.rs",
        deadline,
    )
    .await;
    assert_eq!(not_found.expect("not found is Ok(None)"), None);

    let bad_utf16_path = dir.path().join("src/corrupt_utf16.rs");
    std::fs::write(&bad_utf16_path, [0xFFu8, 0xFE, 0x41]).expect("write corrupt utf16");
    let decode_err = fetch_file_content(
        dir.path(),
        &ContentSource::Worktree,
        "src/corrupt_utf16.rs",
        deadline,
    )
    .await;
    assert!(
        decode_err.is_err(),
        "expected Err for corrupt UTF-16 worktree file, got: {decode_err:?}"
    );

    let binary_path = dir.path().join("src/binary.rs");
    std::fs::write(&binary_path, [0x00u8, 0x01, 0x02]).expect("write binary");
    let binary_err = fetch_file_content(
        dir.path(),
        &ContentSource::Worktree,
        "src/binary.rs",
        deadline,
    )
    .await;
    assert_eq!(binary_err, Err("binary file".to_string()));
}

#[test]
fn task_context_call_scan_caches_enclosing_symbols_with_imports_and_noise() {
    use agyrs_core::AstBundleRequest;
    use agyrs_core::workspace::{FileFingerprint, WorkspaceEngine};

    let dir = TempDirGuard::new("caller-symbol-bundle");
    dir.write("src/user.rs", "pub fn caller() { target_symbol(); }\n");
    let engine = WorkspaceEngine::new_default();
    let result = scan_callers(
        dir.path(),
        &[CallerTarget {
            display_name: "target_symbol".into(),
            bare_name: "target_symbol".into(),
            match_kind: CallerMatchKind::Call { free: true },
            exported: true,
            source_paths: Vec::new(),
            def_exclusions: Vec::new(),
            qualified_owner: None,
        }],
        64,
        &TreeSitterAstAnalyzer,
        CallerSource::Workspace(Some(&engine)),
        Instant::now() + Duration::from_secs(5),
    );
    assert_eq!(result.reports[0].total_hits, 1);
    let path = dir.path().join("src/user.rs");
    let bundle = engine
        .ast_cache()
        .get_cached_bundle(
            &path,
            FileFingerprint::from_path(&path).expect("caller fingerprint"),
            AstBundleRequest {
                symbols: true,
                imports: true,
                noise_spans: true,
            },
        )
        .expect("caller ownership must not require a second parse");
    assert_eq!(bundle.symbols.expect("caller symbols")[0].name, "caller");
}
#[test]
fn scan_callers_marks_truncated_when_deadline_expires() {
    struct DeadlineExpiringAnalyzer {
        deadline: Instant,
    }

    impl AstAnalyzer for DeadlineExpiringAnalyzer {
        fn is_supported_path(&self, path: &Path) -> bool {
            path.extension().and_then(|e| e.to_str()) == Some("rs")
        }

        fn extract_symbols(&self, _path: &Path, _lines: &[&str]) -> Vec<OutlineSymbol> {
            Vec::new()
        }

        fn extract_noise_spans(&self, _path: &Path, _source: &str) -> Vec<NoiseSpan> {
            let rem = self.deadline.saturating_duration_since(Instant::now());
            if !rem.is_zero() {
                std::thread::sleep(rem + Duration::from_millis(5));
            }
            Vec::new()
        }
    }

    let dir = TempDirGuard::new("diff-impact-caller-deadline");
    let file_count = (rayon::current_num_threads() * 4).max(16);
    for i in 0..file_count {
        dir.write(
            &format!("src/f{i:03}.rs"),
            "pub fn caller() { target_symbol(); }\n",
        );
    }

    let targets = vec![CallerTarget {
        display_name: "target_symbol".to_string(),
        bare_name: "target_symbol".to_string(),
        match_kind: CallerMatchKind::BareIdent,
        exported: true,
        source_paths: Vec::new(),
        def_exclusions: Vec::new(),
        qualified_owner: None,
    }];

    let deadline = Instant::now() + Duration::from_millis(120);
    let analyzer = DeadlineExpiringAnalyzer { deadline };
    let crate::diff_impact::callers::CallerScanResult {
        reports, truncated, ..
    } = scan_callers(
        dir.path(),
        &targets,
        100,
        &analyzer,
        CallerSource::Workspace(None),
        deadline,
    );
    assert!(
        truncated,
        "expected scan_callers to report truncated=true once deadline expires"
    );
    assert_eq!(reports.len(), 1);
    assert!(
        reports[0].total_hits < file_count,
        "expected remaining files to be skipped after deadline (hits={}, files={})",
        reports[0].total_hits,
        file_count
    );
}

#[tokio::test]
async fn diff_impact_extracts_common_base_dir_for_deep_multi_file_diff() {
    let dir = TempDirGuard::new("diff-impact-common-base");
    run_git_sync(dir.path(), &["init"]);

    dir.write(
        "packages/core/src/math.rs",
        "pub fn add(a: i32) -> i32 {\n    a + 1\n}\n",
    );
    dir.write(
        "packages/core/src/text.rs",
        "pub fn trim(s: &str) -> &str {\n    s.trim()\n}\n",
    );
    dir.write(
        "packages/core/src/sub/util.rs",
        "pub fn flag() -> bool {\n    false\n}\n",
    );
    run_git_sync(dir.path(), &["add", "."]);
    run_git_sync(dir.path(), &["commit", "-m", "initial"]);

    dir.write(
        "packages/core/src/math.rs",
        "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n",
    );
    dir.write(
        "packages/core/src/text.rs",
        "pub fn trim(s: &str) -> String {\n    s.trim().to_string()\n}\n",
    );
    dir.write(
        "packages/core/src/sub/util.rs",
        "pub fn flag() -> bool {\n    true\n}\n",
    );

    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);
    let out = run_diff_impact(
        json!({ "with_callers": false }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    assert!(
        out.text
            .contains("## Changed Symbols\n[Base: \"packages/core/src\"]\n"),
        "expected [Base: \"packages/core/src\"] after Changed Symbols header, got:\n{}",
        out.text
    );
    assert!(
        out.text.contains("### math.rs ("),
        "expected short path header for math.rs:\n{}",
        out.text
    );
    assert!(
        out.text.contains("### text.rs ("),
        "expected short path header for text.rs:\n{}",
        out.text
    );
    assert!(
        out.text.contains("### sub/util.rs ("),
        "expected short path header for sub/util.rs:\n{}",
        out.text
    );
    assert!(
        !out.text.contains("### packages/core/src/"),
        "full prefix should not remain in file headers:\n{}",
        out.text
    );

    let single = run_diff_impact(
        json!({ "paths": ["packages/core/src/math.rs"], "with_callers": false }),
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(!single.is_error, "unexpected single error: {}", single.text);
    assert!(!single.text.contains("[Base:"), "{}", single.text);
    assert!(
        single.text.contains("### packages/core/src/math.rs ("),
        "{}",
        single.text
    );
}

#[tokio::test]
async fn diff_impact_preserves_breaking_changes_and_callers_under_tight_budget() {
    let dir = TempDirGuard::new("diff-impact-budget-priority");
    run_git_sync(dir.path(), &["init"]);

    for i in 0..18 {
        dir.write(
            &format!("src/a_body_{i:02}.rs"),
            &format!(
                "pub fn helper_a_{i}(x: i32) -> i32 {{ x + 1 }}\npub fn helper_b_{i}(x: i32) -> i32 {{ x + 2 }}\n"
            ),
        );
    }
    dir.write(
        "src/z_breaking.rs",
        "pub fn critical_api(x: i32) -> i32 {\n    x * 2\n}\n\npub fn removed_api() -> i32 {\n    7\n}\n",
    );
    dir.write(
        "src/z_consumer.rs",
        "use crate::z_breaking::critical_api;\npub fn invoke() -> i32 {\n    critical_api(42)\n}\n",
    );
    run_git_sync(dir.path(), &["add", "."]);
    run_git_sync(dir.path(), &["commit", "-m", "initial"]);

    for i in 0..18 {
        dir.write(
            &format!("src/a_body_{i:02}.rs"),
            &format!(
                "pub fn helper_a_{i}(x: i32) -> i32 {{ x + 10 }}\npub fn helper_b_{i}(x: i32) -> i32 {{ x + 20 }}\n"
            ),
        );
    }
    dir.write(
        "src/z_breaking.rs",
        "pub fn critical_api(x: i32, weight: i32) -> i32 {\n    x * weight\n}\n",
    );

    let cap = 1_500usize;
    let out = run_diff_impact(
        json!({ "with_callers": true, "max_chars": cap }),
        dir.path(),
        ToolRuntimeConfig {
            inline_max_bytes: cap,
            call_timeout_secs: 30,
            ..ToolRuntimeConfig::default()
        },
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    assert!(
        out.text.len() <= cap && out.text.chars().count() <= cap,
        "output exceeded cap {cap}: len={}, chars={}\n{}",
        out.text.len(),
        out.text.chars().count(),
        out.text
    );
    assert!(
        out.text.contains("fn critical_api [SIG CHANGED]") && out.text.contains("- fn removed_api"),
        "expected breaking changes prioritized above alphabetically earlier body files:\n{}",
        out.text
    );
    let callers_part = out
        .text
        .split("## Impacted Callers")
        .nth(1)
        .unwrap_or_default();
    assert!(
        callers_part.contains("critical_api")
            && callers_part.contains("src/z_consumer.rs:3: critical_api(42)"),
        "expected Impacted Callers preserved under tight budget:\n{}",
        out.text
    );
}
