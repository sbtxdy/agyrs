//! Phase 1.5 syntax preflight and Phase 3 inline verify log compaction tests.

use super::{TestDir, default_cfg, run_with_syntax};
use crate::{run_apply_edits, run_apply_edits_with_provider};
use agyrs_core::encoding::{DetectedEncoding, encode_text_buffer};
use agyrs_core::process::find_windows_git_bash;
use agyrs_core::{AstAnalyzer, ToolRuntimeConfig};
use agyrs_outline::TreeSitterAstAnalyzer;
use agyrs_verify::{prepare_compact_command_output, render_prepared_to_bytes};
use serde_json::json;
use std::fs;
use std::sync::Arc;

#[tokio::test]
async fn two_mb_noisy_verify_log_is_compacted_preserving_errors_and_exit_code() {
    let dir = TestDir::new("verify-2mb");
    let src = dir.path().join("lib.rs");
    fs::write(&src, "pub fn answer() -> u32 { 41 }\n").expect("write src");

    // Build a > 2 MiB noisy log with critical error/FAIL/panic/file:line entries embedded.
    let mut noisy = String::with_capacity(2_200_000);
    for i in 0..24_000 {
        noisy.push_str(&format!(
            "Compiling noise-crate-{i:05} v0.1.0 (padding padding padding padding padding padding)\n"
        ));
    }
    noisy.push_str("thread 'worker_tests::parse' panicked at src/parser.rs:142:9:\n");
    noisy.push_str("error[E0308]: mismatched types in src/parser.rs:142:9\n");
    noisy.push_str("FAIL: integration suite assertion failed\n");
    for i in 0..6_000 {
        noisy.push_str(&format!(
            "test unit_suite::case_{i:04} ... ok (padding padding padding padding padding)\n"
        ));
    }
    noisy.push_str("test result: FAILED. 5999 passed; 1 failed; 0 ignored\n");
    assert!(noisy.len() > 2 * 1024 * 1024);

    // 1. Direct compactor unit check on >2 MiB log
    let prepared = prepare_compact_command_output(&noisy, "", Some(7), false, None);
    let compact = render_prepared_to_bytes(&prepared, 800, 800);
    assert!(compact.chars().count() <= 800);
    assert!(compact.len() <= 800);
    assert!(
        compact.contains("panicked at src/parser.rs:142:9")
            || compact.contains("error[E0308]")
            || compact.contains("test result: FAILED"),
        "critical failure diagnostics missing from compacted output:\n{compact}"
    );

    // 2. End-to-end run_apply_edits with real verify command outputting >2 MiB and exiting 7
    fs::write(dir.path().join("big.log"), &noisy).expect("write big.log");
    let verify_cmd = if find_windows_git_bash().is_none() {
        "type big.log && exit /b 7"
    } else {
        "cat big.log && exit 7"
    };
    let cfg = ToolRuntimeConfig {
        inline_max_bytes: 2_400,
        call_timeout_secs: 30,
        ..default_cfg()
    };
    let out = run_apply_edits(
        json!({
            "edits": [{
                "path": "lib.rs",
                "hunks": [{ "target": "41", "replacement": "42" }]
            }],
            "verify": verify_cmd,
            "max_verify_chars": 700
        }),
        dir.path(),
        cfg,
    )
    .await;

    assert!(
        !out.is_error,
        "committed edit with non-zero verify must keep is_error = false (status reported inline)"
    );
    assert!(out.text.len() <= cfg.inline_max_bytes);
    assert!(
        out.text.contains("FAIL (exit 7)"),
        "expected real exit code 7 in badge: {}",
        out.text
    );
    assert!(
        out.text.contains("src/parser.rs:142:9") || out.text.contains("test result: FAILED"),
        "expected compacted failure diagnostic in verify output: {}",
        out.text
    );
}

