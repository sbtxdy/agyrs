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

    // 3. Stringified JSON array works
    let dry = run_apply_edits(
        json!({
            "dryRun": true,
            "showDiff": true,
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

    // 6. Conflicting renameTo destinations within batch
    fs::write(dir.path().join("r1.txt"), "1\n").expect("r1");
    fs::write(dir.path().join("r2.txt"), "2\n").expect("r2");
    let conflict = run_apply_edits(
        json!({
            "edits": [
                { "path": "r1.txt", "renameTo": "same.txt" },
                { "path": "r2.txt", "renameTo": "same.txt" }
            ]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(conflict.is_error);
    assert!(conflict.text.contains("conflicts with another edit"));

    // 7. Windows reserved device name rejected on Windows
    if cfg!(windows) {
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
    }

    // 8. Conflicting replacement alias must not suppress missing target error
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
            .contains("conflicting 'replacement' and alias 'newText'")
    );
    assert!(
        both_bad
            .text
            .contains("'target' must be a non-empty string")
    );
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
            command: "echo typed-ok".to_string(),
            cwd: None,
            timeout_sec: Some(15),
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
            "dryRun": true,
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
                command: "echo ok".to_string(),
                cwd: Some("nonexistent-sub".to_string()),
                timeout_sec: None,
            }),
            ..Default::default()
        },
        dir.path(),
        default_cfg(),
        None,
    )
    .await;
    assert!(bad_verify_cwd.is_error);
    assert!(bad_verify_cwd.text.contains("verify.cwd"));
}

