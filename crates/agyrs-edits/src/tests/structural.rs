use super::{TestDir, default_cfg};
use crate::commit::cas::verify_plans_unchanged_on_disk;
use crate::parse::validation::prepare_batch_entries;
use crate::plan::planner::{HunkOptions, plan_batch_entries};
use crate::{EditServices, run_apply_edits_with_services, run_checkpoint};
use agyrs_core::encoding::{DetectedEncoding, encode_text_buffer};
use agyrs_core::rev::content_rev;
use agyrs_core::{ToolOutput, ToolRuntimeConfig, workspace::WorkspaceEngine};
use agyrs_outline::TreeSitterAstAnalyzer;
use serde_json::{Value, json};
use std::fs;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

fn config() -> ToolRuntimeConfig {
    ToolRuntimeConfig {
        workspace_engine: Some(WorkspaceEngine::global()),
        ..default_cfg()
    }
}

fn edit(path: &str, source: &str, pattern: &str, replacement: &str) -> Value {
    json!({
        "path": path,
        "expected_rev": content_rev(&source.replace("\r\n", "\n")),
        "ast": {"language":"typescript", "pattern":pattern, "replacement":replacement}
    })
}

async fn apply(dir: &TestDir, args: Value) -> ToolOutput {
    run_apply_edits_with_services(
        args,
        dir.path(),
        config(),
        Some(Arc::new(TreeSitterAstAnalyzer)),
        EditServices::default(),
    )
    .await
}

#[test]
fn null_ast_keeps_ordinary_edit_defaults() {
    let args = json!({"edits":[{"path":"a","create":"x","ast":null}]});
    let parsed = crate::parse_apply_edits_from_json(&args, 4_096).expect("null optional field");
    assert!(parsed.edits[0].ast.is_none());
    assert!(!parsed.strict_rev);
    assert_eq!(parsed.syntax_check, crate::SyntaxCheckMode::Warn);
}

#[tokio::test]
async fn preview_commit_and_rollback_one_mixed_transaction() {
    let dir = TestDir::new("ast-transaction");
    let first = dir.path().join("first.ts");
    let second = dir.path().join("other.ts");
    let source = "const 名 = '汉😀'; old(名); old(1 + 2);\r\n// old(名)\nconst text = 'old(名)';\r\nkeep();\n";
    let expected = "const 名 = '汉😀'; next(名); next(1 + 2);\r\n// old(名)\nconst text = 'old(名)';\r\ndone();\n";
    let original_bytes = encode_text_buffer(source, DetectedEncoding::Utf16Le, true);
    fs::write(&first, &original_bytes).expect("seed UTF-16LE BOM");
    let other = "old(7);\r\nold(8);\r\n";
    fs::write(&second, format!("\u{feff}{other}")).expect("seed UTF-8 BOM");
    let mut args = json!({"dry_run": true, "edits":[
        edit("first.ts", source, "old($X)", "next($X)"),
        {"path":"first.ts", "target":"keep();", "replacement":"done();"},
        edit("other.ts", other, "old(7)", "newName(7)"),
        edit("other.ts", other, "old(8)", "newName(8)"),
    ]});
    let preview = apply(&dir, args.clone()).await;
    assert!(!preview.is_error, "{}", preview.text);
    let state = preview.structured_content.expect("preview receipt");
    assert_eq!(state["write"], "preview");
    assert_eq!(state["effects"], "none");
    assert_eq!(state["syntax"], "passed");
    assert!(preview.text.contains("next(1 + 2)"), "{}", preview.text);
    assert!(preview.text.contains("AST: 2 matches"));
    assert_eq!(fs::read(&first).expect("unchanged"), original_bytes);
    assert_eq!(
        fs::read_to_string(&second).expect("unchanged"),
        format!("\u{feff}{other}")
    );
    args["dry_run"] = json!(false);
    let committed = apply(&dir, args).await;
    assert!(!committed.is_error, "{}", committed.text);
    assert!(committed.text.contains("[tx: t"));
    assert_eq!(
        committed.structured_content.expect("receipt")["effects"],
        "applied"
    );
    assert_eq!(
        fs::read(&first).expect("modified"),
        encode_text_buffer(expected, DetectedEncoding::Utf16Le, true)
    );
    assert_eq!(
        fs::read_to_string(&second).expect("modified"),
        "\u{feff}newName(7);\r\nnewName(8);\r\n"
    );
    let rollback = run_checkpoint(
        json!({"action":"rollback","target":"last"}),
        dir.path(),
        config(),
    )
    .await;
    assert!(!rollback.is_error, "{}", rollback.text);
    assert_eq!(fs::read(&first).expect("reverted"), original_bytes);
    assert_eq!(
        fs::read_to_string(&second).expect("reverted"),
        format!("\u{feff}{other}")
    );
}