#[tokio::test]
async fn syntax_check_strict_blocks_writes_and_best_effort_skips_only_bad_files() {
    let dir = TestDir::new("syntax-strict");
    let good_path = dir.path().join("good.rs");
    let bad_path = dir.path().join("bad.rs");
    let orig_good = "fn good() {\n    let a = 1;\n}\n";
    let orig_bad = "fn bad() {\n    let b = 2;\n}\n";
    fs::write(&good_path, orig_good).expect("write good");
    fs::write(&bad_path, orig_bad).expect("write bad");

    // 1. Invalid syntax_check argument rejected in Phase 0
    let invalid = run_with_syntax(
        json!({
            "syntax_check": "bogus",
            "edits": [{ "path": "good.rs", "hunks": [{ "target": "a = 1", "replacement": "a = 2" }] }]
        }),
        &dir,
        default_cfg(),
    )
    .await;
    assert!(invalid.is_error);
    assert!(
        invalid.text.contains("Invalid 'syntax_check' value")
            && invalid
                .text
                .contains(r#"expected "off", "warn", or "strict""#),
        "unexpected invalid syntax_check error: {}",
        invalid.text
    );

    // 2. strict + best_effort=false aborts entire batch with 0 files modified
    let strict_fail = run_with_syntax(
        json!({
            "syntax_check": "strict",
            "edits": [
                { "path": "good.rs", "hunks": [{ "target": "let a = 1;", "replacement": "let a = 10;" }] },
                { "path": "bad.rs", "hunks": [{ "target": "    let b = 2;\n}", "replacement": "    let b = 20;" }] }
            ]
        }),
        &dir,
        default_cfg(),
    )
    .await;
    assert!(strict_fail.is_error);
    let state = strict_fail.structured_content.expect("strict receipt");
    assert_eq!(state["write"], "none");
    assert_eq!(state["syntax"], "failed");
    assert!(
        strict_fail
            .text
            .contains("Syntax check failed (strict) [effects: none]:"),
        "expected strict header: {}",
        strict_fail.text
    );
    assert!(
        strict_fail.text.contains("bad.rs:1:1 [missing }]"),
        "expected diagnostic location: {}",
        strict_fail.text
    );
    assert_eq!(fs::read_to_string(&good_path).expect("good"), orig_good);
    assert_eq!(fs::read_to_string(&bad_path).expect("bad"), orig_bad);

    // 3. strict also catches syntax errors during dry_run
    let dry_fail = run_with_syntax(
        json!({
            "dry_run": true,
            "syntax_check": "strict",
            "edits": [{ "path": "bad.rs", "hunks": [{ "target": "let b = 2;", "replacement": "let b = SYNTAX_ERR;" }] }]
        }),
        &dir,
        default_cfg(),
    )
    .await;
    assert!(dry_fail.is_error);
    assert!(
        dry_fail
            .text
            .contains("Syntax check failed (strict) [effects: none]:")
    );

    for partial in [false, true] {
        let mut edits = vec![json!({
            "path": "bad.rs", "target": "let b = 2;", "replacement": "let b = SYNTAX_ERR;"
        })];
        if partial {
            edits.push(json!({"path":"good.rs", "target":"a = 1", "replacement":"a = 10"}));
        }
        let result = run_with_syntax(
            json!({
                "dry_run": true, "best_effort": true, "syntax_check": "strict",
                "verify": "echo skipped", "edits": edits
            }),
            &dir,
            default_cfg(),
        )
        .await;
        assert!(result.is_error, "{}", result.text);
        let data = result.structured_content.unwrap();
        assert_eq!(data["write"], if partial { "preview" } else { "none" });
        assert_eq!(data["verify_status"], "skipped");
        assert_eq!(data["failed_edit_indices"], json!([0]));
        assert_eq!(data["applied_edit_indices"], json!([]));
    }

    // 4. strict + best_effort=true commits good.rs and skips bad.rs
    let partial = run_with_syntax(
        json!({
            "syntax_check": "strict",
            "best_effort": true,
            "edits": [
                { "path": "good.rs", "hunks": [{ "target": "let a = 1;", "replacement": "let a = 10;" }] },
                { "path": "bad.rs", "hunks": [{ "target": "    let b = 2;\n}", "replacement": "    let b = 20;" }] }
            ]
        }),
        &dir,
        default_cfg(),
    )
    .await;
    assert!(partial.is_error);
    assert!(
        partial.text.contains("Partial edit applied"),
        "expected partial summary: {}",
        partial.text
    );
    assert!(partial.text.contains("bad.rs:1:1 [missing }]"));
    assert_eq!(
        fs::read_to_string(&good_path).expect("good after partial"),
        "fn good() {\n    let a = 10;\n}\n"
    );
    assert_eq!(
        fs::read_to_string(&bad_path).expect("bad after partial"),
        orig_bad
    );

    // 5. UTF-16LE BOM file is properly decoded for syntax_check
    let utf16_path = dir.path().join("win_code.rs");
    let orig_utf16 = encode_text_buffer(
        "fn win() {\r\n    let ok = 1;\r\n}\r\n",
        DetectedEncoding::Utf16Le,
        true,
    );
    fs::write(&utf16_path, &orig_utf16).expect("write utf16");
    let utf16_fail = run_with_syntax(
        json!({
            "syntax_check": "strict",
            "edits": [{ "path": "win_code.rs", "hunks": [{ "target": "let ok = 1;", "replacement": "let bad = SYNTAX_ERR;" }] }]
        }),
        &dir,
        default_cfg(),
    )
    .await;
    assert!(utf16_fail.is_error);
    assert!(utf16_fail.text.contains("win_code.rs:2:1 [syntax_error]"));
    assert_eq!(fs::read(&utf16_path).expect("read utf16"), orig_utf16);

    // 6. Rename changing extension (.txt -> .rs) checks syntax against destination path
    let draft_path = dir.path().join("draft.txt");
    fs::write(
        &draft_path,
        "fn promoted() {\n    let broken = SYNTAX_ERR;\n}\n",
    )
    .expect("write draft");
    let ren_fail = run_with_syntax(
        json!({
            "syntax_check": "strict",
            "edits": [{ "path": "draft.txt", "rename_to": "promoted.rs" }]
        }),
        &dir,
        default_cfg(),
    )
    .await;
    assert!(ren_fail.is_error);
    assert!(ren_fail.text.contains("promoted.rs:2:1 [syntax_error]"));
    assert!(draft_path.exists());
    assert!(!dir.path().join("promoted.rs").exists());
}

#[tokio::test]
async fn receipt_syntax_only_claims_pass_for_fully_checked_changes() {
    let dir = TestDir::new("syntax-status");
    for (edits, expected) in [
        (json!([{"path":"one.txt","create":"text"}]), "not_run"),
        (json!([{"path":"one.rs","create":"fn main() {}"}]), "passed"),
        (json!([{"path":"one.rs","create":"fn main() {"}]), "warning"),
        (
            json!([{"path":"one.rs","create":"fn main() {}"},{"path":"two.txt","create":"text"}]),
            "partial",
        ),
    ] {
        let out = run_with_syntax(json!({"edits":edits,"dry_run":true}), &dir, default_cfg()).await;
        assert!(!out.is_error, "{}", out.text);
        let state = out.structured_content.expect("preview");
        assert_eq!(state["syntax"], expected);
        assert_eq!(state["write"], "preview");
        assert!(state.get("revisions").is_none());
    }
}

#[tokio::test]
async fn syntax_check_warn_and_off_modes_preserve_output_budget() {
    let dir = TestDir::new("syntax-warn-off");
    let file = dir.path().join("warn.rs");
    let clean = "fn main() {\n    let x = 1;\n}\n";
    let warn_edits = json!([{
        "path": "warn.rs",
        "hunks": [{ "target": "let x = 1;", "replacement": "let x = SYNTAX_ERR;" }]
    }]);

    // 1. Default mode with analyzer is Warn: writes to disk and appends Syntax warnings
    fs::write(&file, clean).expect("seed clean");
    let warn_default = run_with_syntax(json!({ "edits": warn_edits }), &dir, default_cfg()).await;
    assert!(
        !warn_default.is_error,
        "unexpected err: {}",
        warn_default.text
    );
    assert!(
        warn_default.text.starts_with("Applied edits to 1 file(s):"),
        "first line broken: {}",
        warn_default.text
    );
    assert!(
        warn_default.text.contains(
            "Syntax warnings (1 issue(s)):\n- warn.rs:2:1 [syntax_error]: let x = SYNTAX_ERR;"
        ),
        "missing syntax warning block: {}",
        warn_default.text
    );
    assert!(
        fs::read_to_string(&file)
            .expect("read")
            .contains("SYNTAX_ERR")
    );

    // 2. Warn with show_diff + tight byte budget preserves first line and Syntax warnings
    fs::write(&file, clean).expect("reset clean");
    let tight_cfg = ToolRuntimeConfig {
        inline_max_bytes: 500,
        call_timeout_secs: 30,
        ..default_cfg()
    };
    let warn_diff = run_with_syntax(
        json!({ "syntax_check": true, "show_diff": true, "edits": warn_edits }),
        &dir,
        tight_cfg,
    )
    .await;
    assert!(!warn_diff.is_error, "warn_diff err: {}", warn_diff.text);
    assert!(warn_diff.text.len() <= tight_cfg.inline_max_bytes);
    assert!(warn_diff.text.starts_with("Applied edits to 1 file(s):"));
    assert!(
        warn_diff.text.contains("Syntax warnings (1 issue(s)):"),
        "warnings dropped under diff budget: {}",
        warn_diff.text
    );

    // 3. Warn with inline verify preserves first line, PASS badge, and Syntax warnings within budget
    fs::write(&file, clean).expect("reset clean");
    let verify_cfg = ToolRuntimeConfig {
        inline_max_bytes: 800,
        call_timeout_secs: 30,
        ..default_cfg()
    };
    let warn_verify = run_with_syntax(
        json!({ "syntax_check": "warn", "verify": "echo warn-verify-ok", "edits": warn_edits }),
        &dir,
        verify_cfg,
    )
    .await;
    assert!(
        !warn_verify.is_error,
        "warn_verify err: {}",
        warn_verify.text
    );
    assert!(warn_verify.text.len() <= verify_cfg.inline_max_bytes);
    assert!(warn_verify.text.starts_with("Applied edits to 1 file(s):"));
    assert!(warn_verify.text.contains("Verify [PASS"));
    assert!(
        warn_verify.text.contains("Syntax warnings (1 issue(s)):"),
        "warnings dropped under verify budget: {}",
        warn_verify.text
    );

    // 4. Warn with dry_run surfaces warnings without touching disk or breaking Dry run header
    fs::write(&file, clean).expect("reset clean");
    let warn_dry = run_with_syntax(
        json!({ "dry_run": true, "syntax_check": "warn", "edits": warn_edits }),
        &dir,
        default_cfg(),
    )
    .await;
    assert!(!warn_dry.is_error);
    assert!(warn_dry.text.starts_with("Dry run validated 1 file(s)"));
    assert!(warn_dry.text.contains("Syntax warnings (1 issue(s)):"));
    assert_eq!(fs::read_to_string(&file).expect("unchanged"), clean);

    // 5. Off mode ("off" and false) emits no syntax warnings
    let off_str = run_with_syntax(
        json!({ "syntax_check": "off", "edits": warn_edits }),
        &dir,
        default_cfg(),
    )
    .await;
    assert!(!off_str.is_error);
    assert!(!off_str.text.contains("Syntax warnings"));

    fs::write(&file, clean).expect("reset clean");
    let off_bool = run_with_syntax(
        json!({ "syntax_check": false, "edits": warn_edits }),
        &dir,
        default_cfg(),
    )
    .await;
    assert!(!off_bool.is_error);
    assert!(!off_bool.text.contains("Syntax warnings"));
}

#[tokio::test]
async fn strict_syntax_rejects_identical_error_introduced_in_another_function() {
    let dir = TestDir::new("syntax-moved");
    let path = dir.path().join("lib.rs");
    let original = "fn a() {\n    let n = ;\n}\nfn b() {\n    let n = 1;\n}\n";
    fs::write(&path, original).unwrap();
    let result = run_apply_edits_with_provider(
        json!({"syntax_check":"strict", "edits":[{"path":"lib.rs", "hunks":[
            {"target":"let n = ;", "replacement":"let n = 0;"},
            {"target":"let n = 1;", "replacement":"let n = ;"}
        ]}]}),
        dir.path(),
        default_cfg(),
        Some(Arc::new(TreeSitterAstAnalyzer)),
    )
    .await;
    assert!(
        result.is_error
            && result.text.contains("lib.rs:5:")
            && result.text.contains("[effects: none]"),
        "{}",
        result.text
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), original);
}