#[tokio::test]
async fn unknown_parameters_are_rejected_with_suggestions_and_zero_side_effects() {
    let dir = TestDir::new("unknown-params");
    let file = dir.path().join("app.ts");
    let orig = "export function demo() {\n  const x = 1;\n  return x;\n}\n";
    fs::write(&file, orig).expect("seed app.ts");

    // 1. Top-level snake_case `dry_run` must be rejected without writing to disk.
    let top_snake = run_apply_edits(
        json!({
            "dry_run": true,
            "edits": [{
                "path": "app.ts",
                "hunks": [{ "target": "const x = 1;", "replacement": "const x = 2;" }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(top_snake.is_error, "dry_run must fail: {}", top_snake.text);
    assert!(
        top_snake.text.contains("[effects: none]")
            && top_snake
                .text
                .contains("Unknown parameter 'dry_run' (did you mean 'dryRun'?)"),
        "unexpected top-level error: {}",
        top_snake.text
    );
    assert_eq!(
        fs::read_to_string(&file).expect("read unchanged"),
        orig,
        "dry_run typo must never mutate disk"
    );

    // 2. Top-level typo suggests closest key; unrelated unknown key omits guess.
    let top_typo = run_apply_edits(
        json!({
            "showDif": true,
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
            .contains("Unknown parameter 'showDif' (did you mean 'showDiff'?)"),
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

    // 3. `verify` object unknown key rejected with suggestion.
    let bad_verify = run_apply_edits(
        json!({
            "verify": { "command": "echo hi", "timeout_sec": 10 },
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
                .contains("Unknown parameter 'verify.timeout_sec' (did you mean 'timeoutSec'?)"),
        "unexpected verify unknown key error: {}",
        bad_verify.text
    );

    // 4. `edits[i]` unknown key `rename_to` rejected without touching disk.
    let bad_entry = run_apply_edits(
        json!({
            "edits": [{
                "path": "app.ts",
                "rename_to": "renamed.ts"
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
                .contains("Unknown parameter 'rename_to' (did you mean 'renameTo'?)"),
        "unexpected entry unknown key error: {}",
        bad_entry.text
    );
    assert!(file.exists() && !dir.path().join("renamed.ts").exists());

    // 5. Hunk `end_target` and other snake_case fields rejected instead of silently degrading.
    let bad_hunk = run_apply_edits(
        json!({
            "edits": [{
                "path": "app.ts",
                "hunks": [{
                    "target": "export function demo() {",
                    "end_target": "}",
                    "start_line": 1,
                    "end_line": 4,
                    "replace_all": false,
                    "ignore_indentation": false,
                    "regex_flags": "i",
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
        "Unknown parameter 'end_target' (did you mean 'endTarget'?)",
        "Unknown parameter 'start_line' (did you mean 'startLine'?)",
        "Unknown parameter 'end_line' (did you mean 'endLine'?)",
        "Unknown parameter 'replace_all' (did you mean 'replaceAll'?)",
        "Unknown parameter 'ignore_indentation' (did you mean 'ignoreIndentation'?)",
        "Unknown parameter 'regex_flags' (did you mean 'regexFlags'?)",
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

    // 6. Host-injected `toolSummary` and legacy hunk aliases (`oldText`/`newText`, `old_string`/`new_string`) remain accepted.
    let host_and_aliases = run_apply_edits(
        json!({
            "toolSummary": "Update demo constant",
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
    assert!(
        !host_and_aliases.is_error,
        "toolSummary and legacy aliases must succeed: {}",
        host_and_aliases.text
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

    // 1. Flat `verify` string + top-level `verifyCwd` runs verify inside `sub`.
    let flat_ok = run_apply_edits(
        json!({
            "verify": "test -f marker.txt",
            "verifyCwd": "sub",
            "edits": [{ "path": "app.txt", "hunks": [{ "target": "v = 1", "replacement": "v = 2" }] }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!flat_ok.is_error, "flat verifyCwd failed: {}", flat_ok.text);
    assert!(
        flat_ok.text.contains("Verify [PASS in "),
        "{}",
        flat_ok.text
    );
    assert_eq!(fs::read_to_string(&file).expect("read"), "v = 2\n");

    // 2. `verifyCwd` without `verify` (or with `verify: null`) is rejected with zero side effects.
    for payload in [
        json!({
            "verifyCwd": "sub",
            "edits": [{ "path": "app.txt", "hunks": [{ "target": "v = 2", "replacement": "v = 9" }] }]
        }),
        json!({
            "verify": null,
            "verifyCwd": "sub",
            "edits": [{ "path": "app.txt", "hunks": [{ "target": "v = 2", "replacement": "v = 9" }] }]
        }),
    ] {
        let missing = run_apply_edits(payload, dir.path(), default_cfg()).await;
        assert!(
            missing.is_error
                && missing.text.contains("[effects: none]")
                && missing.text.contains("'verifyCwd' requires 'verify'"),
            "expected verifyCwd requires verify error: {}",
            missing.text
        );
    }

    // 3. Blank or non-string `verifyCwd` rejected with zero side effects.
    for bad_cwd in [json!(""), json!("   "), json!(123), json!(true)] {
        let bad = run_apply_edits(
            json!({
                "verify": "echo ok",
                "verifyCwd": bad_cwd,
                "edits": [{ "path": "app.txt", "hunks": [{ "target": "v = 2", "replacement": "v = 9" }] }]
            }),
            dir.path(),
            default_cfg(),
        )
        .await;
        assert!(
            bad.is_error && bad.text.contains("[effects: none]") && bad.text.contains("verifyCwd"),
            "expected bad verifyCwd error for {bad_cwd}: {}",
            bad.text
        );
    }

    // 4. Conflicting top-level `verifyCwd` and legacy `verify.cwd` rejected; matching values tolerated.
    let conflict = run_apply_edits(
        json!({
            "verify": { "command": "echo ok", "cwd": "." },
            "verifyCwd": "sub",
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
                .contains("Conflicting 'verifyCwd' and 'verify.cwd'"),
        "expected conflicting verifyCwd error: {}",
        conflict.text
    );
    assert_eq!(fs::read_to_string(&file).expect("unchanged"), "v = 2\n");

    let matching = run_apply_edits(
        json!({
            "verify": { "command": "test -f marker.txt", "cwd": "sub", "timeoutSec": 15 },
            "verifyCwd": "sub",
            "edits": [{ "path": "app.txt", "hunks": [{ "target": "v = 2", "replacement": "v = 3" }] }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        !matching.is_error,
        "matching verifyCwd and verify.cwd should be tolerated: {}",
        matching.text
    );
    assert!(
        matching.text.contains("Verify [PASS in "),
        "{}",
        matching.text
    );
    assert_eq!(fs::read_to_string(&file).expect("read"), "v = 3\n");

    // 5. Legacy verify object without `cwd` inherits top-level `verifyCwd`; `verifyCwd: null` is omitted.
    let inherited = parse_apply_edits_from_json(
        &json!({
            "verify": { "command": "echo ok" },
            "verifyCwd": "sub",
            "edits": [{ "path": "app.txt", "hunks": [{ "target": "v = 3", "replacement": "v = 4" }] }]
        }),
        default_cfg().inline_max_bytes,
    )
    .expect("inherit verifyCwd into legacy verify object");
    assert_eq!(
        inherited.verify.as_ref().and_then(|v| v.cwd.as_deref()),
        Some("sub")
    );

    let null_cwd = parse_apply_edits_from_json(
        &json!({
            "verifyCwd": null,
            "edits": [{ "path": "app.txt", "hunks": [{ "target": "v = 3", "replacement": "v = 4" }] }]
        }),
        default_cfg().inline_max_bytes,
    )
    .expect("null verifyCwd without verify is treated as omitted");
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
                "maxVerifyChars": bad_val,
                "edits": [{ "path": "app.txt", "hunks": [{ "target": "hello = 1", "replacement": "hello = 2" }] }]
            }),
            dir.path(),
            default_cfg(),
        )
        .await;
        assert!(
            out.is_error
                && out.text.contains("maxVerifyChars")
                && out.text.contains("[effects: none]"),
            "expected invalid maxVerifyChars error for {bad_val}: {}",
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
    assert!(typed_zero.is_error && typed_zero.text.contains("maxVerifyChars"));

    // Valid positive integers are accepted and clamped to [MIN_VERIFY_MAX_CHARS, upper].
    let max_bytes = default_cfg().inline_max_bytes;
    let upper = agyrs_core::limits::compute_max_verify_chars_upper(max_bytes);
    let low = parse_apply_edits_from_json(
        &json!({
            "maxVerifyChars": 50,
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
            "maxVerifyChars": 999_999,
            "edits": [{ "path": "app.txt", "hunks": [{ "target": "hello = 1", "replacement": "hello = 2" }] }]
        }),
        max_bytes,
    )
    .expect("positive integer above max clamps");
    assert_eq!(high.max_verify_chars, Some(upper));

    let null_val = parse_apply_edits_from_json(
        &json!({
            "maxVerifyChars": null,
            "edits": [{ "path": "app.txt", "hunks": [{ "target": "hello = 1", "replacement": "hello = 2" }] }]
        }),
        max_bytes,
    )
    .expect("null maxVerifyChars treated as omitted");
    assert_eq!(null_val.max_verify_chars, None);
}

#[tokio::test]
async fn flat_single_hunk_shorthand_and_conflict_guards() {
    let dir = TestDir::new("flat-shorthand");
    let file = dir.path().join("demo.rs");
    let orig = "fn a() -> i32 {\n    let x = 1;\n    let y = 1;\n    x + y\n}\n";
    fs::write(&file, orig).expect("seed demo.rs");

    // 1. Flat single-hunk shorthand with startLine disambiguation & null hunks omitted.
    let ok = run_apply_edits(
        json!({
            "edits": [{
                "path": "demo.rs",
                "target": "let y = 1;",
                "replacement": "let y = 42;",
                "startLine": 3,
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

    // 2. Duplicate flat entries on same file merge cleanly, and legacy aliases work.
    let merged = run_apply_edits(
        json!({
            "edits": [
                { "path": "demo.rs", "old_string": "let x = 1;", "new_string": "let x = 10;" },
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

    // 3. Flat shorthand composes with renameTo.
    let renamed = run_apply_edits(
        json!({
            "edits": [{
                "path": "demo.rs",
                "target": "fn a()",
                "replacement": "fn b()",
                "renameTo": "demo_b.rs"
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        !renamed.is_error,
        "flat shorthand + renameTo should succeed: {}",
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
async fn verify_timeout_sec_conflicts_with_mismatched_legacy_verify_timeout_sec() {
    let dir = TestDir::new("verify-timeout-conflict");
    let file = dir.path().join("app.txt");
    fs::write(&file, "v = 1\n").expect("seed app.txt");

    // 1. Mismatched top-level `verifyTimeoutSec` and legacy `verify.timeoutSec` rejected with no writes.
    let mismatch = run_apply_edits(
        json!({
            "verify": { "command": "echo ok", "timeoutSec": 20 },
            "verifyTimeoutSec": 10,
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
                .contains("Conflicting 'verifyTimeoutSec' and 'verify.timeoutSec'"),
        "expected verifyTimeoutSec conflict error: {}",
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
                command: "echo ok".to_string(),
                cwd: None,
                timeout_sec: Some(20),
            }),
            verify_timeout_sec: Some(10),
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
                .contains("Conflicting 'verifyTimeoutSec' and 'verify.timeoutSec'"),
        "expected typed verifyTimeoutSec conflict error: {}",
        typed_mismatch.text
    );
    assert_eq!(fs::read_to_string(&file).expect("unchanged"), "v = 1\n");

    // 3. Matching values are tolerated.
    let matching = run_apply_edits(
        json!({
            "verify": { "command": "echo ok", "timeoutSec": 15 },
            "verifyTimeoutSec": 15,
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

    // 1. Authorized sibling root in extra_writable_dirs allows verifyCwd.
    let extra = [sibling.clone()];
    let ro = [sibling_locked.clone()];
    let allowed = run_apply_edits_with_services(
        json!({
            "verify": "echo sibling-ok",
            "verifyCwd": sibling,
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
        "expected verifyCwd inside extra_writable_dirs to pass: {}",
        allowed.text
    );
    assert_eq!(fs::read_to_string(&file).expect("updated"), "v = 2\n");

    // 2. Read-only directory takes precedence over writable roots for explicit verifyCwd.
    let ro_blocked = run_apply_edits_with_services(
        json!({
            "verify": "echo locked",
            "verifyCwd": sibling_locked,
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
        "expected verifyCwd inside read-only directory to be rejected: {}",
        ro_blocked.text
    );
    assert_eq!(fs::read_to_string(&file).expect("unchanged"), "v = 2\n");

    // 3. Unlisted outsider directory is still rejected with zero side effects.
    let blocked = run_apply_edits_with_services(
        json!({
            "verify": "echo outsider",
            "verifyCwd": outsider,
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
                .contains("'verify.cwd' cannot escape workspace cwd")
            && blocked.text.contains("AGYRS_WRITABLE_DIRS"),
        "expected unlisted verifyCwd escape rejection: {}",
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
                "replaceAll": false,
                "ignoreIndentation": false,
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
                "replaceAll": false,
                "ignoreIndentation": false,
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
                "replaceAll": false,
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
                "ignoreIndentation": false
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
                "ignoreIndentation": true,
                "startLine": 1
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(misplaced.is_error);
    assert!(
        misplaced.text.contains("'ignoreIndentation'")
            && misplaced.text.contains("'startLine'")
            && misplaced.text.contains("inside each item of 'hunks[]'")
            && !misplaced.text.contains("'target'/'replacement'"),
        "unexpected misplaced hunk options error: {}",
        misplaced.text
    );
}