#[tokio::test]
async fn repeated_capture_and_symbol_edits_share_the_original_snapshot() {
    let dir = TestDir::new("ast-symbol");
    let path = dir.path().join("src.ts");
    let source = "function phase() { return 1; }\r\ncheck(变量, 变量); check(变量, 0);\r\n";
    let bytes = |text: &str| encode_text_buffer(text, DetectedEncoding::Gb18030, false);
    assert!(std::str::from_utf8(&bytes(source)).is_err());
    fs::write(&path, bytes(source)).expect("seed GB18030");
    let mut op = edit("src.ts", source, "check($X, $X)", "same($X)");
    op["replace_symbol"] = json!("phase");
    op["replacement"] = json!("function phase() { check(1, 1); }");
    let out = apply(&dir, json!({"edits":[op]})).await;
    assert!(!out.is_error, "{}", out.text);
    assert_eq!(
        fs::read(&path).expect("updated"),
        bytes("function phase() { check(1, 1); }\r\nsame(变量); check(变量, 0);\r\n")
    );
}

#[tokio::test]
async fn rejects_overlaps_chaining_and_stale_revisions_as_a_batch() {
    let dir = TestDir::new("ast-conflicts");
    let path = dir.path().join("src.ts");
    let source = "old(old(1)); other(2);\n";
    fs::write(&path, source).expect("seed");
    let op = edit("src.ts", source, "other($X)", "next($X)");
    let mut stale = op.clone();
    stale["expected_rev"] = json!(content_rev("previous"));
    for (mut edits, expected) in [
        (vec![edit("src.ts", source, "old($X)", "x($X)")], "overlap"),
        (vec![op.clone(), op.clone()], "overlap"),
        (
            vec![
                op.clone(),
                json!({"path":"src.ts","target":"other","replacement":"next"}),
            ],
            "overlap",
        ),
        (
            vec![op.clone(), edit("src.ts", source, "next($X)", "done($X)")],
            "no matches",
        ),
        (vec![stale], "expected_rev"),
    ] {
        edits.push(json!({"path":"never.ts", "create":"ok();"}));
        let out = apply(&dir, json!({"edits":edits})).await;
        assert!(out.is_error && out.text.contains(expected), "{}", out.text);
        assert_eq!(out.structured_content.expect("receipt")["effects"], "none");
        assert_eq!(fs::read_to_string(&path).expect("unchanged"), source);
        assert!(!dir.path().join("never.ts").exists());
    }
}