#[tokio::test]
async fn strict_syntax_tracks_unchanged_error_lines_with_their_enclosing_function() {
    let dir = TestDir::new("syntax-scope");
    for (file, prefix, first, second, suffix, binding) in [
        ("lib.rs", "", "fn a()", "fn b()", "", "let"),
        (
            "Sample.java",
            "class Sample {\n",
            "void run(int x)",
            "void run(String y)",
            "}\n",
            "int",
        ),
    ] {
        let path = dir.path().join(file);
        let broken = format!(
            "    {binding} n = ;\n    {binding} p = 1;\n    {binding} q = 2;\n    {binding} r = 3;"
        );
        let fixed = format!("    {binding} n = 0;");
        let pair = |a: &str, b: &str| {
            format!("{prefix}{first} {{\n{a}\n}}\n{second} {{\n{b}\n}}\n{suffix}")
        };
        let original = pair(&broken, &fixed);
        let moved = pair(&fixed, &broken);
        let shifted = format!("// new line\n{original}");
        fs::write(&path, &original).unwrap();
        for (source, reject) in [(&moved, true), (&shifted, false)] {
            let result = run_apply_edits_with_provider(
                json!({"syntax_check":"strict", "edits":[
                    {"path":file, "create":source, "overwrite":true}
                ]}),
                dir.path(),
                default_cfg(),
                Some(Arc::new(TreeSitterAstAnalyzer)),
            )
            .await;
            assert_eq!(result.is_error, reject, "{file}: {}", result.text);
            let expected = if reject { &original } else { source };
            assert_eq!(fs::read_to_string(&path).unwrap(), expected.as_str());
        }
    }
}

#[tokio::test]
async fn strict_syntax_tracks_unchanged_error_lines_in_non_callable_declarations() {
    let dir = TestDir::new("syntax-struct-scope");
    let path = dir.path().join("types.rs");
    let broken = "    broken: ,\n    p: u32,\n    q: u32,\n    r: u32,";
    let ok = "    ok: u32,";
    let ok_edited = "    ok: u32,\n    extra: u32,";
    let pair = |a: &str, b: &str| format!("struct A {{\n{a}\n}}\nstruct B {{\n{b}\n}}\n");

    let original = pair(broken, ok);
    let moved = pair(ok, broken);
    let copied = pair(broken, broken);
    let edited_b = pair(broken, ok_edited);
    let shifted_a = format!("// header comment\n{edited_b}");
    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);

    fs::write(&path, &original).expect("seed types.rs");

    // 1. Moving or copying the broken multi-line block from `struct A` to `struct B` must be blocked.
    for (label, source) in [("moved", &moved), ("copied", &copied)] {
        let result = run_apply_edits_with_provider(
            json!({
                "syntax_check": "strict",
                "edits": [{ "path": "types.rs", "create": source, "overwrite": true }]
            }),
            dir.path(),
            default_cfg(),
            Some(Arc::clone(&analyzer)),
        )
        .await;
        assert!(
            result.is_error && result.text.contains("[effects: none]"),
            "{label} broken struct block must fail strict syntax check: {}",
            result.text
        );
        assert_eq!(
            fs::read_to_string(&path).expect("types.rs unchanged"),
            original,
            "{label} must leave disk unchanged"
        );
    }

    // 2. Editing `struct B` (and shifting `struct A` down) must keep suppressing the untouched
    //    pre-existing syntax error inside `struct A`.
    let edit_b_res = run_apply_edits_with_provider(
        json!({
            "syntax_check": "strict",
            "edits": [{
                "path": "types.rs",
                "target": "struct B {\n    ok: u32,\n}",
                "replacement": "struct B {\n    ok: u32,\n    extra: u32,\n}"
            }]
        }),
        dir.path(),
        default_cfg(),
        Some(Arc::clone(&analyzer)),
    )
    .await;
    assert!(
        !edit_b_res.is_error,
        "editing struct B must keep suppressing untouched error in struct A: {}",
        edit_b_res.text
    );
    assert_eq!(
        fs::read_to_string(&path).expect("types.rs after editing struct B"),
        edited_b
    );

    fs::write(&path, &original).expect("reset types.rs");
    let shifted_res = run_apply_edits_with_provider(
        json!({
            "syntax_check": "strict",
            "edits": [{ "path": "types.rs", "create": &shifted_a, "overwrite": true }]
        }),
        dir.path(),
        default_cfg(),
        Some(Arc::clone(&analyzer)),
    )
    .await;
    assert!(
        !shifted_res.is_error,
        "shifting untouched struct A down must keep suppressing its pre-existing error: {}",
        shifted_res.text
    );
    assert_eq!(
        fs::read_to_string(&path).expect("types.rs after shifting struct A"),
        shifted_a
    );

    // 3. Same-name declarations with different kinds (`struct Foo` vs `impl Foo`) remain distinct
    //    scopes in `enclosing_symbol` and `unique_scope`.
    let kind_path = dir.path().join("kinds.rs");
    let kind_orig = format!(
        "struct Foo {{\n{broken}\n}}\nimpl Foo {{\n    fn ok(&self) -> u32 {{\n        1\n    }}\n}}\n"
    );
    let kind_edited = format!(
        "pub struct Foo {{\n{broken}\n}}\nimpl Foo {{\n    fn ok(&self) -> u32 {{\n        2\n    }}\n}}\n"
    );
    fs::write(&kind_path, &kind_orig).expect("seed kinds.rs");
    let kind_res = run_apply_edits_with_provider(
        json!({
            "syntax_check": "strict",
            "edits": [{ "path": "kinds.rs", "create": &kind_edited, "overwrite": true }]
        }),
        dir.path(),
        default_cfg(),
        Some(analyzer),
    )
    .await;
    assert!(
        !kind_res.is_error,
        "editing struct Foo header and impl Foo body must keep suppressing untouched error in unique (struct, Foo): {}",
        kind_res.text
    );
    assert_eq!(
        fs::read_to_string(&kind_path).expect("kinds.rs updated"),
        kind_edited
    );
}

