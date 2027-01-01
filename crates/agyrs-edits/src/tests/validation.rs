//! Phase 0 argument validation, corruption diagnostics, and typed request entry tests.

use super::{TestDir, default_cfg, mock_syntax_analyzer};
use crate::{
    ApplyEditsRequest, EditHunk, FileEditInput, MAX_EDITS_PER_CALL, SyntaxCheckMode, VerifySpec,
    parse_apply_edits_from_json, run_apply_edits, run_apply_edits_request,
};
use agyrs_core::NoopAstAnalyzer;
use serde_json::json;
use std::fs;
use std::sync::Arc;

#[tokio::test]
async fn edit_field_aliases_suggest_canonical_keys_without_applying_them() {
    let dir = TestDir::new("edit-field-hints");
    let path = dir.path().join("a.txt");
    fs::write(&path, "old").expect("seed");
    for edit in [
        json!({"file_path":"a.txt", "rev":"000000000000", "old_str":"old", "new_str":"new"}),
        json!({"path":"a.txt", "hunks":[{"old_str":"old", "new_str":"new"}]}),
    ] {
        let is_entry = edit.get("file_path").is_some();
        let out = run_apply_edits(json!({"edits":[edit]}), dir.path(), default_cfg()).await;
        assert!(out.is_error, "{}", out.text);
        let mut hints = vec![("old_str", "target"), ("new_str", "replacement")];
        if is_entry {
            hints.extend([("file_path", "path"), ("rev", "expected_rev")]);
        }
        for (wrong, correct) in hints {
            assert!(
                out.text
                    .contains(&format!("'{wrong}' (did you mean '{correct}'?)")),
                "{}",
                out.text
            );
        }
        assert_eq!(fs::read_to_string(&path).expect("unchanged"), "old");
    }
}

#[tokio::test]
async fn edit_conflict_identifies_the_requested_operation() {
    let dir = TestDir::new("edit-conflict");
    for (edit, expected) in [
        (
            json!({"path":"a.rs", "create":"new", "symbol_edits":[{"delete_symbol":"old"}]}),
            "'create' cannot be combined with 'symbol_edits'",
        ),
        (
            json!({"path":"a.json", "delete":true, "config_path":"/key", "replacement":"1"}),
            "'delete: true' cannot be combined with 'config_path'",
        ),
    ] {
        let out = run_apply_edits(json!({"edits":[edit]}), dir.path(), default_cfg()).await;
        assert!(out.is_error && out.text.contains(expected), "{}", out.text);
    }
}