#[tokio::test]
async fn inferred_ast_language_formats_every_file_and_rechecks_final_syntax() {
    let dir = TestDir::new("ast-inferred-format");
    let bin = dir.path().join("node_modules/.bin");
    fs::create_dir_all(&bin).expect("mkdir");
    let formatter = bin.join("biome.cmd");
    let source = "export const a=old(1);\r\n";
    let paths = ["a.ts", "b.mts", "c.cts", "d.jsx", "e.tsx"];
    let mut edits = Vec::new();
    for name in paths {
        fs::write(dir.path().join(name), format!("\u{feff}{source}")).expect("seed");
        edits.push(json!({
            "path":name, "expected_rev":content_rev(&source.replace("\r\n", "\n")),
            "ast":{"pattern":"old($X)", "replacement":"next($X)", "expected_matches":1}
        }));
    }
    let mut request = json!({"format":true, "edits":edits});
    fs::write(&formatter, "@echo off\r\necho export const a = ;\r\n").expect("invalid formatter");
    let rejected = apply(&dir, request.clone()).await;
    assert!(
        rejected.is_error && rejected.text.contains("Syntax check failed"),
        "{}",
        rejected.text
    );
    for name in paths {
        assert_eq!(
            fs::read_to_string(dir.path().join(name)).expect("unchanged"),
            format!("\u{feff}{source}")
        );
    }
    fs::write(
        &formatter,
        "@echo off\r\necho export const a = next(1);\r\n",
    )
    .expect("formatter");
    request["dry_run"] = json!(true);
    request["preview_format"] = json!(true);
    let preview = apply(&dir, request.clone()).await;
    assert!(
        !preview.is_error && preview.text.contains("formatted: biome"),
        "{}",
        preview.text
    );
    let plan = preview.structured_content.expect("receipt")["plan_id"].clone();
    assert!(plan.is_string());
    request["dry_run"] = json!(false);
    request["preview_format"] = json!(false);
    request["plan_id"] = plan;
    let out = apply(&dir, request).await;
    assert!(!out.is_error, "{}", out.text);
    for name in paths {
        assert_eq!(
            fs::read_to_string(dir.path().join(name)).expect("updated"),
            "\u{feff}export const a = next(1);\r\n"
        );
    }
}

#[test]
fn inferred_ast_language_uses_path_and_rejects_unknown_extensions() {
    for (path, language) in [
        ("app.PYI", "py"),
        ("main.hpp", "cpp"),
        ("module.psm1", "powershell"),
        ("view.tsx", "tsx"),
    ] {
        let args = json!({"edits":[{"path":path,"expected_rev":"000000000000", "ast":{"pattern":"old", "replacement":"new"}}]});
        let parsed = crate::parse_apply_edits_from_json(&args, 4096).expect("infer language");
        assert_eq!(
            parsed.edits[0].ast.as_ref().expect("ast").language,
            language
        );
        assert!(parsed.strict_rev);
        assert_eq!(parsed.syntax_check, crate::SyntaxCheckMode::Strict);
    }
    let args = json!({"edits":[{"path":"a.txt", "expected_rev":"000000000000", "ast":{"pattern":"old", "replacement":"new"}}]});
    let out = crate::parse_apply_edits_from_json(&args, 4096).expect_err("unknown language");
    assert!(out.text.contains("ast.language"), "{}", out.text);
}

#[tokio::test]
async fn rejects_invalid_parameters_language_and_syntax_even_in_preview() {
    let dir = TestDir::new("ast-validation");
    let path = dir.path().join("src.ts");
    let source = "old(1);\n";
    fs::write(&path, source).expect("seed");
    let op = edit("src.ts", source, "old($X)", "next($X)");
    for (key, value, expected) in [
        ("/expected_rev", Value::Null, "expected_rev"),
        ("/ast/language", json!("other"), "language"),
        ("/ast/language", json!("python"), "language"),
        ("/ast/pattern", json!("old(("), "pattern"),
        ("/ast/replacement", json!("$MISSING"), "$MISSING"),
        ("/ast/replacement", json!("next("), "Syntax check failed"),
        ("/ast", json!({"start_line":1}), "ast.start_line"),
    ] {
        let mut invalid = op.clone();
        *invalid.pointer_mut(key).expect("field") = value;
        for dry_run in [true, false] {
            let out = apply(&dir, json!({"dry_run":dry_run,"edits":[invalid]})).await;
            assert!(out.is_error && out.text.contains(expected), "{}", out.text);
            assert_eq!(out.structured_content.expect("receipt")["effects"], "none");
        }
    }
    for (key, value) in [
        ("syntax_check", json!("warn")),
        ("syntax_check", json!(false)),
        ("strict_rev", json!(false)),
        ("preview_format", json!(true)),
        ("best_effort", json!(true)),
    ] {
        let out = apply(&dir, json!({key:value,"edits":[op]})).await;
        assert!(out.is_error && out.text.contains(key), "{}", out.text);
    }
    for action in [
        json!({"rename_to":"out.txt"}),
        json!({"delete":true}),
        json!({"create":"out"}),
        json!({"patch":"@@ -1,1 +1,1 @@\n-old(1);\n+next(1);\n"}),
    ] {
        let mut other = action;
        other["path"] = json!("src.ts");
        let out = apply(&dir, json!({"edits":[op,other]})).await;
        assert!(out.is_error, "{}", out.text);
    }
    assert_eq!(fs::read_to_string(&path).expect("unchanged"), source);
}