#[tokio::test]
async fn syntax_check_delta_avoids_false_positives_on_preexisting_errors() {
    let dir = TestDir::new("syntax-delta");
    let file = dir.path().join("legacy.rs");
    let orig = "fn a() {}\nlet ok = 1;\nlet broken = SYNTAX_ERR_OLD;\n";
    fs::write(&file, orig).expect("write legacy");

    // 1. Clean edit shifting pre-existing syntax error to another line must NOT trigger strict failure
    let clean_edit = run_with_syntax(
        json!({
            "syntax_check": "strict",
            "edits": [{
                "path": "legacy.rs",
                "hunks": [{ "target": "fn a() {}", "replacement": "fn a() {\n    let added = 0;\n}" }]
            }]
        }),
        &dir,
        default_cfg(),
    )
    .await;
    assert!(
        !clean_edit.is_error,
        "pre-existing error must not fail delta check: {}",
        clean_edit.text
    );
    assert!(!clean_edit.text.contains("Syntax warnings"));

    // 2. Adding a duplicate error increases multiset count (1 -> 2) and reports only the 1 net-new issue
    let dup_err = run_with_syntax(
        json!({
            "syntax_check": "strict",
            "edits": [{
                "path": "legacy.rs",
                "hunks": [{ "target": "let ok = 1;", "replacement": "let ok = 1;\nlet broken = SYNTAX_ERR_OLD;" }]
            }]
        }),
        &dir,
        default_cfg(),
    )
    .await;
    assert!(dup_err.is_error);
    assert!(
        dup_err
            .text
            .contains("Syntax check failed (strict) [effects: none]:")
    );
    assert_eq!(
        dup_err.text.matches("[syntax_error]").count(),
        1,
        "expected only 1 net-new error, got: {}",
        dup_err.text
    );

    // 3. Adding a distinct new error in warn mode warns ONLY about the new error
    let new_err = run_with_syntax(
        json!({
            "syntax_check": "warn",
            "edits": [{
                "path": "legacy.rs",
                "hunks": [{ "target": "let ok = 1;", "replacement": "let ok = SYNTAX_ERR_NEW;" }]
            }]
        }),
        &dir,
        default_cfg(),
    )
    .await;
    assert!(!new_err.is_error);
    assert!(
        new_err.text.contains("Syntax warnings (1 issue(s)):"),
        "expected 1 net-new warning: {}",
        new_err.text
    );
    assert!(new_err.text.contains("SYNTAX_ERR_NEW"));
    assert!(!new_err.text.contains("SYNTAX_ERR_OLD"));
}

#[tokio::test]
async fn strict_syntax_check_allows_fixing_error_in_file_with_over_20_preexisting_errors() {
    let dir = TestDir::new("syntax-over-20-preexisting");

    // 1. Real Tree-sitter analyzer (which caps per-file reported issues at 512):
    //    fixing error #1 in a 520-error Rust file must NOT false-positive on error #513 sliding in.
    let rs_path = dir.path().join("many_errors.rs");
    let mut rs_src = String::new();
    for i in 0..520 {
        rs_src.push_str(&format!("fn f_{i:03}() {{ let v_{i:03} = ; }}\n"));
    }
    fs::write(&rs_path, &rs_src).expect("seed many_errors.rs");
    let ts_analyzer: Arc<dyn AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);
    assert_eq!(
        ts_analyzer.check_syntax(&rs_path, &rs_src).issues.len(),
        512
    );

    let fix_first = run_apply_edits_with_provider(
        json!({
            "syntax_check": "strict",
            "edits": [{
                "path": "many_errors.rs",
                "target": "fn f_000() { let v_000 = ; }",
                "replacement": "fn f_000() { let v_000 = 0; }"
            }]
        }),
        dir.path(),
        default_cfg(),
        Some(Arc::clone(&ts_analyzer)),
    )
    .await;
    assert!(
        !fix_first.is_error,
        "fixing error #1 in >512-error file must pass strict syntax check: {}",
        fix_first.text
    );

    // Introducing an unclosed brace while fixing error #2 must still be blocked by strict check.
    let break_brace = run_apply_edits_with_provider(
        json!({
            "syntax_check": "strict",
            "edits": [{
                "path": "many_errors.rs",
                "target": "fn f_001() { let v_001 = ; }",
                "replacement": "fn f_001() { let v_001 = 1;"
            }]
        }),
        dir.path(),
        default_cfg(),
        Some(ts_analyzer),
    )
    .await;
    assert!(
        break_brace.is_error && break_brace.text.contains("[effects: none]"),
        "introducing unclosed brace must remain blocked: {}",
        break_brace.text
    );

    // 2. Uncapped analyzer (>20 issues returned directly): fixing #1 succeeds, and >20 net-new
    //    errors are capped to 20 formatted lines with a `+N more` summary after full diffing.
    let mock_path = dir.path().join("mock_many.rs");
    let mut mock_src = String::new();
    for i in 0..25 {
        mock_src.push_str(&format!("let e_{i:02} = SYNTAX_ERR_{i:02};\n"));
    }
    fs::write(&mock_path, &mock_src).expect("seed mock_many.rs");
    let fix_mock = run_with_syntax(
        json!({
            "syntax_check": "strict",
            "edits": [{
                "path": "mock_many.rs",
                "target": "let e_00 = SYNTAX_ERR_00;",
                "replacement": "let e_00 = 0;"
            }]
        }),
        &dir,
        default_cfg(),
    )
    .await;
    assert!(
        !fix_mock.is_error,
        "fixing 1 of 25 errors on uncapped analyzer must pass: {}",
        fix_mock.text
    );

    let mut twenty_five_new = String::new();
    for i in 0..25 {
        twenty_five_new.push_str(&format!("let n_{i:02} = SYNTAX_ERR_NEW_{i:02};\n"));
    }
    let burst_err = run_with_syntax(
        json!({
            "syntax_check": "strict",
            "edits": [{
                "path": "burst.rs",
                "create": twenty_five_new
            }]
        }),
        &dir,
        default_cfg(),
    )
    .await;
    assert!(burst_err.is_error);
    assert_eq!(
        burst_err.text.matches("[syntax_error]").count(),
        20,
        "expected reported net-new issues capped at 20: {}",
        burst_err.text
    );
    assert!(
        burst_err.text.contains("(+5 more syntax issue(s))"),
        "expected overflow summary: {}",
        burst_err.text
    );
}