#[tokio::test]
async fn invalid_revision_type_reports_the_entry_without_writing_any_edit() {
    let dir = TestDir::new("bad-rev-type");
    let file = dir.path().join("first.txt");
    fs::write(&file, "old").expect("seed");
    let out = run_apply_edits(
        json!({
            "toolSummary": "PRIVATE_SUMMARY",
            "edits": [
                {"path":"first.txt", "target":"old", "replacement":"PRIVATE_TEXT", "expected_rev":null},
                {"path":"second.txt", "create":"PRIVATE_TEXT", "expected_rev":{"token":"PRIVATE_REV"}}
            ]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        out.is_error && out.text.contains("[effects: none]"),
        "{}",
        out.text
    );
    assert!(
        out.text
            .contains("second.txt: 'edits[1].expected_rev' must be a string (got object)"),
        "{}",
        out.text
    );
    assert!(!out.text.contains("PRIVATE_"), "{}", out.text);
    assert_eq!(fs::read_to_string(file).unwrap(), "old");
    assert!(!dir.path().join("second.txt").exists());
}

#[test]
fn invalid_edit_fields_use_the_input_index_once_and_hide_values() {
    let args = json!({"edits":[
        {"rename_to":{"token":"PRIVATE_PATH"}},
        {"path":"second.txt", "create":42, "overwrite":"PRIVATE_VALUE",
         "delete":[], "allow_truncation":{}, "rename_to":false}
    ]});
    let err = parse_apply_edits_from_json(&args, 4096).expect_err("invalid field types");
    for message in [
        "edits[0] 'rename_to' must be a non-empty string path (got object)",
        "second.txt: 'edits[1].create' must be a string (got number)",
        "second.txt: 'edits[1].overwrite' must be a boolean (got string)",
        "second.txt: 'edits[1].allow_truncation' must be a boolean (got object)",
        "second.txt: 'edits[1].delete' must be a boolean (got array)",
        "second.txt: 'edits[1].rename_to' must be a non-empty string path (got boolean)",
    ] {
        assert!(err.text.contains(message), "{}", err.text);
    }
    assert!(!err.text.contains("PRIVATE_"), "{}", err.text);
}

#[test]
fn config_hunk_rejects_conflicting_fields_and_invalid_payloads() {
    for bad in [
        json!({"config_path":"/key", "replacement":"1", "target":"old"}),
        json!({"config_path":"/key", "replacement":"1", "insert":"after"}),
        json!({"config_path":"/key", "replacement":"1", "regex":true}),
        json!({"config_path":"/key", "replacement":"1", "start_line":1}),
        json!({"config_path":"/key", "replacement":1}),
        json!({"config_path":"/key"}),
        json!({"config_path":false, "replacement":"1"}),
    ] {
        let args = json!({"edits":[{"path":"a.json", "hunks":[bad]}]});
        let err = parse_apply_edits_from_json(&args, 4096).expect_err("invalid hunk");
        assert!(
            err.text.contains("hunk #1") && err.text.contains("config_path"),
            "{}",
            err.text
        );
    }
}

#[tokio::test]
async fn atomic_full_file_batch_write_and_limit_guard() {
    let dir = TestDir::new("batch-limit");
    let mut edits = Vec::new();
    for i in 0..MAX_EDITS_PER_CALL {
        let rel = format!("f_{i:02}.txt");
        fs::write(dir.path().join(&rel), format!("value = {i}\n")).expect("seed file");
        edits.push(json!({
            "path": rel,
            "hunks": [{ "target": format!("value = {i}"), "replacement": format!("value = {}", i + 100) }]
        }));
    }

    let out = run_apply_edits(json!({ "edits": edits }), dir.path(), default_cfg()).await;
    assert!(!out.is_error, "unexpected error: {}", out.text);
    assert!(
        out.text
            .contains(&format!("Applied edits to {MAX_EDITS_PER_CALL} file(s):"))
    );
    assert!(out.text.len() <= default_cfg().inline_max_bytes);
    for i in 0..MAX_EDITS_PER_CALL {
        let content = fs::read_to_string(dir.path().join(format!("f_{i:02}.txt"))).expect("read");
        assert_eq!(content, format!("value = {}\n", i + 100));
    }

    // One entry above the limit must be rejected without touching disk.
    let mut too_many = Vec::new();
    for i in 0..=MAX_EDITS_PER_CALL {
        too_many.push(json!({ "path": format!("x_{i}.txt"), "create": "x" }));
    }
    let reject = run_apply_edits(json!({ "edits": too_many }), dir.path(), default_cfg()).await;
    assert!(reject.is_error);
    assert!(
        reject
            .text
            .contains(&format!("at most {MAX_EDITS_PER_CALL}"))
    );
}

#[tokio::test]
async fn corrupted_arguments_conflicts_and_mismatch_diagnostics() {
    let dir = TestDir::new("diagnostics");
    let file = dir.path().join("sample.ts");
    fs::write(
        &file,
        "const alpha = 1;\nconst beta = 2;\nconst alpha = 1;\n",
    )
    .expect("write");

    // 1. Host-corrupted edits array (collapsed to [true])
    let corr1 = run_apply_edits(json!({ "edits": [true] }), dir.path(), default_cfg()).await;
    assert!(corr1.is_error);
    assert!(
        corr1
            .text
            .contains("nested argument serialization corruption")
    );
    assert!(corr1.text.contains("edits[0]"));

    // 2. Host-corrupted hunks array (collapsed to [null])
    let corr2 = run_apply_edits(
        json!({
            "edits": [{ "path": "sample.ts", "hunks": [null] }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(corr2.is_error);
    assert!(
        corr2
            .text
            .contains("nested argument serialization corruption")
    );
    assert!(corr2.text.contains("edits[0].hunks[0]"));
    for out in [&corr1, &corr2] {
        assert!(out.text.contains("expected JSON types"), "{}", out.text);
        assert!(out.text.contains("one apply_edits call"), "{}", out.text);
        assert!(!out.text.contains("edit_file") && !out.text.contains("write_file"));
    }

    // 3. Stringified JSON array works
    let dry = run_apply_edits(
        json!({
            "dry_run": true,
            "show_diff": true,
            "edits": "[{\"path\":\"sample.ts\",\"hunks\":[{\"target\":\"const beta = 2;\",\"replacement\":\"const beta = 20;\"}]}]"
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!dry.is_error, "dry run failed: {}", dry.text);
    assert!(dry.text.contains("Dry run validated 1 file(s)"));
    assert!(dry.text.contains("-const beta = 2;"));
    assert!(dry.text.contains("+const beta = 20;"));
    assert!(
        fs::read_to_string(&file)
            .expect("read")
            .contains("const beta = 2;")
    );

    // 4. Ambiguous match reports line numbers + preview
    let ambig = run_apply_edits(
        json!({
            "edits": [{
                "path": "sample.ts",
                "hunks": [{ "target": "const alpha = 1;", "replacement": "const alpha = 9;" }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(ambig.is_error);
    assert!(ambig.text.contains("matched 2 times (lines: 1, 3)"));

    // 5. Closest-region + char-level diff diagnostic on typo
    let miss = run_apply_edits(
        json!({
            "edits": [{
                "path": "sample.ts",
                "hunks": [{ "target": "const betaa = 2;", "replacement": "const beta = 3;" }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(miss.is_error);
    assert!(miss.text.contains("Closest match near line 2"));
    assert!(miss.text.contains("Diff L2:"));

    // 6. Conflicting rename_to destinations within batch
    fs::write(dir.path().join("r1.txt"), "1\n").expect("r1");
    fs::write(dir.path().join("r2.txt"), "2\n").expect("r2");
    let conflict = run_apply_edits(
        json!({
            "edits": [
                { "path": "r1.txt", "rename_to": "same.txt" },
                { "path": "r2.txt", "rename_to": "same.txt" }
            ]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(conflict.is_error);
    assert!(conflict.text.contains("conflicts with another edit"));

    // 7. Windows reserved device name rejected on Windows
    let dev = run_apply_edits(
        json!({
            "edits": [{ "path": "CON.txt", "create": "nope" }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(dev.is_error);
    assert!(dev.text.contains("Windows reserved device name"));

    // 8. Legacy alias `newText` is loudly rejected while missing `target` is still reported.
    let both_bad = run_apply_edits(
        json!({
            "edits": [{
                "path": "sample.ts",
                "hunks": [{ "replacement": "a", "newText": "b" }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(both_bad.is_error);
    assert!(
        both_bad
            .text
            .contains("Unknown parameter 'newText' (did you mean 'replacement'?)")
    );
    assert!(
        both_bad
            .text
            .contains("'target' must be a non-empty string")
    );
}

#[tokio::test]
async fn allow_truncation_requires_an_explicit_boolean_on_a_whole_file_overwrite() {
    let dir = TestDir::new("allow-truncation-input");
    let path = dir.path().join("a.txt");
    let original = "line\n".repeat(60);
    fs::write(&path, &original).expect("seed");
    for edit in [
        json!({"path":"a.txt", "create":"...", "overwrite":true, "allow_truncation":"true"}),
        json!({"path":"a.txt", "create":"...", "allow_truncation":true}),
        json!({"path":"a.txt", "delete":true, "allow_truncation":true}),
        json!({"path":"a.txt", "rename_to":"b.txt", "overwrite":true, "allow_truncation":true}),
    ] {
        let out = run_apply_edits(json!({"edits":[edit]}), dir.path(), default_cfg()).await;
        assert!(
            out.is_error && out.text.contains("allow_truncation"),
            "{}",
            out.text
        );
        assert_eq!(fs::read_to_string(&path).expect("original"), original);
    }
    let mut request = ApplyEditsRequest {
        edits: vec![FileEditInput {
            path: "a.txt".into(),
            create: Some("...".into()),
            overwrite: true,
            ..Default::default()
        }],
        ..Default::default()
    };
    let blocked = run_apply_edits_request(request.clone(), dir.path(), default_cfg(), None).await;
    assert!(blocked.is_error && blocked.text.contains("allow_truncation: true"));
    assert_eq!(fs::read_to_string(&path).expect("original"), original);
    request.edits[0].allow_truncation = true;
    let allowed = run_apply_edits_request(request, dir.path(), default_cfg(), None).await;
    assert!(!allowed.is_error, "{}", allowed.text);
    assert_eq!(fs::read(&path).expect("intentional overwrite"), b"...");
}

#[tokio::test]
async fn run_apply_edits_request_typed_entry_applies_edits_and_runs_verify() {
    let dir = TestDir::new("typed-req");
    let target_file = dir.path().join("main.rs");
    fs::write(&target_file, "fn main() {\n    let v = 1;\n}\n").expect("seed main.rs");

    let req = ApplyEditsRequest {
        edits: vec![
            FileEditInput {
                path: "main.rs".to_string(),
                hunks: vec![EditHunk {
                    target: "let v = 1;".to_string(),
                    replacement: "let v = 2;".to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            },
            FileEditInput {
                path: "notes.txt".to_string(),
                create: Some("created via typed request\n".to_string()),
                ..Default::default()
            },
        ],
        show_diff: true,
        syntax_check: SyntaxCheckMode::Strict,
        verify: Some(VerifySpec {
            record: false,
            shell: None,
            foreground_wait_ms: None,
            command: "echo typed-ok".to_string(),
            cwd: None,
            timeout_ms: Some(15_000),
        }),
        ..Default::default()
    };

    let out = run_apply_edits_request(req, dir.path(), default_cfg(), mock_syntax_analyzer()).await;
    assert!(!out.is_error, "typed request failed: {}", out.text);
    assert!(out.text.contains("Applied edits to 2 file(s):"));
    assert!(out.text.contains("Verify [PASS"));
    assert!(out.text.contains("Diff:"));
    assert_eq!(
        fs::read_to_string(&target_file).expect("read"),
        "fn main() {\n    let v = 2;\n}\n"
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("notes.txt")).expect("read"),
        "created via typed request\n"
    );

    // JSON parser round-trip into typed request works with NoopAstAnalyzer.
    let parsed = parse_apply_edits_from_json(
        &json!({
            "dry_run": true,
            "edits": [{ "path": "notes.txt", "hunks": [{ "target": "typed", "replacement": "json" }] }]
        }),
        default_cfg().inline_max_bytes,
    )
    .expect("parse valid json");
    let noop: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(NoopAstAnalyzer);
    let dry_out = run_apply_edits_request(parsed, dir.path(), default_cfg(), Some(noop)).await;
    assert!(!dry_out.is_error, "dry_out: {}", dry_out.text);
    assert!(dry_out.text.contains("Dry run validated 1 file(s)"));
}

#[tokio::test]
async fn run_apply_edits_request_validates_limits_cwd_and_verify_cwd() {
    let dir = TestDir::new("typed-validate");

    // Empty edits rejected
    let empty = run_apply_edits_request(
        ApplyEditsRequest::default(),
        dir.path(),
        default_cfg(),
        None,
    )
    .await;
    assert!(empty.is_error);
    assert!(empty.text.contains("non-empty"));

    // Exceeding MAX_EDITS_PER_CALL rejected
    let too_many_edits = (0..=MAX_EDITS_PER_CALL)
        .map(|i| FileEditInput {
            path: format!("f_{i}.txt"),
            create: Some("x".to_string()),
            ..Default::default()
        })
        .collect();
    let over_limit = run_apply_edits_request(
        ApplyEditsRequest {
            edits: too_many_edits,
            ..Default::default()
        },
        dir.path(),
        default_cfg(),
        None,
    )
    .await;
    assert!(over_limit.is_error);
    assert!(
        over_limit
            .text
            .contains(&format!("at most {MAX_EDITS_PER_CALL}"))
    );

    // Invalid base cwd rejected
    let missing_cwd = dir.path().join("no-such-dir");
    let bad_cwd = run_apply_edits_request(
        ApplyEditsRequest {
            edits: vec![FileEditInput {
                path: "a.txt".to_string(),
                create: Some("hi".to_string()),
                ..Default::default()
            }],
            ..Default::default()
        },
        &missing_cwd,
        default_cfg(),
        None,
    )
    .await;
    assert!(bad_cwd.is_error);

    // Invalid verify.cwd rejected when !dry_run, ignored when dry_run
    let bad_verify_cwd = run_apply_edits_request(
        ApplyEditsRequest {
            edits: vec![FileEditInput {
                path: "a.txt".to_string(),
                create: Some("hi".to_string()),
                ..Default::default()
            }],
            verify: Some(VerifySpec {
                record: false,
                shell: None,
                foreground_wait_ms: None,
                command: "echo ok".to_string(),
                cwd: Some("nonexistent-sub".to_string()),
                timeout_ms: None,
            }),
            ..Default::default()
        },
        dir.path(),
        default_cfg(),
        None,
    )
    .await;
    assert!(bad_verify_cwd.is_error);
    assert!(bad_verify_cwd.text.contains("verify_cwd"));

    // Empty verify command rejected with unified 'verify' wording
    let empty_verify = run_apply_edits_request(
        ApplyEditsRequest {
            edits: vec![FileEditInput {
                path: "a.txt".to_string(),
                create: Some("hi".to_string()),
                ..Default::default()
            }],
            verify: Some(VerifySpec {
                record: false,
                shell: None,
                foreground_wait_ms: None,
                command: "   ".to_string(),
                cwd: None,
                timeout_ms: None,
            }),
            ..Default::default()
        },
        dir.path(),
        default_cfg(),
        None,
    )
    .await;
    assert!(empty_verify.is_error);
    assert!(empty_verify.text.contains("'verify'"));
    assert!(!empty_verify.text.contains("verify.command"));
}

#[tokio::test]
async fn unknown_parameters_are_rejected_with_suggestions_and_zero_side_effects() {
    let dir = TestDir::new("unknown-params");
    let file = dir.path().join("app.ts");
    let orig = "export function demo() {\n  const x = 1;\n  return x;\n}\n";
    fs::write(&file, orig).expect("seed app.ts");

    // 1. Legacy camelCase `dryRun` must be rejected with v4 suggestion without writing to disk.
    let top_legacy = run_apply_edits(
        json!({
            "dryRun": true,
            "edits": [{
                "path": "app.ts",
                "hunks": [{ "target": "const x = 1;", "replacement": "const x = 2;" }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(top_legacy.is_error, "dryRun must fail: {}", top_legacy.text);
    assert!(
        top_legacy.text.contains("[effects: none]")
            && top_legacy
                .text
                .contains("Unknown parameter 'dryRun' (did you mean 'dry_run'?)"),
        "unexpected top-level error: {}",
        top_legacy.text
    );
    assert_eq!(
        fs::read_to_string(&file).expect("read unchanged"),
        orig,
        "dryRun typo must never mutate disk"
    );

    // 2. Top-level typo suggests closest key; unrelated unknown key omits guess.
    let top_typo = run_apply_edits(
        json!({
            "show_dif": true,
            "totallyBogus": 123,
            "edits": [{
                "path": "app.ts",
                "hunks": [{ "target": "const x = 1;", "replacement": "const x = 2;" }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(top_typo.is_error);
    assert!(
        top_typo
            .text
            .contains("Unknown parameter 'show_dif' (did you mean 'show_diff'?)"),
        "expected typo suggestion: {}",
        top_typo.text
    );
    assert!(
        top_typo.text.contains("Unknown parameter 'totallyBogus'")
            && !top_typo
                .text
                .contains("Unknown parameter 'totallyBogus' (did you mean"),
        "unrelated key should not emit bogus suggestion: {}",
        top_typo.text
    );

    // 3. `verify` object unknown key `timeoutSec` rejected with v4 suggestion.
    let bad_verify = run_apply_edits(
        json!({
            "verify": { "command": "echo hi", "timeoutSec": 10 },
            "edits": [{
                "path": "app.ts",
                "hunks": [{ "target": "const x = 1;", "replacement": "const x = 2;" }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(bad_verify.is_error);
    assert!(
        bad_verify.text.contains("[effects: none]")
            && bad_verify
                .text
                .contains("Unknown parameter 'verify.timeoutSec' (did you mean 'timeout_ms'?)"),
        "unexpected verify unknown key error: {}",
        bad_verify.text
    );

    // 4. `edits[i]` unknown legacy key `renameTo` rejected without touching disk.
    let bad_entry = run_apply_edits(
        json!({
            "edits": [{
                "path": "app.ts",
                "renameTo": "renamed.ts"
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(bad_entry.is_error);
    assert!(
        bad_entry.text.contains("[effects: none]")
            && bad_entry
                .text
                .contains("Unknown parameter 'renameTo' (did you mean 'rename_to'?)"),
        "unexpected entry unknown key error: {}",
        bad_entry.text
    );
    assert!(file.exists() && !dir.path().join("renamed.ts").exists());

    // 5. Hunk legacy camelCase fields rejected with snake_case suggestions.
    let bad_hunk = run_apply_edits(
        json!({
            "edits": [{
                "path": "app.ts",
                "hunks": [{
                    "target": "export function demo() {",
                    "endTarget": "}",
                    "startLine": 1,
                    "endLine": 4,
                    "replaceAll": false,
                    "ignoreIndentation": false,
                    "regexFlags": "i",
                    "replacement": "export function demo() {\n  return 0;\n}"
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(bad_hunk.is_error);
    assert!(bad_hunk.text.contains("[effects: none]"));
    for expected in [
        "Unknown parameter 'endTarget' (did you mean 'end_target'?)",
        "Unknown parameter 'startLine' (did you mean 'start_line'?)",
        "Unknown parameter 'endLine' (did you mean 'end_line'?)",
        "Unknown parameter 'replaceAll' (did you mean 'replace_all'?)",
        "Unknown parameter 'ignoreIndentation' (did you mean 'ignore_indentation'?)",
        "Unknown parameter 'regexFlags' (did you mean 'regex_flags'?)",
    ] {
        assert!(
            bad_hunk.text.contains(expected),
            "missing '{expected}' in: {}",
            bad_hunk.text
        );
    }
    assert_eq!(
        fs::read_to_string(&file).expect("read unchanged after hunk err"),
        orig
    );

    // 6. Legacy hunk aliases (`oldText`/`newText`, `old_string`/`new_string`) are loudly rejected in v4; `toolSummary` remains accepted.
    let rejected_aliases = run_apply_edits(
        json!({
            "edits": [{
                "path": "app.ts",
                "hunks": [
                    { "oldText": "const x = 1;", "newText": "const x = 10;" },
                    { "old_string": "return x;", "new_string": "return x + 1;" }
                ]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(rejected_aliases.is_error);
    for expected in [
        "Unknown parameter 'oldText' (did you mean 'target'?)",
        "Unknown parameter 'newText' (did you mean 'replacement'?)",
        "Unknown parameter 'old_string' (did you mean 'target'?)",
        "Unknown parameter 'new_string' (did you mean 'replacement'?)",
    ] {
        assert!(
            rejected_aliases.text.contains(expected),
            "missing '{expected}' in: {}",
            rejected_aliases.text
        );
    }

    let host_summary_ok = run_apply_edits(
        json!({
            "toolSummary": "Update demo constant",
            "edits": [{
                "path": "app.ts",
                "hunks": [
                    { "target": "const x = 1;", "replacement": "const x = 10;" },
                    { "target": "return x;", "replacement": "return x + 1;" }
                ]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        !host_summary_ok.is_error,
        "toolSummary must succeed: {}",
        host_summary_ok.text
    );
    assert_eq!(
        fs::read_to_string(&file).expect("read updated"),
        "export function demo() {\n  const x = 10;\n  return x + 1;\n}\n"
    );
}

#[tokio::test]
async fn top_level_verify_cwd_validation_and_legacy_object_compatibility() {
    let dir = TestDir::new("top-verify-cwd");
    let sub = dir.path().join("sub");
    fs::create_dir_all(&sub).expect("mkdir sub");
    fs::write(sub.join("marker.txt"), "ok\n").expect("seed marker");
    let file = dir.path().join("app.txt");
    fs::write(&file, "v = 1\n").expect("seed app.txt");

    // 1. Flat `verify` string + top-level `verify_cwd` runs verify inside `sub`.
    let flat_ok = run_apply_edits(
        json!({
            "verify": "test -f marker.txt",
            "verify_cwd": "sub",
            "edits": [{ "path": "app.txt", "hunks": [{ "target": "v = 1", "replacement": "v = 2" }] }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        !flat_ok.is_error,
        "flat verify_cwd failed: {}",
        flat_ok.text
    );
    assert!(
        flat_ok.text.contains("Verify [PASS in "),
        "{}",
        flat_ok.text
    );
    assert_eq!(fs::read_to_string(&file).expect("read"), "v = 2\n");

    // 2. `verify_cwd` without `verify` (or with `verify: null`) is rejected with zero side effects.
    for payload in [
        json!({
            "verify_cwd": "sub",
            "edits": [{ "path": "app.txt", "hunks": [{ "target": "v = 2", "replacement": "v = 9" }] }]
        }),
        json!({
            "verify": null,
            "verify_cwd": "sub",
            "edits": [{ "path": "app.txt", "hunks": [{ "target": "v = 2", "replacement": "v = 9" }] }]
        }),
    ] {
        let missing = run_apply_edits(payload, dir.path(), default_cfg()).await;
        assert!(
            missing.is_error
                && missing.text.contains("[effects: none]")
                && missing.text.contains("'verify_cwd' requires 'verify'"),
            "expected verify_cwd requires verify error: {}",
            missing.text
        );
    }

    // 3. Blank or non-string `verify_cwd` rejected with zero side effects.
    for bad_cwd in [json!(""), json!("   "), json!(123), json!(true)] {
        let bad = run_apply_edits(
            json!({
                "verify": "echo ok",
                "verify_cwd": bad_cwd,
                "edits": [{ "path": "app.txt", "hunks": [{ "target": "v = 2", "replacement": "v = 9" }] }]
            }),
            dir.path(),
            default_cfg(),
        )
        .await;
        assert!(
            bad.is_error && bad.text.contains("[effects: none]") && bad.text.contains("verify_cwd"),
            "expected bad verify_cwd error for {bad_cwd}: {}",
            bad.text
        );
    }

    // 4. Conflicting top-level `verify_cwd` and legacy `verify.cwd` rejected; matching values tolerated.
    let conflict = run_apply_edits(
        json!({
            "verify": { "command": "echo ok", "cwd": "." },
            "verify_cwd": "sub",
            "edits": [{ "path": "app.txt", "hunks": [{ "target": "v = 2", "replacement": "v = 9" }] }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        conflict.is_error
            && conflict.text.contains("[effects: none]")
            && conflict
                .text
                .contains("Conflicting 'verify_cwd' and 'verify.cwd'"),
        "expected conflicting verify_cwd error: {}",
        conflict.text
    );
    assert_eq!(fs::read_to_string(&file).expect("unchanged"), "v = 2\n");

    let matching = run_apply_edits(
        json!({
            "verify": { "command": "test -f marker.txt", "cwd": "sub", "timeout_ms": 15_000 },
            "verify_cwd": "sub",
            "edits": [{ "path": "app.txt", "hunks": [{ "target": "v = 2", "replacement": "v = 3" }] }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        !matching.is_error,
        "matching verify_cwd and verify.cwd should be tolerated: {}",
        matching.text
    );
    assert!(
        matching.text.contains("Verify [PASS in "),
        "{}",
        matching.text
    );
    assert_eq!(fs::read_to_string(&file).expect("read"), "v = 3\n");

    // 5. Legacy verify object without `cwd` inherits top-level `verify_cwd`; `verify_cwd: null` is omitted.
    let inherited = parse_apply_edits_from_json(
        &json!({
            "verify": { "command": "echo ok" },
            "verify_cwd": "sub",
            "edits": [{ "path": "app.txt", "hunks": [{ "target": "v = 3", "replacement": "v = 4" }] }]
        }),
        default_cfg().inline_max_bytes,
    )
    .expect("inherit verify_cwd into legacy verify object");
    assert_eq!(
        inherited.verify.as_ref().and_then(|v| v.cwd.as_deref()),
        Some("sub")
    );

    let null_cwd = parse_apply_edits_from_json(
        &json!({
            "verify_cwd": null,
            "edits": [{ "path": "app.txt", "hunks": [{ "target": "v = 3", "replacement": "v = 4" }] }]
        }),
        default_cfg().inline_max_bytes,
    )
    .expect("null verify_cwd without verify is treated as omitted");
    assert!(null_cwd.verify.is_none());
}

#[tokio::test]
async fn max_verify_chars_rejects_invalid_types_and_non_positive_values() {
    let dir = TestDir::new("strict-max-verify-chars");
    let file = dir.path().join("app.txt");
    fs::write(&file, "hello = 1\n").expect("seed app.txt");

    for bad_val in [
        json!(0),
        json!(-5),
        json!(1.5),
        json!("1000"),
        json!(true),
        json!([]),
        json!({}),
    ] {
        let out = run_apply_edits(
            json!({
                "max_verify_chars": bad_val,
                "edits": [{ "path": "app.txt", "hunks": [{ "target": "hello = 1", "replacement": "hello = 2" }] }]
            }),
            dir.path(),
            default_cfg(),
        )
        .await;
        assert!(
            out.is_error
                && out.text.contains("max_verify_chars")
                && out.text.contains("[effects: none]"),
            "expected invalid max_verify_chars error for {bad_val}: {}",
            out.text
        );
    }
    assert_eq!(fs::read_to_string(&file).expect("unchanged"), "hello = 1\n");

    // Typed request rejects Some(0).
    let typed_zero = run_apply_edits_request(
        ApplyEditsRequest {
            edits: vec![FileEditInput {
                path: "app.txt".to_string(),
                hunks: vec![EditHunk {
                    target: "hello = 1".to_string(),
                    replacement: "hello = 2".to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            max_verify_chars: Some(0),
            ..Default::default()
        },
        dir.path(),
        default_cfg(),
        None,
    )
    .await;
    assert!(typed_zero.is_error && typed_zero.text.contains("max_verify_chars"));

    // Valid positive integers are accepted and clamped to [MIN_VERIFY_MAX_CHARS, upper].
    let max_bytes = default_cfg().inline_max_bytes;
    let upper = agyrs_core::limits::compute_max_verify_chars_upper(max_bytes);
    let low = parse_apply_edits_from_json(
        &json!({
            "verify": "echo ok",
            "max_verify_chars": 50,
            "edits": [{ "path": "app.txt", "hunks": [{ "target": "hello = 1", "replacement": "hello = 2" }] }]
        }),
        max_bytes,
    )
    .expect("positive integer below min clamps");
    assert_eq!(
        low.max_verify_chars,
        Some(agyrs_core::limits::MIN_VERIFY_MAX_CHARS.min(upper))
    );

    let high = parse_apply_edits_from_json(
        &json!({
            "verify": "echo ok",
            "max_verify_chars": 999_999,
            "edits": [{ "path": "app.txt", "hunks": [{ "target": "hello = 1", "replacement": "hello = 2" }] }]
        }),
        max_bytes,
    )
    .expect("positive integer above max clamps");
    assert_eq!(high.max_verify_chars, Some(upper));

    let null_val = parse_apply_edits_from_json(
        &json!({
            "max_verify_chars": null,
            "edits": [{ "path": "app.txt", "hunks": [{ "target": "hello = 1", "replacement": "hello = 2" }] }]
        }),
        max_bytes,
    )
    .expect("null max_verify_chars treated as omitted");
    assert_eq!(null_val.max_verify_chars, None);
}

#[tokio::test]
async fn flat_single_hunk_shorthand_and_conflict_guards() {
    let dir = TestDir::new("flat-shorthand");
    let file = dir.path().join("demo.rs");
    let orig = "fn a() -> i32 {\n    let x = 1;\n    let y = 1;\n    x + y\n}\n";
    fs::write(&file, orig).expect("seed demo.rs");

    // 1. Flat single-hunk shorthand with start_line disambiguation & null hunks omitted.
    let ok = run_apply_edits(
        json!({
            "edits": [{
                "path": "demo.rs",
                "target": "let y = 1;",
                "replacement": "let y = 42;",
                "start_line": 3,
                "hunks": null
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!ok.is_error, "flat shorthand should succeed: {}", ok.text);
    assert!(
        fs::read_to_string(&file)
            .expect("read updated")
            .contains("let y = 42;")
    );

    // 2. Duplicate flat entries on same file merge cleanly.
    let merged = run_apply_edits(
        json!({
            "edits": [
                { "path": "demo.rs", "target": "let x = 1;", "replacement": "let x = 10;" },
                { "path": "demo.rs", "target": "x + y", "replacement": "x * y" }
            ]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        !merged.is_error,
        "merged flat entries should succeed: {}",
        merged.text
    );
    let content = fs::read_to_string(&file).expect("read merged");
    assert!(content.contains("let x = 10;") && content.contains("x * y"));

    // 3. Flat shorthand composes with rename_to.
    let renamed = run_apply_edits(
        json!({
            "edits": [{
                "path": "demo.rs",
                "target": "fn a()",
                "replacement": "fn b()",
                "rename_to": "demo_b.rs"
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        !renamed.is_error,
        "flat shorthand + rename_to should succeed: {}",
        renamed.text
    );
    assert!(!file.exists());
    let renamed_path = dir.path().join("demo_b.rs");
    let before_err = fs::read_to_string(&renamed_path).expect("read renamed");
    assert!(before_err.contains("fn b()"));

    // 3b. Explicit null flat fields alongside hunks or create are treated as omitted.
    let null_flat_with_hunks = run_apply_edits(
        json!({
            "edits": [
                {
                    "path": "demo_b.rs",
                    "hunks": [{ "target": "fn b()", "replacement": "fn c()" }],
                    "target": null,
                    "replacement": null
                },
                {
                    "path": "fresh.txt",
                    "create": "hello\n",
                    "target": null
                }
            ]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        !null_flat_with_hunks.is_error,
        "explicit null flat keys must be ignored alongside hunks/create: {}",
        null_flat_with_hunks.text
    );
    let before_err = fs::read_to_string(&renamed_path).expect("read updated renamed");
    assert!(before_err.contains("fn c()"));

    // 4. Combining flat hunk fields with `hunks`, `create`, or `delete` fails with [effects: none].
    let mix_hunks = run_apply_edits(
        json!({
            "edits": [{
                "path": "demo_b.rs",
                "target": "fn b()",
                "replacement": "fn c()",
                "hunks": [{ "target": "fn b()", "replacement": "fn c()" }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(mix_hunks.is_error);
    assert!(
        mix_hunks.text.contains("[effects: none]")
            && mix_hunks.text.contains("cannot combine flat hunk fields"),
        "unexpected mix_hunks error: {}",
        mix_hunks.text
    );

    let mix_create = run_apply_edits(
        json!({
            "edits": [{
                "path": "new.rs",
                "create": "fn n() {}\n",
                "target": "fn n()",
                "replacement": "fn m()"
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(mix_create.is_error && mix_create.text.contains("[effects: none]"));

    let mix_delete = run_apply_edits(
        json!({
            "edits": [{
                "path": "demo_b.rs",
                "delete": true,
                "target": "fn b()",
                "replacement": "fn c()"
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(mix_delete.is_error && mix_delete.text.contains("[effects: none]"));
    assert_eq!(
        fs::read_to_string(&renamed_path).expect("unchanged after conflicts"),
        before_err
    );
}

#[tokio::test]
async fn verify_timeout_ms_conflicts_with_mismatched_legacy_verify_timeout_ms() {
    let dir = TestDir::new("verify-timeout-conflict");
    let file = dir.path().join("app.txt");
    fs::write(&file, "v = 1\n").expect("seed app.txt");

    // 1. Mismatched top-level `verify_timeout_ms` and legacy `verify.timeout_ms` rejected with no writes.
    let mismatch = run_apply_edits(
        json!({
            "verify": { "command": "echo ok", "timeout_ms": 20_000 },
            "verify_timeout_ms": 10_000,
            "edits": [{ "path": "app.txt", "target": "v = 1", "replacement": "v = 2" }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        mismatch.is_error
            && mismatch.text.contains("[effects: none]")
            && mismatch
                .text
                .contains("Conflicting 'verify_timeout_ms' and 'verify.timeout_ms'"),
        "expected verify_timeout_ms conflict error: {}",
        mismatch.text
    );
    assert_eq!(fs::read_to_string(&file).expect("unchanged"), "v = 1\n");

    // 2. Typed request also rejects mismatched timeout values.
    let typed_mismatch = run_apply_edits_request(
        ApplyEditsRequest {
            edits: vec![FileEditInput {
                path: "app.txt".to_string(),
                hunks: vec![EditHunk {
                    target: "v = 1".to_string(),
                    replacement: "v = 2".to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            verify: Some(VerifySpec {
                record: false,
                shell: None,
                foreground_wait_ms: None,
                command: "echo ok".to_string(),
                cwd: None,
                timeout_ms: Some(20_000),
            }),
            verify_timeout_ms: Some(10_000),
            ..Default::default()
        },
        dir.path(),
        default_cfg(),
        None,
    )
    .await;
    assert!(
        typed_mismatch.is_error
            && typed_mismatch
                .text
                .contains("Conflicting 'verify_timeout_ms' and 'verify.timeout_ms'"),
        "expected typed verify_timeout_ms conflict error: {}",
        typed_mismatch.text
    );
    assert_eq!(fs::read_to_string(&file).expect("unchanged"), "v = 1\n");

    // 3. Matching values are tolerated.
    let matching = run_apply_edits(
        json!({
            "verify": { "command": "echo ok", "timeout_ms": 15_000 },
            "verify_timeout_ms": 15_000,
            "edits": [{ "path": "app.txt", "target": "v = 1", "replacement": "v = 2" }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        !matching.is_error && matching.text.contains("Verify [PASS in "),
        "matching timeouts should succeed: {}",
        matching.text
    );
    assert_eq!(fs::read_to_string(&file).expect("updated"), "v = 2\n");
}

#[tokio::test]
async fn verify_cwd_allows_extra_writable_dirs_and_blocks_unlisted_escapes() {
    use crate::{EditServices, run_apply_edits_with_services};

    let dir = TestDir::new("verify-cwd-writable-roots");
    let primary = dir.path().join("primary");
    let sibling = dir.path().join("sibling");
    let sibling_locked = sibling.join("locked");
    let outsider = dir.path().join("outsider");
    fs::create_dir_all(&primary).expect("mkdir primary");
    fs::create_dir_all(&sibling_locked).expect("mkdir sibling/locked");
    fs::create_dir_all(&outsider).expect("mkdir outsider");

    let file = primary.join("app.txt");
    fs::write(&file, "v = 1\n").expect("seed app.txt");

    // 1. Authorized sibling root in extra_writable_dirs allows verify_cwd.
    let extra = [sibling.clone()];
    let ro = [sibling_locked.clone()];
    let allowed = run_apply_edits_with_services(
        json!({
            "verify": "echo sibling-ok",
            "verify_cwd": sibling,
            "edits": [{ "path": "app.txt", "target": "v = 1", "replacement": "v = 2" }]
        }),
        &primary,
        default_cfg(),
        None,
        EditServices {
            extra_read_only_dirs: &ro,
            extra_writable_dirs: &extra,
            ..Default::default()
        },
    )
    .await;
    assert!(
        !allowed.is_error && allowed.text.contains("Verify [PASS in "),
        "expected verify_cwd inside extra_writable_dirs to pass: {}",
        allowed.text
    );
    assert_eq!(fs::read_to_string(&file).expect("updated"), "v = 2\n");

    // 2. Read-only directory takes precedence over writable roots for explicit verify_cwd.
    let ro_blocked = run_apply_edits_with_services(
        json!({
            "verify": "echo locked",
            "verify_cwd": sibling_locked,
            "edits": [{ "path": "app.txt", "target": "v = 2", "replacement": "v = 3" }]
        }),
        &primary,
        default_cfg(),
        None,
        EditServices {
            extra_read_only_dirs: &ro,
            extra_writable_dirs: &extra,
            ..Default::default()
        },
    )
    .await;
    assert!(
        ro_blocked.is_error
            && ro_blocked.text.contains("[effects: none]")
            && ro_blocked.text.contains("read-only directory"),
        "expected verify_cwd inside read-only directory to be rejected: {}",
        ro_blocked.text
    );
    assert_eq!(fs::read_to_string(&file).expect("unchanged"), "v = 2\n");

    // 3. Unlisted outsider directory is still rejected with zero side effects.
    let blocked = run_apply_edits_with_services(
        json!({
            "verify": "echo outsider",
            "verify_cwd": outsider,
            "edits": [{ "path": "app.txt", "target": "v = 2", "replacement": "v = 3" }]
        }),
        &primary,
        default_cfg(),
        None,
        EditServices {
            extra_writable_dirs: &extra,
            ..Default::default()
        },
    )
    .await;
    assert!(
        blocked.is_error
            && blocked.text.contains("[effects: none]")
            && blocked
                .text
                .contains("'verify_cwd' cannot escape workspace cwd")
            && blocked.text.contains("AGYRS_WRITABLE_DIRS"),
        "expected unlisted verify_cwd escape rejection: {}",
        blocked.text
    );
    assert_eq!(fs::read_to_string(&file).expect("unchanged"), "v = 2\n");
}

#[tokio::test]
async fn flat_single_hunk_shorthand_ignores_empty_hunks_array() {
    let dir = TestDir::new("flat-empty-hunks");
    let file = dir.path().join("demo.rs");
    fs::write(&file, "fn a() {}\n").expect("seed demo.rs");

    let ok = run_apply_edits(
        json!({
            "edits": [{
                "path": "demo.rs",
                "target": "fn a()",
                "replacement": "fn b()",
                "hunks": []
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        !ok.is_error,
        "flat shorthand with empty hunks array should succeed: {}",
        ok.text
    );
    assert_eq!(fs::read_to_string(&file).expect("updated"), "fn b() {}\n");

    let non_empty = run_apply_edits(
        json!({
            "edits": [{
                "path": "demo.rs",
                "target": "fn b()",
                "replacement": "fn c()",
                "hunks": [{ "target": "fn b()", "replacement": "fn c()" }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        non_empty.is_error
            && non_empty.text.contains("[effects: none]")
            && non_empty.text.contains("cannot combine flat hunk fields"),
        "non-empty hunks must still conflict with flat shorthand: {}",
        non_empty.text
    );

    let wrong_type = run_apply_edits(
        json!({
            "edits": [{
                "path": "demo.rs",
                "target": "fn b()",
                "replacement": "fn c()",
                "hunks": "[]"
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        wrong_type.is_error && wrong_type.text.contains("cannot combine flat hunk fields"),
        "non-array hunks must still conflict with flat shorthand: {}",
        wrong_type.text
    );
    assert_eq!(fs::read_to_string(&file).expect("unchanged"), "fn b() {}\n");
}

#[tokio::test]
async fn explicit_false_flat_bools_ignored_and_active_hunk_options_explain_hunks_placement() {
    let dir = TestDir::new("flat-bools-and-hunk-opts");
    let file = dir.path().join("demo.rs");
    fs::write(&file, "fn alpha() {}\n").expect("seed demo.rs");

    // 1. Explicit `false` flat booleans alongside `hunks[]`, `patch`, `create`, `delete` are harmless.
    let with_hunks = run_apply_edits(
        json!({
            "edits": [{
                "path": "demo.rs",
                "hunks": [{"target": "alpha", "replacement": "beta"}],
                "replace_all": false,
                "ignore_indentation": false,
                "regex": false
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        !with_hunks.is_error,
        "explicit false flat booleans with hunks[] must succeed: {}",
        with_hunks.text
    );
    assert_eq!(fs::read_to_string(&file).expect("beta"), "fn beta() {}\n");

    let with_patch = run_apply_edits(
        json!({
            "edits": [{
                "path": "demo.rs",
                "patch": "@@ -1 +1 @@\n-fn beta() {}\n+fn gamma() {}\n",
                "replace_all": false,
                "ignore_indentation": false,
                "regex": false
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        !with_patch.is_error,
        "explicit false flat booleans with patch must succeed: {}",
        with_patch.text
    );

    let with_create_delete = run_apply_edits(
        json!({
            "edits": [{
                "path": "fresh.txt",
                "create": "hello\n",
                "replace_all": false,
                "regex": false
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        !with_create_delete.is_error,
        "explicit false flat booleans with create must succeed: {}",
        with_create_delete.text
    );
    let with_delete = run_apply_edits(
        json!({
            "edits": [{
                "path": "fresh.txt",
                "delete": true,
                "ignore_indentation": false
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        !with_delete.is_error,
        "explicit false flat booleans with delete must succeed: {}",
        with_delete.text
    );

    // 2. Active hunk options set on `edits[i]` alongside `hunks[]` give an actionable placement error.
    let misplaced = run_apply_edits(
        json!({
            "edits": [{
                "path": "demo.rs",
                "hunks": [{"target": "gamma", "replacement": "delta"}],
                "ignore_indentation": true,
                "start_line": 1
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(misplaced.is_error);
    assert!(
        misplaced.text.contains("'ignore_indentation'")
            && misplaced.text.contains("'start_line'")
            && misplaced.text.contains("inside each item of 'hunks[]'")
            && !misplaced.text.contains("'target'/'replacement'"),
        "unexpected misplaced hunk options error: {}",
        misplaced.text
    );
}

#[tokio::test]
async fn countless_patch_skips_separator_trailing_blanks_and_accepts_context_header() {
    use crate::parse::patch_parse::parse_patch;

    let patch = "\
--- a/src.rs
+++ b/src.rs
@@ @@ fn foo()
 fn foo() {

-    let a = 1;
+    let a = 2;
     let b = 3;
 }


@@ @@ fn bar()
 fn bar() {
-    old();
+    new();
 }


";
    let hunks =
        parse_patch(patch).expect("countless patch with context header and blank separators");
    assert_eq!(hunks.len(), 2);
    assert_eq!(
        hunks[0].target,
        "fn foo() {\n\n    let a = 1;\n    let b = 3;\n}\n"
    );
    assert_eq!(
        hunks[0].replacement,
        "fn foo() {\n\n    let a = 2;\n    let b = 3;\n}\n"
    );
    assert_eq!(hunks[1].target, "fn bar() {\n    old();\n}\n");
    assert_eq!(hunks[1].replacement, "fn bar() {\n    new();\n}\n");

    // Deleted SQL comment line `--- note` after internal blank line is NOT treated as multi-file header.
    let sql_patch = "@@ @@ fn query()\n SELECT 1;\n\n--- old comment\n+SELECT 2;\n\n";
    let sql_hunks = parse_patch(sql_patch).expect("internal blank before --- line without +++");
    assert_eq!(sql_hunks.len(), 1);
    assert_eq!(sql_hunks[0].target, "SELECT 1;\n\n-- old comment\n");
    assert_eq!(sql_hunks[0].replacement, "SELECT 1;\n\nSELECT 2;\n");

    // Multi-file patch separated by blank lines still triggers multi-file rejection.
    let multi_file =
        "--- a/one.rs\n+++ b/one.rs\n@@ @@\n-a\n+b\n\n--- a/two.rs\n+++ b/two.rs\n@@ @@\n-c\n+d\n";
    let err = parse_patch(multi_file).expect_err("multi-file after blank run must fail");
    assert!(
        err.contains("multiple file sections"),
        "unexpected err: {err}"
    );

    // End-to-end apply_edits with countless patch containing @@ @@ fn foo(), internal blank, inter-hunk blanks, and trailing blanks.
    let dir = TestDir::new("countless-patch-blanks");
    let file = dir.path().join("src.rs");
    fs::write(
        &file,
        "fn foo() {\n\n    let a = 1;\n    let b = 3;\n}\n\nfn bar() {\n    old();\n}\n",
    )
    .expect("seed src.rs");
    let out = run_apply_edits(
        json!({
            "edits": [{ "path": "src.rs", "patch": patch }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!out.is_error, "patch apply failed: {}", out.text);
    assert_eq!(
        fs::read_to_string(&file).expect("read patched"),
        "fn foo() {\n\n    let a = 2;\n    let b = 3;\n}\n\nfn bar() {\n    new();\n}\n"
    );
}

#[tokio::test]
async fn regex_flag_g_and_verify_foreground_wait_ms_validation_rules() {
    let dir = TestDir::new("regex-g-and-fg-wait");
    let file = dir.path().join("app.txt");
    let orig = "item = 1\nitem = 2\n";
    fs::write(&file, orig).expect("seed app.txt");

    // 1. regex_flags: "g" and "ig" rejected with explicit replace_all: true hint; replace_all: true succeeds.
    for raw_flags in ["g", "ig"] {
        let g_err = run_apply_edits(
            json!({
                "edits": [{
                    "path": "app.txt",
                    "hunks": [{
                        "target": r"item = \d+",
                        "replacement": "item = 9",
                        "regex": true,
                        "regex_flags": raw_flags
                    }]
                }]
            }),
            dir.path(),
            default_cfg(),
        )
        .await;
        assert!(g_err.is_error);
        assert!(
            g_err.text.contains(
                "unsupported regex flag 'g' — use replace_all: true for global replacement (allowed: i, m, s, u)"
            ) && g_err.text.contains("[effects: none]"),
            "unexpected 'g' flag error for {raw_flags}: {}",
            g_err.text
        );
    }
    assert_eq!(fs::read_to_string(&file).expect("unchanged"), orig);

    let replace_all_ok = run_apply_edits(
        json!({
            "dry_run": true,
            "edits": [{
                "path": "app.txt",
                "hunks": [{
                    "target": r"item = \d+",
                    "replacement": "item = 9",
                    "regex": true,
                    "regex_flags": "i",
                    "replace_all": true
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        !replace_all_ok.is_error,
        "replace_all: true with 'i' must succeed: {}",
        replace_all_ok.text
    );

    // 2. Invalid verify_foreground_wait_ms values rejected consistently via parse_positive_u64 + MAX_VERIFY_TIMEOUT_MS.
    for bad_wait in [
        json!(0),
        json!(150_001),
        json!(-5),
        json!(1.5),
        json!("500"),
        json!(true),
        json!([]),
        json!({}),
    ] {
        let out = run_apply_edits(
            json!({
                "verify": "echo ok",
                "verify_foreground_wait_ms": bad_wait,
                "edits": [{ "path": "app.txt", "hunks": [{ "target": "item = 1", "replacement": "item = 3" }] }]
            }),
            dir.path(),
            default_cfg(),
        )
        .await;
        assert!(
            out.is_error
                && out.text.contains("verify_foreground_wait_ms")
                && out.text.contains("[effects: none]"),
            "expected invalid verify_foreground_wait_ms for {bad_wait}: {}",
            out.text
        );
        if bad_wait == json!(150_001) {
            assert!(
                out.text.contains("150000"),
                "expected MAX_VERIFY_TIMEOUT_MS in range error: {}",
                out.text
            );
        }
    }

    // Integer-valued float (e.g. 500.0) parses via parse_positive_u64.
    let parsed_float = parse_apply_edits_from_json(
        &json!({
            "verify": "echo ok",
            "verify_foreground_wait_ms": 500.0,
            "edits": [{ "path": "app.txt", "hunks": [{ "target": "item = 1", "replacement": "item = 3" }] }]
        }),
        default_cfg().inline_max_bytes,
    )
    .expect("500.0 must parse as 500");
    assert_eq!(
        parsed_float
            .verify
            .as_ref()
            .and_then(|v| v.foreground_wait_ms),
        Some(500)
    );

    // 3. Recording and rollback both require synchronous checks. Reject
    // handoff before touching any files.
    for (option, message) in [
        (
            "rollback_on_verify_fail",
            "'verify_foreground_wait_ms' cannot be combined with 'rollback_on_verify_fail: true' (rollback requires synchronous verification).",
        ),
        (
            "verify_record",
            "verify_record requires synchronous verification.",
        ),
    ] {
        let combo_json = run_apply_edits(
            json!({
                "verify": "echo ok",
                "verify_foreground_wait_ms": 500,
                (option): true,
                "edits": [{ "path": "app.txt", "hunks": [{ "target": "item = 1", "replacement": "item = 3" }] }]
            }),
            dir.path(),
            default_cfg(),
        )
        .await;
        assert!(
            combo_json.is_error
                && combo_json.text.contains(message)
                && combo_json.text.contains("[effects: none]"),
            "unexpected {option} error: {}",
            combo_json.text
        );
        assert_eq!(fs::read_to_string(&file).expect("unchanged"), orig);
    }

    let combo_typed = run_apply_edits_request(
        ApplyEditsRequest {
            dry_run: true,
            rollback_on_verify_fail: true,
            verify: Some(VerifySpec {
                record: false,
                shell: None,
                foreground_wait_ms: Some(500),
                command: "echo ok".to_string(),
                cwd: None,
                timeout_ms: None,
            }),
            edits: vec![FileEditInput {
                path: "app.txt".to_string(),
                hunks: vec![EditHunk {
                    target: "item = 1".to_string(),
                    replacement: "item = 3".to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        },
        dir.path(),
        default_cfg(),
        None,
    )
    .await;
    assert!(
        combo_typed.is_error
            && combo_typed.text.contains(
                "'verify_foreground_wait_ms' cannot be combined with 'rollback_on_verify_fail: true' (rollback requires synchronous verification)."
            ),
        "unexpected typed combo error: {}",
        combo_typed.text
    );

    // null verify_foreground_wait_ms alongside rollback_on_verify_fail: true stays allowed.
    let null_wait = run_apply_edits(
        json!({
            "dry_run": true,
            "verify": "echo ok",
            "verify_foreground_wait_ms": null,
            "rollback_on_verify_fail": true,
            "edits": [{ "path": "app.txt", "hunks": [{ "target": "item = 1", "replacement": "item = 3" }] }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        !null_wait.is_error,
        "null verify_foreground_wait_ms must be treated as omitted: {}",
        null_wait.text
    );
}

#[tokio::test]
async fn orphaned_verify_options_require_verify_in_json_and_typed_entries() {
    let dir = TestDir::new("orphaned-verify-opts");
    let file = dir.path().join("app.txt");
    let orig = "hello = 1\n";
    fs::write(&file, orig).expect("seed app.txt");
    let edit_entry = json!({
        "path": "app.txt",
        "hunks": [{ "target": "hello = 1", "replacement": "hello = 2" }]
    });

    // 1. JSON path (including dry_run and verify: null) rejects orphaned rollback_on_verify_fail: true,
    //    verify_timeout_ms, and max_verify_chars without touching disk.
    for (extra, expected_key) in [
        (
            json!({ "rollback_on_verify_fail": true }),
            "rollback_on_verify_fail",
        ),
        (
            json!({ "verify": null, "rollback_on_verify_fail": true, "dry_run": true }),
            "rollback_on_verify_fail",
        ),
        (json!({ "verify_timeout_ms": 10_000 }), "verify_timeout_ms"),
        (
            json!({ "verify": null, "verify_timeout_ms": 10_000 }),
            "verify_timeout_ms",
        ),
        (json!({ "max_verify_chars": 500 }), "max_verify_chars"),
        (
            json!({ "verify": null, "max_verify_chars": 500 }),
            "max_verify_chars",
        ),
    ] {
        let mut payload = json!({ "edits": [edit_entry.clone()] });
        payload
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());

        let parsed_err = parse_apply_edits_from_json(&payload, default_cfg().inline_max_bytes)
            .expect_err("parse_apply_edits_from_json must reject orphaned verify option");
        assert!(
            parsed_err.is_error
                && parsed_err.text.contains("[effects: none]")
                && parsed_err.text.contains(expected_key)
                && parsed_err.text.contains("requires 'verify'"),
            "unexpected parse error for {extra}: {}",
            parsed_err.text
        );

        let out = run_apply_edits(payload, dir.path(), default_cfg()).await;
        assert!(
            out.is_error
                && out.text.contains("[effects: none]")
                && out.text.contains(expected_key)
                && out.text.contains("requires 'verify'"),
            "unexpected run_apply_edits error for {extra}: {}",
            out.text
        );
        let state = out.structured_content.as_ref().expect("structured state");
        assert_eq!(state["effects"], "none");
        assert_eq!(state["verify_status"], "not_run");
    }

    // Multiple orphaned verify options report all present keys cleanly.
    let combo_out = run_apply_edits(
        json!({
            "rollback_on_verify_fail": true,
            "verify_timeout_ms": 10_000,
            "max_verify_chars": 500,
            "edits": [edit_entry.clone()]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        combo_out.is_error
            && combo_out.text.contains("[effects: none]")
            && combo_out.text.contains("rollback_on_verify_fail")
            && combo_out.text.contains("verify_timeout_ms")
            && combo_out.text.contains("max_verify_chars")
            && combo_out.text.contains("require 'verify'"),
        "unexpected multi-option orphaned error: {}",
        combo_out.text
    );
    assert_eq!(fs::read_to_string(&file).expect("unchanged"), orig);

    // 2. Typed ApplyEditsRequest path rejects orphaned verify options without touching disk.
    let base_typed = || ApplyEditsRequest {
        edits: vec![FileEditInput {
            path: "app.txt".to_string(),
            hunks: vec![EditHunk {
                target: "hello = 1".to_string(),
                replacement: "hello = 2".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        }],
        ..Default::default()
    };
    for (req, expected_key) in [
        (
            ApplyEditsRequest {
                rollback_on_verify_fail: true,
                ..base_typed()
            },
            "rollback_on_verify_fail",
        ),
        (
            ApplyEditsRequest {
                verify_timeout_ms: Some(10_000),
                ..base_typed()
            },
            "verify_timeout_ms",
        ),
        (
            ApplyEditsRequest {
                max_verify_chars: Some(500),
                ..base_typed()
            },
            "max_verify_chars",
        ),
    ] {
        let out = run_apply_edits_request(req, dir.path(), default_cfg(), None).await;
        assert!(
            out.is_error
                && out.text.contains("[effects: none]")
                && out.text.contains(expected_key)
                && out.text.contains("requires 'verify'"),
            "unexpected typed error for {expected_key}: {}",
            out.text
        );
        let state = out.structured_content.as_ref().expect("structured state");
        assert_eq!(state["effects"], "none");
        assert_eq!(state["verify_status"], "not_run");
    }
    assert_eq!(fs::read_to_string(&file).expect("unchanged"), orig);

    // 3. Explicit nulls and rollback_on_verify_fail: false remain allowed without verify.
    let allowed_json = run_apply_edits(
        json!({
            "dry_run": true,
            "verify": null,
            "rollback_on_verify_fail": false,
            "verify_timeout_ms": null,
            "max_verify_chars": null,
            "edits": [edit_entry]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        !allowed_json.is_error,
        "false/null verify options without verify must remain allowed: {}",
        allowed_json.text
    );

    let allowed_typed = run_apply_edits_request(
        ApplyEditsRequest {
            dry_run: true,
            ..base_typed()
        },
        dir.path(),
        default_cfg(),
        None,
    )
    .await;
    assert!(
        !allowed_typed.is_error,
        "default typed request without verify must remain allowed: {}",
        allowed_typed.text
    );
    assert_eq!(fs::read_to_string(&file).expect("unchanged"), orig);
}

#[tokio::test]
async fn ntfs_alternate_data_stream_paths_are_rejected_with_zero_effects() {
    let dir = TestDir::new("ntfs-ads-guard");
    let base_file = dir.path().join("notes.txt");
    fs::write(&base_file, "base content\n").expect("seed notes.txt");
    let git_dir = dir.path().join(".git");
    fs::create_dir_all(&git_dir).expect("seed .git");

    let cases = [
        json!({
            "edits": [{
                "path": "notes.txt:hidden",
                "create": "secret"
            }]
        }),
        json!({
            "edits": [{
                "path": "notes.txt:hidden",
                "hunks": [{ "target": "base", "replacement": "hacked" }]
            }]
        }),
        json!({
            "edits": [{
                "path": "notes.txt:hidden",
                "delete": true
            }]
        }),
        json!({
            "edits": [{
                "path": "notes.txt",
                "rename_to": "moved.txt:stream"
            }]
        }),
        json!({
            "edits": [{
                "path": ".git:evil",
                "create": "payload"
            }]
        }),
    ];

    for payload in cases {
        let out = run_apply_edits(payload.clone(), dir.path(), default_cfg()).await;
        assert!(
            out.is_error,
            "ADS path must be rejected ({payload}): {}",
            out.text
        );
        assert!(
            out.text.contains("[effects: none]"),
            "ADS rejection must report [effects: none]: {}",
            out.text
        );
        assert!(
            out.text.contains("NTFS alternate data stream"),
            "ADS rejection should cite NTFS ADS guard: {}",
            out.text
        );
    }

    assert_eq!(
        fs::read_to_string(&base_file).expect("read notes.txt"),
        "base content\n",
        "notes.txt must remain untouched"
    );
    assert!(
        !dir.path().join("moved.txt").exists(),
        "moved.txt must not be created"
    );
}

#[tokio::test]
async fn leading_space_filenames_are_preserved_across_create_edit_rename_delete() {
    let dir = TestDir::new("leading-space-files");
    let plain = dir.path().join("leading.txt");
    let spaced = dir.path().join(" leading.txt");
    let renamed = dir.path().join(" renamed.txt");
    fs::write(&plain, "plain-intact\n").expect("seed plain leading.txt");

    let created = run_apply_edits(
        json!({
            "edits": [{
                "path": " leading.txt",
                "create": "hello space\n"
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!created.is_error, "create failed: {}", created.text);
    assert_eq!(
        fs::read_to_string(&spaced).expect("read spaced file"),
        "hello space\n"
    );
    assert_eq!(
        fs::read_to_string(&plain).expect("plain must stay untouched"),
        "plain-intact\n"
    );

    let edited = run_apply_edits(
        json!({
            "edits": [{
                "path": " leading.txt",
                "hunks": [{ "target": "hello space", "replacement": "updated space" }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!edited.is_error, "edit failed: {}", edited.text);
    assert_eq!(
        fs::read_to_string(&spaced).expect("read edited spaced file"),
        "updated space\n"
    );
    assert_eq!(
        fs::read_to_string(&plain).expect("plain must stay untouched after edit"),
        "plain-intact\n"
    );

    let moved = run_apply_edits(
        json!({
            "edits": [{
                "path": " leading.txt",
                "rename_to": " renamed.txt"
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!moved.is_error, "rename failed: {}", moved.text);
    assert!(!spaced.exists(), "old spaced file should be gone");
    assert_eq!(
        fs::read_to_string(&renamed).expect("read renamed spaced file"),
        "updated space\n"
    );

    let deleted = run_apply_edits(
        json!({
            "edits": [{
                "path": " renamed.txt",
                "delete": true
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!deleted.is_error, "delete failed: {}", deleted.text);
    assert!(!renamed.exists(), "renamed spaced file should be deleted");
    assert_eq!(
        fs::read_to_string(&plain).expect("plain must still be intact"),
        "plain-intact\n"
    );
}

#[tokio::test]
async fn long_windows_paths_over_max_path_succeed_end_to_end() {
    use agyrs_core::paths::to_windows_io_path;
    use std::path::PathBuf;

    struct VerbatimCleanup(PathBuf);
    impl Drop for VerbatimCleanup {
        fn drop(&mut self) {
            if let Some(s) = self.0.to_str() {
                let b = s.as_bytes();
                let verbatim = if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' {
                    PathBuf::from(format!(r"\\?\{s}"))
                } else {
                    self.0.clone()
                };
                let _ = fs::remove_dir_all(verbatim);
            }
        }
    }

    let dir = TestDir::new("long-win-path");
    let _cleanup = VerbatimCleanup(dir.path().to_path_buf());
    let seg = "deep_segment_0123456789abcdef";
    let mut deep_rel = String::new();
    while dir.path().join(&deep_rel).to_string_lossy().len() < 265 {
        if !deep_rel.is_empty() {
            deep_rel.push('/');
        }
        deep_rel.push_str(seg);
    }
    let rel_file = format!("{deep_rel}/long_target_file.txt");
    let abs_file = dir.path().join(rel_file.replace('/', "\\"));
    assert!(
        abs_file.to_string_lossy().encode_utf16().count() > 260,
        "test path must exceed MAX_PATH: {}",
        abs_file.to_string_lossy().len()
    );

    let created = run_apply_edits(
        json!({
            "edits": [{
                "path": rel_file,
                "create": "line one\nline two\n"
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        !created.is_error,
        "long path create failed: {}",
        created.text
    );
    let io_file = to_windows_io_path(&abs_file);
    assert_eq!(
        fs::read_to_string(io_file.as_ref()).expect("read created long path"),
        "line one\nline two\n"
    );

    let edited = run_apply_edits(
        json!({
            "edits": [{
                "path": rel_file,
                "hunks": [{ "target": "line two", "replacement": "line two updated" }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!edited.is_error, "long path edit failed: {}", edited.text);
    assert_eq!(
        fs::read_to_string(io_file.as_ref()).expect("read edited long path"),
        "line one\nline two updated\n"
    );

    let deleted = run_apply_edits(
        json!({
            "edits": [{
                "path": rel_file,
                "delete": true
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        !deleted.is_error,
        "long path delete failed: {}",
        deleted.text
    );
    assert!(
        fs::symlink_metadata(io_file.as_ref()).is_err(),
        "long path file must be deleted"
    );
}