#[tokio::test]
async fn refuses_truncated_match_sets_cancellation_and_read_only_targets() {
    let dir = TestDir::new("ast-limits");
    let path = dir.path().join("src.ts");
    let source = "old(1);\n".repeat(1_001);
    fs::write(&path, &source).expect("seed");
    let args = json!({"edits":[edit("src.ts", &source, "old($X)", "next($X)")]});
    let out = apply(&dir, args.clone()).await;
    assert!(
        out.is_error && out.text.contains("1000 matches"),
        "{}",
        out.text
    );
    let cancel = CancellationToken::new();
    cancel.cancel();
    let read_only = [dir.path().to_owned()];
    for (services, expected) in [
        (
            EditServices {
                cancel: Some(&cancel),
                ..Default::default()
            },
            "cancelled",
        ),
        (
            EditServices {
                extra_read_only_dirs: &read_only,
                ..Default::default()
            },
            "read-only",
        ),
    ] {
        let out = run_apply_edits_with_services(
            args.clone(),
            dir.path(),
            config(),
            Some(Arc::new(TreeSitterAstAnalyzer)),
            services,
        )
        .await;
        assert!(out.is_error && out.text.contains(expected), "{}", out.text);
        assert_eq!(out.structured_content.expect("receipt")["effects"], "none");
    }
    assert_eq!(fs::read_to_string(&path).expect("unchanged"), source);
}

#[test]
fn cas_verifies_bytes_after_ast_planning_even_with_same_length_and_mtime() {
    let dir = TestDir::new("ast-cas");
    let path = dir.path().join("src.ts");
    let source = "old(1);\n";
    fs::write(&path, source).expect("seed");
    let set_time = || {
        fs::File::options()
            .write(true)
            .open(&path)
            .expect("file")
            .set_modified(std::time::SystemTime::UNIX_EPOCH)
            .expect("mtime");
    };
    set_time();
    let plan = |replacement| {
        let args = json!({"edits":[edit("src.ts", source, "old($X)", replacement)]});
        let batch = prepare_batch_entries(&args, dir.path(), default_cfg()).expect("prepare");
        let (plans, errors) = plan_batch_entries(
            &batch.all_entries,
            HunkOptions {
                analyzer: Some(&TreeSitterAstAnalyzer),
                strict_rev: batch.strict_rev,
                cancel: None,
            },
            &Default::default(),
        );
        assert!(errors.is_empty(), "{errors:?}");
        plans
    };
    let changed = plan("next($X)");
    let identical = plan("old($X)");
    assert!(identical[0].is_no_op);
    fs::write(&path, "old(2);\n").expect("external change");
    set_time();
    for plans in [changed, identical] {
        let result = verify_plans_unchanged_on_disk(plans, &Default::default());
        assert_eq!(result.failures.len(), 1);
        assert!(result.fresh_plans.is_empty());
    }
}

#[tokio::test]
async fn expansion_requires_both_a_bounded_render_and_a_supported_syntax_gate() {
    let dir = TestDir::new("ast-expansion");
    let path = dir.path().join("src.ts");
    let source = "old(1);\n".repeat(700);
    fs::write(&path, &source).expect("seed");
    for (size, error) in [
        (16_000, "byte budget"),
        (3_100, "requires an available syntax check"),
    ] {
        let replacement = format!("next('{}', $X)", "a".repeat(size));
        let op = edit("src.ts", &source, "old($X)", &replacement);
        let out = apply(&dir, json!({"edits":[op]})).await;
        assert!(out.is_error && out.text.contains(error), "{}", out.text);
        assert_eq!(out.structured_content.expect("receipt")["effects"], "none");
        assert_eq!(fs::read_to_string(&path).expect("unchanged"), source);
    }
}