#[tokio::test]
async fn sig_impact_handles_single_quoted_strings_python_comments_and_rust_lifetimes() {
    let dir = TestDir::new("sig-impact-quotes-comments");
    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);

    // 1. TypeScript single-quoted URL containing `//` must not truncate the rest of the signature.
    let ts_path = dir.path().join("client.ts");
    fs::write(
        &ts_path,
        "export function fetchApi(url: string = 'http://localhost:8080', timeout: number = 10): number {\n  return timeout;\n}\n",
    )
    .expect("seed client.ts");
    let ts_sig = run_apply_edits_with_provider(
        json!({
            "edits": [{
                "path": "client.ts",
                "target": "timeout: number = 10",
                "replacement": "timeout: number = 20"
            }]
        }),
        dir.path(),
        default_cfg(),
        Some(Arc::clone(&analyzer)),
    )
    .await;
    assert!(!ts_sig.is_error, "{}", ts_sig.text);
    assert!(
        ts_sig.text.contains("[api-impact:")
            && ts_sig.text.contains("client.ts:fetchApi [sig changed]"),
        "parameter change after single-quoted http:// must trigger api-impact: {}",
        ts_sig.text
    );

    // 2. Python `#` comment in multi-line signature must be ignored, while `'#'` string and `//` stay active.
    let py_path = dir.path().join("calc.py");
    fs::write(
        &py_path,
        "def calc(\n    x: int = 10 // 2,  # old comment\n    sep: str = '#',\n) -> int:\n    return x\n",
    )
    .expect("seed calc.py");
    let py_comment_only = run_apply_edits_with_provider(
        json!({
            "edits": [{
                "path": "calc.py",
                "target": "# old comment",
                "replacement": "# updated comment"
            }]
        }),
        dir.path(),
        default_cfg(),
        Some(Arc::clone(&analyzer)),
    )
    .await;
    assert!(!py_comment_only.is_error, "{}", py_comment_only.text);
    assert!(
        !py_comment_only.text.contains("[api-impact:"),
        "editing Python # comment must not false-positive api-impact: {}",
        py_comment_only.text
    );

    let py_real_change = run_apply_edits_with_provider(
        json!({
            "edits": [{
                "path": "calc.py",
                "target": "sep: str = '#'",
                "replacement": "sep: str = ':'"
            }]
        }),
        dir.path(),
        default_cfg(),
        Some(Arc::clone(&analyzer)),
    )
    .await;
    assert!(!py_real_change.is_error, "{}", py_real_change.text);
    assert!(
        py_real_change.text.contains("[api-impact:")
            && py_real_change.text.contains("calc.py:calc [sig changed]"),
        "changing single-quoted '#' default must trigger api-impact: {}",
        py_real_change.text
    );

    // 3. Rust lifetimes `'a` must not be confused with single-quoted strings.
    let rs_path = dir.path().join("parse.rs");
    fs::write(
        &rs_path,
        "pub fn parse<'a>(input: &'a str) -> &'a str {\n    input\n}\n",
    )
    .expect("seed parse.rs");
    let rs_body_only = run_apply_edits_with_provider(
        json!({
            "edits": [{
                "path": "parse.rs",
                "target": "    input",
                "replacement": "    input.trim()"
            }]
        }),
        dir.path(),
        default_cfg(),
        Some(Arc::clone(&analyzer)),
    )
    .await;
    assert!(!rs_body_only.is_error, "{}", rs_body_only.text);
    assert!(
        !rs_body_only.text.contains("[api-impact:"),
        "body-only edit in Rust fn with lifetimes must not false-positive api-impact: {}",
        rs_body_only.text
    );
    let rs_sig_change = run_apply_edits_with_provider(
        json!({
            "edits": [{
                "path": "parse.rs",
                "target": "pub fn parse<'a>(input: &'a str) -> &'a str {",
                "replacement": "pub fn parse<'a>(input: &'a str, limit: usize) -> &'a str {"
            }]
        }),
        dir.path(),
        default_cfg(),
        Some(analyzer),
    )
    .await;
    assert!(!rs_sig_change.is_error, "{}", rs_sig_change.text);
    assert!(
        rs_sig_change.text.contains("[api-impact:")
            && rs_sig_change.text.contains("parse.rs:parse [sig changed]"),
        "adding param after Rust lifetime must trigger api-impact: {}",
        rs_sig_change.text
    );
}

#[tokio::test]
async fn missing_grammar_rejects_dependent_renames_even_with_best_effort() {
    let dir = TestDir::new("grammar-rename");
    let original = dir.path().join("original.txt");
    fs::write(&original, "class Api {}\n").unwrap();
    for best_effort in [false, true] {
        let out = run_with_syntax(
            json!({"syntax_check":"strict", "best_effort":best_effort, "edits":[
                {"path":"original.txt", "rename_to":"Api.cs"},
                {"path":"original.txt/nested.rs", "create":"fn nested() {}"},
                {"path":"safe.rs", "create":"fn safe() {}"}
            ]}),
            &dir,
            default_cfg(),
        )
        .await;
        assert!(
            out.is_error && out.text.contains("Api.cs: Tree-sitter grammar 'c-sharp'"),
            "{}",
            out.text
        );
        assert_eq!(fs::read_to_string(&original).unwrap(), "class Api {}\n");
        assert!(!dir.path().join("Api.cs").exists());
        assert!(!original.join("nested.rs").exists());
        assert_eq!(dir.path().join("safe.rs").exists(), best_effort);
        if best_effort {
            assert!(
                out.text
                    .contains("vacating rename 'original.txt' failed syntax check"),
                "{}",
                out.text
            );
        }
    }

    fs::write(dir.path().join("incoming.txt"), "incoming").unwrap();
    let out = run_with_syntax(
        json!({"syntax_check":"strict", "best_effort":true, "edits":[
            {"path":"incoming.txt", "rename_to":"original.txt"},
            {"path":"original.txt", "rename_to":"Api.cs"}
        ]}),
        &dir,
        default_cfg(),
    )
    .await;
    assert!(out.is_error, "{}", out.text);
    let data = out.structured_content.unwrap();
    assert_eq!(data["failed_edit_indices"], json!([0, 1]));
    assert_eq!(
        data["failed_paths"],
        json!(["original.txt", "Api.cs"]),
        "{}",
        out.text
    );
    assert!(
        out.text
            .contains("edits[0] original.txt: skipped because vacating rename")
    );
}

#[tokio::test]
async fn best_effort_strict_syntax_drops_descendant_create_of_failed_rename() {
    let dir = TestDir::new("best-effort-failed-rename-descendant");
    let mod_file = dir.path().join("mod_file.rs");
    let moved_bad = dir.path().join("moved_bad.rs");
    let child_file = mod_file.join("nested").join("child.rs");
    let good_file = dir.path().join("good.rs");

    let orig_mod = "pub fn broken_source() {\n    let x = 1;\n}\n";
    fs::write(&mod_file, orig_mod).expect("seed mod_file.rs");
    fs::write(&good_file, "pub fn good() -> i32 { 1 }\n").expect("seed good.rs");

    let out = run_with_syntax(
        json!({
            "best_effort": true,
            "syntax_check": "strict",
            "edits": [
                {
                    "path": "mod_file.rs",
                    "rename_to": "moved_bad.rs",
                    "hunks": [{ "target": "let x = 1;", "replacement": "let x = SYNTAX_ERR;" }]
                },
                {
                    "path": "mod_file.rs/nested/child.rs",
                    "create": "pub fn child() -> i32 { 42 }\n"
                },
                {
                    "path": "good.rs",
                    "hunks": [{ "target": "1", "replacement": "2" }]
                }
            ]
        }),
        &dir,
        default_cfg(),
    )
    .await;

    assert!(
        out.is_error,
        "best_effort partial with syntax failures must set is_error=true: {}",
        out.text
    );
    assert!(
        out.text
            .contains("Partial edit applied (1/3 file(s) written; 2 file(s) failed"),
        "expected 1 applied and 2 failed: {}",
        out.text
    );
    assert!(
        out.text.contains("mod_file.rs/nested/child.rs: skipped because vacating rename 'mod_file.rs' failed syntax check"),
        "expected descendant skip reason: {}",
        out.text
    );
    assert_eq!(
        fs::read_to_string(&mod_file).expect("mod_file intact"),
        orig_mod
    );
    assert!(
        !moved_bad.exists(),
        "failed rename destination must not exist"
    );
    assert!(!child_file.exists(), "descendant create must not exist");
    assert_eq!(
        fs::read_to_string(&good_file).expect("good.rs updated"),
        "pub fn good() -> i32 { 2 }\n"
    );
}

#[tokio::test]
async fn dropped_inline_verify_rollback_still_notifies_workspace_engine_cache() {
    use crate::commit::file_lock::acquire_for_paths_with_timeout;
    use crate::{
        EditServices, VerifyRequest, VerifyResult, VerifyRunner, run_apply_edits_with_services,
    };
    use agyrs_core::paths::canonicalize_best_effort;
    use agyrs_core::process::ExecOutput;
    use agyrs_core::workspace::{FileFingerprint, WorkspaceEngine};
    use agyrs_verify::prepare_executed_verify;
    use parking_lot::Mutex;
    use std::future::Future;
    use std::path::PathBuf;
    use std::pin::Pin;
    use std::sync::OnceLock;
    use std::sync::mpsc;
    use std::time::Duration;

    struct ContendedFailVerifyRunner {
        target: PathBuf,
        failing_tx: Mutex<Option<mpsc::Sender<()>>>,
        release_rx: Mutex<Option<mpsc::Receiver<()>>>,
    }

    impl VerifyRunner for ContendedFailVerifyRunner {
        fn run<'a>(
            &'a self,
            request: VerifyRequest<'a>,
        ) -> Pin<Box<dyn Future<Output = VerifyResult> + Send + 'a>> {
            let target = self.target.clone();
            let failing_tx = self.failing_tx.lock().take();
            let release_rx = self.release_rx.lock().take();
            Box::pin(async move {
                let (locked_tx, locked_rx) = mpsc::channel();
                std::thread::spawn(move || {
                    let _guard =
                        acquire_for_paths_with_timeout(&[target.as_path()], Duration::from_secs(5))
                            .expect("acquire contended file lock for rollback");
                    let _ = locked_tx.send(());
                    if let Some(rx) = release_rx {
                        let _ = rx.recv_timeout(Duration::from_secs(5));
                    }
                });
                locked_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("lock thread must hold file lock before verify returns");
                if let Some(tx) = failing_tx {
                    let _ = tx.send(());
                }
                let output = ExecOutput {
                    stdout: String::new(),
                    stderr: "verify failed".to_owned(),
                    exit_code: Some(1),
                    error: None,
                    timed_out: false,
                };
                VerifyResult {
                    executed: prepare_executed_verify(
                        request.command,
                        output,
                        5,
                        request.max_bytes,
                    ),
                    job_id: None,
                    log_id: None,
                    pending_log: None,
                    capture_truncated: false,
                }
            })
        }
    }

    static DROPPED_VERIFY_ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
    let engine = DROPPED_VERIFY_ENGINE.get_or_init(WorkspaceEngine::new_default);

    let dir = TestDir::new("dropped-verify-rollback-cache");
    let file = canonicalize_best_effort(dir.path()).join("lib.rs");
    let orig_src = "pub fn value() -> i32 {\n    1\n}\n";
    let edited_src = "pub fn value() -> i32 {\n    2\n}\n";
    fs::write(&file, orig_src).expect("seed lib.rs");

    let repo = engine.get_or_create_repo(dir.path());
    repo.sync_if_needed(true);
    let orig_fp = FileFingerprint::from_path(&file).expect("orig fp");
    engine
        .ast_cache()
        .put_outline_canonical(&file, orig_fp, Arc::from(orig_src), Arc::from([]));
    let original = engine
        .ast_cache()
        .get_outline_canonical(&file, orig_fp)
        .expect("original outline");
    assert_eq!(original.source_text.as_ref(), orig_src);

    let (failing_tx, failing_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let runner = ContendedFailVerifyRunner {
        target: file.clone(),
        failing_tx: Mutex::new(Some(failing_tx)),
        release_rx: Mutex::new(Some(release_rx)),
    };

    let dir_path = dir.path().to_path_buf();
    let cfg = ToolRuntimeConfig::default().with_workspace_engine(Some(engine));
    let mut apply_fut = Box::pin(run_apply_edits_with_services(
        json!({
            "edits": [{ "path": "lib.rs", "hunks": [{ "target": "1", "replacement": "2" }] }],
            "verify": "dummy-fail",
            "rollback_on_verify_fail": true
        }),
        &dir_path,
        cfg,
        None,
        EditServices {
            verify_runner: Some(&runner),
            ..Default::default()
        },
    ));

    // Poll `apply_fut` until commit + initial `notify_paths_mutated` + verify failure occur,
    // and let `spawn_blocking` enter the contended rollback lock wait before dropping `apply_fut`.
    tokio::select! {
        _ = &mut apply_fut => panic!("apply_edits should still be blocked on rollback file lock"),
        _ = async {
            while failing_rx.try_recv().is_err() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            tokio::time::sleep(Duration::from_millis(60)).await;
        } => {}
    }

    // Confirm phase 2 committed `edited_src` on disk and marked the repo dirty; sync the index
    // and populate AST/diff caches for `edited_src` before dropping `apply_fut` mid-rollback.
    repo.sync_if_needed(true);
    let edited_fp = FileFingerprint::from_path(&file).expect("edited fp");
    engine.ast_cache().put_outline_canonical(
        &file,
        edited_fp,
        Arc::from(edited_src),
        Arc::from([]),
    );
    let edited = engine
        .ast_cache()
        .get_outline_canonical(&file, edited_fp)
        .expect("outline before detached rollback");
    assert_eq!(edited.source_text.as_ref(), edited_src);
    let diff_key = "dropped-verify-rollback-cache-k".to_string();
    engine.put_diff_cache(diff_key.clone(), "stale-diff".to_string());
    {
        let st = repo.read_state();
        let idx = st.lookup_abs_idx(&file).expect("tracked file in repo");
        assert_eq!(st.files[idx].text.as_deref(), Some(edited_src));
    }

    // Simulate outer MCP deadline dropping the `apply_edits` future mid-rollback.
    drop(apply_fut);
    let _ = release_tx.send(());

    // Poll until background `spawn_blocking` finishes disk rollback AND calls `notify_paths_mutated`
    // (evicting the stale `edited_fp` AST entry and `diff_cache`, and enqueueing `dirty_paths`).
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let disk_ok = fs::read_to_string(&file).ok().as_deref() == Some(orig_src);
        let ast_evicted = engine
            .ast_cache()
            .get_outline_canonical(&file, edited_fp)
            .is_none();
        let diff_evicted = engine.get_diff_cache(&diff_key).is_none();
        if disk_ok && ast_evicted && diff_evicted {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for detached spawn_blocking rollback to sync WorkspaceEngine (disk_ok={disk_ok}, ast_evicted={ast_evicted}, diff_evicted={diff_evicted})"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    // Subsequent WorkspaceEngine sync drains the write-through dirty path back to `orig_src`.
    repo.sync_if_needed(true);
    {
        let st = repo.read_state();
        let idx = st.lookup_abs_idx(&file).expect("tracked file in repo");
        assert_eq!(st.files[idx].text.as_deref(), Some(orig_src));
    }
}

#[tokio::test]
async fn inline_verify_job_handoff_preserves_warnings_sig_impact_and_diff() {
    use crate::{
        EditServices, VerifyRequest, VerifyResult, VerifyRunner, run_apply_edits_with_services,
    };
    use agyrs_core::process::ExecOutput;
    use agyrs_verify::prepare_executed_verify;
    use std::future::Future;
    use std::pin::Pin;

    struct JobHandoffRunner {
        job_id: &'static str,
        expected_fg_wait_ms: u64,
    }

    impl VerifyRunner for JobHandoffRunner {
        fn can_handoff(&self) -> bool {
            true
        }

        fn run<'a>(
            &'a self,
            request: VerifyRequest<'a>,
        ) -> Pin<Box<dyn Future<Output = VerifyResult> + Send + 'a>> {
            assert_eq!(request.foreground_wait_ms, Some(self.expected_fg_wait_ms));
            let job_id = self.job_id.to_string();
            Box::pin(async move {
                VerifyResult {
                    executed: prepare_executed_verify(
                        request.command,
                        ExecOutput {
                            exit_code: None,
                            stdout: String::new(),
                            stderr: String::new(),
                            timed_out: false,
                            error: None,
                        },
                        0,
                        request.max_bytes,
                    ),
                    job_id: Some(job_id),
                    log_id: None,
                    pending_log: None,
                    capture_truncated: false,
                }
            })
        }
    }

    let dir = TestDir::new("inline-verify-job-handoff");
    let api_path = dir.path().join("api.rs");
    let broken_path = dir.path().join("broken.rs");
    let api_orig = "pub fn compute(val: i32) -> i32 {\n    val\n}\n";
    let broken_orig = "fn helper() {\n    let ok = 1;\n}\n";
    fs::write(&api_path, api_orig).expect("seed api.rs");
    fs::write(&broken_path, broken_orig).expect("seed broken.rs");

    let runner = JobHandoffRunner {
        job_id: "job-handoff-1",
        expected_fg_wait_ms: 5,
    };
    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);

    // 1. Standard handoff preserves top notice, applied summary, Diff, Syntax warnings, and [api-impact:].
    let out = run_apply_edits_with_services(
        json!({
            "show_diff": true,
            "syntax_check": "warn",
            "verify": "sleep 1",
            "verify_foreground_wait_ms": 5,
            "edits": [
                {
                    "path": "api.rs",
                    "hunks": [{ "target": "val: i32", "replacement": "val: i64" }]
                },
                {
                    "path": "broken.rs",
                    "hunks": [{ "target": "    let ok = 1;", "replacement": "    let v = ;" }]
                }
            ]
        }),
        dir.path(),
        default_cfg(),
        Some(Arc::clone(&analyzer)),
        EditServices {
            verify_runner: Some(&runner),
            ..Default::default()
        },
    )
    .await;
    assert!(!out.is_error, "handoff failed: {}", out.text);
    assert!(out.text.len() <= default_cfg().inline_max_bytes);
    assert_eq!(
        out.text.lines().next(),
        Some("Verify running; job_id job-handoff-1; use job_wait [effects: applied]."),
        "unexpected top notice: {}",
        out.text
    );
    assert!(
        out.text.contains("Applied edits to 2 file(s):"),
        "{}",
        out.text
    );
    assert!(
        out.text.contains("Diff:") && out.text.contains("-pub fn compute(val: i32)"),
        "expected diff in job handoff: {}",
        out.text
    );
    assert!(
        out.text.contains("Syntax warnings (1 issue(s)):"),
        "expected syntax warnings in job handoff: {}",
        out.text
    );
    assert!(
        out.text.contains("[api-impact:") && out.text.contains("api.rs:compute [sig changed]"),
        "expected api-impact hint in job handoff: {}",
        out.text
    );
    let state = out.structured_content.as_ref().expect("structured state");
    assert_eq!(state["effects"], "applied");
    assert_eq!(state["verify_status"], "running");
    assert_eq!(state["verify"], "running");
    assert_eq!(state["tests"], "unknown");
    assert_eq!(state["job_id"], "job-handoff-1");

    // 2. Clipped multi-file handoff under tight byte budget still keeps notice, Diff, warnings, and api-impact.
    fs::write(&api_path, api_orig).expect("reset api.rs");
    fs::write(&broken_path, broken_orig).expect("reset broken.rs");
    let mut many_edits = vec![
        json!({
            "path": "api.rs",
            "hunks": [{ "target": "val: i32", "replacement": "val: u64" }]
        }),
        json!({
            "path": "broken.rs",
            "hunks": [{ "target": "    let ok = 1;", "replacement": "    let v = ;" }]
        }),
    ];
    for i in 0..25 {
        many_edits.push(json!({
            "path": format!("extra_{i:02}_padding_filename_for_clipping_budget_check.txt"),
            "create": format!("item {i}\n")
        }));
    }
    let tight_cfg = ToolRuntimeConfig {
        inline_max_bytes: 2_000,
        call_timeout_secs: 30,
        ..default_cfg()
    };
    let clipped = run_apply_edits_with_services(
        json!({
            "show_diff": true,
            "syntax_check": "warn",
            "verify": "sleep 1",
            "verify_foreground_wait_ms": 5,
            "edits": many_edits
        }),
        dir.path(),
        tight_cfg,
        Some(Arc::clone(&analyzer)),
        EditServices {
            verify_runner: Some(&runner),
            ..Default::default()
        },
    )
    .await;
    assert!(
        !clipped.is_error,
        "clipped handoff failed: {}",
        clipped.text
    );
    assert!(
        clipped.text.len() <= tight_cfg.inline_max_bytes,
        "exceeded max_bytes: {}",
        clipped.text.len()
    );
    assert_eq!(
        clipped.text.lines().next(),
        Some("Verify running; job_id job-handoff-1; use job_wait [effects: applied]."),
        "unexpected clipped top notice: {}",
        clipped.text
    );
    assert!(
        clipped.text.contains("omitted"),
        "expected compacted summary omission notice under tight budget: {}",
        clipped.text
    );
    assert!(
        clipped.text.contains("Diff:"),
        "expected Diff in clipped job handoff: {}",
        clipped.text
    );
    assert!(
        clipped.text.contains("Syntax warnings"),
        "expected Syntax warnings in clipped job handoff: {}",
        clipped.text
    );
    assert!(
        clipped.text.contains("[api-impact:"),
        "expected [api-impact: in clipped job handoff: {}",
        clipped.text
    );
    let clipped_state = clipped.structured_content.as_ref().expect("clipped state");
    assert_eq!(clipped_state["effects"], "applied");
    assert_eq!(clipped_state["verify_status"], "running");
    assert_eq!(clipped_state["job_id"], "job-handoff-1");

    // 3. No-op handoff reports effects="none" in both text notice and structured_content.
    let noop = run_apply_edits_with_services(
        json!({
            "verify": "sleep 1",
            "verify_foreground_wait_ms": 5,
            "edits": [{
                "path": "api.rs",
                "hunks": [{ "target": "pub fn compute", "replacement": "pub fn compute" }]
            }]
        }),
        dir.path(),
        default_cfg(),
        Some(analyzer),
        EditServices {
            verify_runner: Some(&runner),
            ..Default::default()
        },
    )
    .await;
    assert!(!noop.is_error, "noop handoff failed: {}", noop.text);
    assert_eq!(
        noop.text.lines().next(),
        Some("Verify running; job_id job-handoff-1; use job_wait [effects: none].")
    );
    let noop_state = noop.structured_content.as_ref().expect("noop state");
    assert_eq!(noop_state["effects"], "none");
    assert_eq!(noop_state["verify_status"], "running");
    assert_eq!(noop_state["job_id"], "job-handoff-1");
}

#[tokio::test]
async fn verify_foreground_wait_ms_requires_host_runner_and_call_timeout_zero_uses_mcp_budget() {
    use crate::parse::validation::prepare_batch_entries;
    use crate::{
        EditServices, VerifyRequest, VerifyResult, VerifyRunner, run_apply_edits_with_services,
    };
    use agyrs_core::limits::{DEFAULT_VERIFY_TIMEOUT_MS, MCP_CALL_BUDGET_SEC};
    use agyrs_core::process::ExecOutput;
    use agyrs_verify::prepare_executed_verify;
    use parking_lot::Mutex;
    use std::future::Future;
    use std::pin::Pin;
    use std::time::{Duration, Instant};

    let dir = TestDir::new("fg-wait-and-zero-budget");
    let file = dir.path().join("app.txt");
    fs::write(&file, "v = 1\n").expect("seed app.txt");

    // 1. Live edit with verify_foreground_wait_ms and verify_runner = None must fail closed with [effects: none].
    let missing_service = run_apply_edits(
        json!({
            "verify": "echo ok",
            "verify_foreground_wait_ms": 50,
            "edits": [{ "path": "app.txt", "hunks": [{ "target": "v = 1", "replacement": "v = 2" }] }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(missing_service.is_error);
    assert_eq!(
        missing_service.text,
        "verify_foreground_wait_ms requires job_wait. Omit it for synchronous verification. [effects: none]"
    );
    let state = missing_service
        .structured_content
        .as_ref()
        .expect("structured state");
    assert_eq!(state["effects"], "none");
    assert_eq!(state["verify_status"], "skipped");
    assert_eq!(fs::read_to_string(&file).expect("unchanged"), "v = 1\n");

    // dry_run with verify_foreground_wait_ms does not require a host background job service.
    let dry_ok = run_apply_edits(
        json!({
            "dry_run": true,
            "verify": "echo ok",
            "verify_foreground_wait_ms": 50,
            "edits": [{ "path": "app.txt", "hunks": [{ "target": "v = 1", "replacement": "v = 2" }] }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!dry_ok.is_error, "dry_run must succeed: {}", dry_ok.text);
    assert_eq!(fs::read_to_string(&file).expect("unchanged"), "v = 1\n");

    // 2. call_timeout_secs == 0 falls back to MCP_CALL_BUDGET_SEC in prepare_request_batch and runtime deadline.
    let zero_cfg = ToolRuntimeConfig {
        call_timeout_secs: 0,
        ..default_cfg()
    };
    let default_batch = prepare_batch_entries(
        &json!({
            "verify": "echo ok",
            "edits": [{ "path": "app.txt", "hunks": [{ "target": "v = 1", "replacement": "v = 2" }] }]
        }),
        dir.path(),
        zero_cfg,
    )
    .expect("prepare default verify timeout");
    assert_eq!(default_batch.verify_timeout_ms, DEFAULT_VERIFY_TIMEOUT_MS);

    let explicit_batch = prepare_batch_entries(
        &json!({
            "verify": "echo ok",
            "verify_timeout_ms": 90_000,
            "edits": [{ "path": "app.txt", "hunks": [{ "target": "v = 1", "replacement": "v = 2" }] }]
        }),
        dir.path(),
        zero_cfg,
    )
    .expect("prepare explicit verify timeout");
    assert_eq!(explicit_batch.verify_timeout_ms, 90_000);
    assert!(explicit_batch.verify_timeout_ms <= MCP_CALL_BUDGET_SEC * 1_000);

    struct DeadlineRecorder(Mutex<Option<Instant>>);
    impl VerifyRunner for DeadlineRecorder {
        fn run<'a>(
            &'a self,
            request: VerifyRequest<'a>,
        ) -> Pin<Box<dyn Future<Output = VerifyResult> + Send + 'a>> {
            *self.0.lock() = Some(request.deadline);
            Box::pin(async move {
                VerifyResult {
                    executed: prepare_executed_verify(
                        request.command,
                        ExecOutput {
                            exit_code: Some(0),
                            stdout: "ok".into(),
                            stderr: String::new(),
                            timed_out: false,
                            error: None,
                        },
                        1,
                        request.max_bytes,
                    ),
                    job_id: None,
                    log_id: None,
                    pending_log: None,
                    capture_truncated: false,
                }
            })
        }
    }

    let entered = Instant::now();
    let recorder = DeadlineRecorder(Mutex::new(None));
    let out = run_apply_edits_with_services(
        json!({
            "verify": "dummy",
            "verify_timeout_ms": 30_000,
            "edits": [{ "path": "app.txt", "hunks": [{ "target": "v = 1", "replacement": "v = 2" }] }]
        }),
        dir.path(),
        zero_cfg,
        None,
        EditServices {
            verify_runner: Some(&recorder),
            entered_at: Some(entered),
            ..Default::default()
        },
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    let seen = recorder.0.lock().expect("recorded deadline");
    assert_eq!(
        seen.saturating_duration_since(entered),
        Duration::from_secs(30)
    );
}

#[tokio::test]
async fn strict_syntax_does_not_suppress_moved_error_inside_ambiguous_shared_line_children() {
    let dir = TestDir::new("strict-syntax-ambiguous-children");
    let before = concat!(
        "mod m1 {\n",
        "    fn a() {} fn b() { let broken = ; }\n",
        "}\n",
        "mod m2 {\n",
        "    fn ok() {}\n",
        "}\n",
    );
    let after = concat!(
        "mod m1 {\n",
        "    fn a() {} fn b() { let ok = 1; }\n",
        "}\n",
        "mod m2 {\n",
        "    fn a() {} fn b() { let broken = ; }\n",
        "}\n",
    );
    std::fs::write(dir.path().join("lib.rs"), before).unwrap();
    let out = run_apply_edits_with_provider(
        json!({
            "syntax_check": "strict",
            "edits": [{ "path": "lib.rs", "overwrite": true, "create": after }]
        }),
        dir.path(),
        default_cfg(),
        Some(Arc::new(TreeSitterAstAnalyzer)),
    )
    .await;
    assert!(
        out.is_error && out.text.contains("[effects: none]"),
        "moving syntax error across modules with shared-line child declarations must fail closed:\n{}",
        out.text
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("lib.rs")).unwrap(),
        before
    );
}
