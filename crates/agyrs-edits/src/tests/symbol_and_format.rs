use super::{TestDir, default_cfg};
use crate::{EditServices, run_apply_edits_with_provider, run_apply_edits_with_services};
use agyrs_core::AstAnalyzer;
use agyrs_core::encoding::{DetectedEncoding, encode_text_buffer_strict};
use agyrs_core::rev::content_rev;
use agyrs_outline::TreeSitterAstAnalyzer;
use serde_json::json;
use std::fs;
use std::sync::Arc;

#[tokio::test]
async fn replace_symbol_and_insert_symbol_before_after_preserve_eol_and_reject_conflicts() {
    let dir = TestDir::new("symbol-ops");
    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);
    let path = dir.path().join("lib.rs");

    let initial = "\u{feff}pub fn alpha(x: i32) -> i32 {\r\n    x + 1\r\n}\r\n\r\npub fn beta(y: i32) -> i32 {\r\n    y * 2\r\n}\r\n";
    fs::write(&path, initial.as_bytes()).expect("seed lib.rs");

    // Multi-symbol edit on the same file: replace alpha + insert before beta + insert after beta.
    let out = run_apply_edits_with_provider(
        json!({
            "edits": [
                {
                    "path": "lib.rs",
                    "replace_symbol": "alpha",
                    "replacement": "pub fn alpha(x: i32) -> i32 {\n    x + 10\n}"
                },
                {
                    "path": "lib.rs",
                    "insert_symbol": "beta",
                    "insert": "before",
                    "replacement": "// before beta"
                },
                {
                    "path": "lib.rs",
                    "insert_symbol": "beta",
                    "insert": "after",
                    "replacement": "pub fn gamma() -> i32 {\n    42\n}"
                }
            ]
        }),
        dir.path(),
        default_cfg(),
        Some(Arc::clone(&analyzer)),
    )
    .await;
    assert!(!out.is_error, "multi symbol op failed: {}", out.text);

    let after_bytes = fs::read(&path).expect("read lib.rs");
    assert!(
        after_bytes.starts_with(b"\xef\xbb\xbf"),
        "UTF-8 BOM must be preserved"
    );
    let after_text = std::str::from_utf8(&after_bytes[3..]).expect("utf8");
    let lf_count = after_text.matches('\n').count();
    let crlf_count = after_text.matches("\r\n").count();
    assert_eq!(
        lf_count, crlf_count,
        "all newlines must stay CRLF: {after_text:?}"
    );
    assert_eq!(
        after_text,
        "pub fn alpha(x: i32) -> i32 {\r\n    x + 10\r\n}\r\n\r\n// before beta\r\npub fn beta(y: i32) -> i32 {\r\n    y * 2\r\n}\r\npub fn gamma() -> i32 {\r\n    42\r\n}\r\n"
    );

    // Overlapping symbol operations on the same symbol must be rejected with [effects: none].
    let overlap = run_apply_edits_with_provider(
        json!({
            "edits": [
                {
                    "path": "lib.rs",
                    "replace_symbol": "beta",
                    "replacement": "pub fn beta() {}"
                },
                {
                    "path": "lib.rs",
                    "insert_symbol": "beta",
                    "insert": "before",
                    "replacement": "// nope"
                }
            ]
        }),
        dir.path(),
        default_cfg(),
        Some(Arc::clone(&analyzer)),
    )
    .await;
    assert!(
        overlap.is_error && overlap.text.contains("[effects: none]"),
        "{}",
        overlap.text
    );

    for bad_edits in [
        json!([{ "path": "lib.rs", "replace_symbol": "alpha", "target": "x", "replacement": "y" }]),
        json!([{ "path": "lib.rs", "insert_symbol": "alpha", "replacement": "// doc" }]),
        json!([{ "path": "lib.rs", "replace_symbol": "alpha", "insert_symbol": "beta", "insert": "before", "replacement": "x" }]),
        json!([{ "path": "lib.rs", "delete_symbol": "alpha", "replacement": "" }]),
        json!([{ "path": "lib.rs", "delete_symbol": "alpha", "replace_symbol": "gamma", "replacement": "" }]),
        json!([{ "path": "lib.rs", "delete_symbol": "alpha", "hunks": [{"start_line": 2, "replacement": ""}] }]),
    ] {
        let bad = run_apply_edits_with_provider(
            json!({ "edits": bad_edits }),
            dir.path(),
            default_cfg(),
            Some(Arc::clone(&analyzer)),
        )
        .await;
        assert!(
            bad.is_error,
            "expected invalid symbol edit rejection: {}",
            bad.text
        );
    }
}

#[tokio::test]
async fn insert_symbol_keeps_ts_directives_with_their_original_declarations() {
    let dir = TestDir::new("insert-symbol-directives");
    let path = dir.path().join("example.ts");
    let header = "\u{feff}// @ts-check\r\n// mentions @ts-ignore\r\n";
    let target = "// @ts-ignore\r\nexport const target = '/* @ts-ignore */';\r\n";
    let next = "/* @ts-expect-error */\r\nexport const next: number = 'old';\r\n";
    fs::write(&path, format!("{header}{target}{next}")).unwrap();
    let before = "export const broken: number = 'bad';";
    let after = "export const added = 2;";
    let result = run_apply_edits_with_provider(
        json!({"syntax_check":"strict", "edits":[{"path":"example.ts", "symbol_edits":[
            {"insert_symbol":"target", "insert":"before", "replacement":before},
            {"insert_symbol":"target", "insert":"after", "replacement":after}
        ]}]}),
        dir.path(),
        default_cfg(),
        Some(Arc::new(TreeSitterAstAnalyzer)),
    )
    .await;
    assert!(!result.is_error, "{}", result.text);
    assert_eq!(
        fs::read_to_string(path).unwrap(),
        format!("{header}{before}\r\n{target}{after}\r\n{next}")
    );
}

#[tokio::test]
async fn replacing_a_typescript_declaration_with_comments_removes_its_directive() {
    let dir = TestDir::new("replace-symbol-with-comments");
    let path = dir.path().join("example.ts");
    let initial = concat!(
        "// @ts-expect-error\r\n",
        "export const removed: number = \"bad\";\r\n",
        "export const kept: number = \"also bad\";\r\n"
    );
    fs::write(&path, initial).unwrap();
    let result = run_apply_edits_with_provider(
        json!({"syntax_check":"strict", "edits":[{
            "path":"example.ts", "replace_symbol":"removed",
            "replacement":"// removed declaration"
        }]}),
        dir.path(),
        default_cfg(),
        Some(Arc::new(TreeSitterAstAnalyzer)),
    )
    .await;
    assert!(!result.is_error, "{}", result.text);
    assert_eq!(
        fs::read_to_string(path).unwrap(),
        concat!(
            "// removed declaration\r\n",
            "export const kept: number = \"also bad\";\r\n"
        )
    );
}

#[tokio::test]
async fn insert_symbol_before_keeps_internal_jsdoc_on_the_original_declaration() {
    let dir = TestDir::new("insert-symbol-jsdoc");
    let path = dir.path().join("example.ts");
    let initial = "/** @internal */\r\nexport class Existing {}\r\n";
    fs::write(&path, initial).unwrap();
    let result = run_apply_edits_with_provider(
        json!({"syntax_check":"strict", "edits":[{
            "path":"example.ts", "insert_symbol":"Existing", "insert":"before",
            "replacement":"export class Added {}"
        }]}),
        dir.path(),
        default_cfg(),
        Some(Arc::new(TreeSitterAstAnalyzer)),
    )
    .await;
    assert!(!result.is_error, "{}", result.text);
    assert_eq!(
        fs::read_to_string(path).unwrap(),
        "export class Added {}\r\n/** @internal */\r\nexport class Existing {}\r\n"
    );
}

#[tokio::test]
async fn insert_symbol_after_refuses_an_inline_directive_on_the_last_line() {
    let dir = TestDir::new("insert-after-shared-directive");
    let path = dir.path().join("example.ts");
    for item in [
        "export const item = /* @ts-ignore */ 1;",
        "export function item() { /* @ts-ignore */ }",
    ] {
        let original = format!("{item}\nexport const next = 1;\n");
        fs::write(&path, &original).unwrap();
        let result = run_apply_edits_with_provider(
            json!({"syntax_check":"strict", "edits":[{
                "path":"example.ts", "insert_symbol":"item", "insert":"after",
                "replacement":"export const broken: number = 'bad';"
            }]}),
            dir.path(),
            default_cfg(),
            Some(Arc::new(TreeSitterAstAnalyzer)),
        )
        .await;
        assert!(
            result.is_error && result.text.contains("boundary"),
            "{item}"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }
}

async fn delete_symbol_and_check(file: &str, initial: &str, expected: &str) {
    let dir = TestDir::new("delete-symbol-comments");
    let path = dir.path().join(file);
    fs::write(&path, initial).unwrap();
    let result = run_apply_edits_with_provider(
        json!({"syntax_check":"strict", "edits":[{"path":file, "delete_symbol":"gone"}]}),
        dir.path(),
        default_cfg(),
        Some(Arc::new(TreeSitterAstAnalyzer)),
    )
    .await;
    assert!(!result.is_error, "{}", result.text);
    assert_eq!(fs::read_to_string(&path).unwrap(), expected);
}

#[tokio::test]
async fn delete_symbol_removes_ts_directive_before_it_can_mask_next_error() {
    delete_symbol_and_check(
        "example.ts",
        concat!(
            "\u{feff}// @ts-check\r\n// keep\r\n",
            "// @ts-expect-error: incompatible type\r\n",
            "export const gone: number = 'one';\r\n",
            "export const kept: number = 'two';\r\n"
        ),
        "\u{feff}// @ts-check\r\n// keep\r\nexport const kept: number = 'two';\r\n",
    )
    .await;
}

#[tokio::test]
async fn delete_symbol_removes_rust_outer_docs_but_keeps_module_docs_and_comments() {
    delete_symbol_and_check(
        "lib.rs",
        "//! module\n//// keep\n/// one\n/// two\n#[inline]\npub fn gone() {}\n",
        "//! module\n//// keep\n",
    )
    .await;
}

#[tokio::test]
async fn delete_symbol_distinguishes_directives_and_block_docs_from_ordinary_comments() {
    delete_symbol_and_check(
        "lib.rs",
        "/*! module */\n/* keep */\n/** outer\n * docs */\nfn gone() {}",
        "/*! module */\n/* keep */",
    )
    .await;
    delete_symbol_and_check(
        "example.tsx",
        "// mentions @ts-ignore\n/* @ts-ignore */\n\nexport const gone = 0;\n",
        "// mentions @ts-ignore\n",
    )
    .await;
}

#[tokio::test]
async fn delete_symbol_refuses_a_directive_sharing_a_line_with_another_declaration() {
    let dir = TestDir::new("delete-shared-directive");
    let path = dir.path().join("example.ts");
    let initial = "const kept = 1; // @ts-ignore\nexport const gone: number = 'bad';\n";
    fs::write(&path, initial).unwrap();
    let result = run_apply_edits_with_provider(
        json!({"edits":[{"path":"example.ts","delete_symbol":"gone"}]}),
        dir.path(),
        default_cfg(),
        Some(Arc::new(TreeSitterAstAnalyzer)),
    )
    .await;
    assert!(
        result.is_error && result.text.contains("boundary"),
        "{}",
        result.text
    );
    assert_eq!(fs::read_to_string(path).unwrap(), initial);
}

#[tokio::test]
async fn whitespace_symbol_replacement_removes_the_directive_but_keeps_requested_spacing() {
    let dir = TestDir::new("blank-symbol-replacement");
    let path = dir.path().join("sample.ts");
    let initial = "// @ts-ignore\nexport const gone = 1;\nexport const kept = 2;\n";
    fs::write(&path, initial).unwrap();
    let result = run_apply_edits_with_provider(
        json!({"edits":[{"path":"sample.ts", "symbol_edits":[
            {"replace_symbol":"gone", "replacement":" \n"}
        ]}]}),
        dir.path(),
        default_cfg(),
        Some(Arc::new(TreeSitterAstAnalyzer)),
    )
    .await;
    assert!(!result.is_error, "{}", result.text);
    assert_eq!(
        fs::read_to_string(path).unwrap(),
        " \nexport const kept = 2;\n"
    );
}

#[tokio::test]
async fn mixed_symbol_and_text_edits_share_one_revision_and_preserve_bom_and_eol() {
    let dir = TestDir::new("mixed-symbols");
    let path = dir.path().join("lib.rs");
    let initial = "fn alpha() {}\nfn beta() {}\nfn gamma() {}\nfn delta() {}\n";
    let expected = "fn renamed() {}\nfn added() {}\nfn beta() {}\nfn changed() {}\n";
    let encoded = |text: &str| format!("\u{feff}{}", text.replace('\n', "\r\n"));
    fs::write(&path, encoded(initial)).unwrap();
    for dry_run in [true, false] {
        let result = run_apply_edits_with_provider(
            json!({"dry_run": dry_run, "strict_rev": true, "edits": [
                {"path":"lib.rs", "expected_rev":content_rev(initial),
                 "replace_symbol":"alpha", "replacement":"fn renamed() {}",
                 "hunks":[{"target":"delta", "replacement":"changed"}]},
                {"path":"lib.rs", "insert_symbol":"beta", "insert":"before", "replacement":"fn added() {}"},
                {"path":"lib.rs", "delete_symbol":"gamma"}
            ]}),
            dir.path(),
            default_cfg(),
            Some(Arc::new(TreeSitterAstAnalyzer)),
        )
        .await;
        assert!(!result.is_error, "{}", result.text);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            encoded(if dry_run { initial } else { expected })
        );
        if !dry_run {
            assert_eq!(
                result.structured_content.unwrap()["revisions"]["lib.rs"],
                content_rev(expected)
            );
        }
    }
}

#[tokio::test]
async fn mixed_symbol_edits_reject_overlaps_chaining_and_stale_snapshot_atomically() {
    let dir = TestDir::new("mixed-symbols-errors");
    let path = dir.path().join("lib.rs");
    let initial = "fn alpha() {}\nfn beta() {}\n";
    fs::write(&path, initial).unwrap();
    for (symbol, hunk, reason) in [
        (
            json!({"delete_symbol":"alpha"}),
            json!({"target":"alpha", "replacement":"changed"}),
            "overlap",
        ),
        (
            json!({"replace_symbol":"alpha", "replacement":"fn new_name() {}"}),
            json!({"target":"new_name", "replacement":"changed"}),
            "not found",
        ),
        (
            json!({"delete_symbol":"alpha", "expected_rev":"000000000000"}),
            json!({"target":"beta", "replacement":"changed"}),
            "expected_rev",
        ),
    ] {
        let mut entry = symbol;
        entry["path"] = json!("lib.rs");
        let result = run_apply_edits_with_provider(
            json!({"edits":[entry, {"path":"lib.rs", "hunks":[hunk]}, {"path":"other.rs", "create":""}]}),
            dir.path(),
            default_cfg(),
            Some(Arc::new(TreeSitterAstAnalyzer)),
        )
        .await;
        assert!(
            result.is_error && result.text.contains(reason),
            "{}",
            result.text
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), initial);
        assert!(!dir.path().join("other.rs").exists());
    }
}

#[tokio::test]
async fn strict_syntax_checks_the_bytes_produced_by_the_formatter_before_commit() {
    let dir = TestDir::new("format-strict");
    let bin = dir.path().join("node_modules/.bin");
    fs::create_dir_all(&bin).unwrap();
    fs::write(
        bin.join("biome.cmd"),
        "@echo off\r\necho export const x = ;\r\n",
    )
    .unwrap();
    let path = dir.path().join("subject.ts");
    let original = b"\xef\xbb\xbfexport const x = 1;\r\n";
    fs::write(&path, original).unwrap();
    let out = run_apply_edits_with_provider(
        json!({
            "format":true, "syntax_check":"strict",
            "edits":[{"path":"subject.ts", "target":"x = 1", "replacement":"x = 2"}]
        }),
        dir.path(),
        default_cfg(),
        Some(Arc::new(TreeSitterAstAnalyzer)),
    )
    .await;
    assert!(
        out.is_error && out.text.contains("Syntax check failed"),
        "{}",
        out.text
    );
    assert!(out.text.contains("[effects: none]"));
    assert_eq!(fs::read(path).unwrap(), original);

    // A clean final recheck of the surviving file must keep an earlier strict rejection.
    fs::write(
        bin.join("biome.cmd"),
        "@echo off\r\necho export const y = 2;\r\n",
    )
    .unwrap();
    let partial = run_apply_edits_with_provider(
        json!({
            "format":true, "syntax_check":"strict", "best_effort":true,
            "edits":[
                {"path":"subject.ts", "target":"x = 1", "replacement":"x = "},
                {"path":"valid.ts", "create":"export const y=2;\n"}
            ]
        }),
        dir.path(),
        default_cfg(),
        Some(Arc::new(TreeSitterAstAnalyzer)),
    )
    .await;
    assert_eq!(partial.structured_content.unwrap()["syntax"], "failed");
    assert_eq!(fs::read(dir.path().join("subject.ts")).unwrap(), original);
    assert!(
        fs::read_to_string(dir.path().join("valid.ts"))
            .unwrap()
            .contains("y = 2")
    );
}

#[tokio::test]
async fn format_flag_respects_profile_code_dry_run_preserves_bom_crlf_utf16_and_skips_on_error() {
    let dir = TestDir::new("format-flag");
    let bin_dir = dir.path().join("node_modules").join(".bin");
    fs::create_dir_all(&bin_dir).expect("mkdir .bin");
    let biome_cmd = bin_dir.join("biome.cmd");
    let flag_path = bin_dir.join("ran.flag");

    fs::write(
        &biome_cmd,
        "@echo off\r\necho ran > \"%~dp0ran.flag\"\r\necho export const formatted = 1;\r\necho export const second = 2;\r\n",
    )
    .expect("write mock biome.cmd");

    let ts_path = dir.path().join("subject.ts");
    fs::write(&ts_path, b"\xef\xbb\xbfexport const raw=0;\r\n").expect("seed subject.ts");

    // 1. `--profile code` (`command_execution_allowed: false`) rejects `format: true` when not dry_run.
    let denied = run_apply_edits_with_services(
        json!({
            "format": true,
            "edits": [{ "path": "subject.ts", "target": "raw=0", "replacement": "raw=1" }]
        }),
        dir.path(),
        default_cfg(),
        None,
        EditServices {
            command_execution_allowed: false,
            ..Default::default()
        },
    )
    .await;
    assert!(
        denied.is_error && denied.text.contains("[effects: none]"),
        "expected profile code denial: {}",
        denied.text
    );
    assert!(!flag_path.exists(), "formatter must not run when denied");
    assert_eq!(
        fs::read(&ts_path).expect("read untouched"),
        b"\xef\xbb\xbfexport const raw=0;\r\n"
    );

    // 2. `format: true` + `dry_run: true` is allowed even under `--profile code` and skips spawning.
    let dry = run_apply_edits_with_services(
        json!({
            "format": true,
            "dry_run": true,
            "edits": [{ "path": "subject.ts", "target": "raw=0", "replacement": "raw=1" }]
        }),
        dir.path(),
        default_cfg(),
        None,
        EditServices {
            command_execution_allowed: false,
            ..Default::default()
        },
    )
    .await;
    assert!(
        !dry.is_error,
        "dry_run with format should succeed: {}",
        dry.text
    );
    assert!(
        dry.text.contains("[format: skipped in dry_run]"),
        "missing dry_run format note: {}",
        dry.text
    );
    assert!(!flag_path.exists(), "formatter must not run in dry_run");

    // 3. Real `format: true` formats via workspace biome.cmd, preserves UTF-8 BOM + CRLF, and reports formatted rev.
    let formatted_out = run_apply_edits_with_provider(
        json!({
            "format": true,
            "edits": [{ "path": "subject.ts", "target": "raw=0", "replacement": "raw=1" }]
        }),
        dir.path(),
        default_cfg(),
        None,
    )
    .await;
    assert!(
        !formatted_out.is_error,
        "format edit failed: {}",
        formatted_out.text
    );
    assert!(flag_path.exists(), "mock biome.cmd should have run");
    let expected_norm = "export const formatted = 1;\nexport const second = 2;\n";
    let expected_bytes = b"\xef\xbb\xbfexport const formatted = 1;\r\nexport const second = 2;\r\n";
    assert_eq!(fs::read(&ts_path).expect("read formatted"), expected_bytes);
    let expected_rev = content_rev(expected_norm);
    assert!(
        formatted_out
            .text
            .contains(&format!("[rev:{expected_rev}]")),
        "reported rev must reflect formatted content ({expected_rev}): {}",
        formatted_out.text
    );

    // 4. UTF-16LE with BOM + LF preservation when input was UTF-16LE + BOM + LF.
    let u16_path = dir.path().join("u16.ts");
    let u16_seed = encode_text_buffer_strict(
        "export const u=1;\n",
        DetectedEncoding::Utf16Le,
        true,
        "u16.ts",
    )
    .expect("encode utf16le");
    fs::write(&u16_path, &u16_seed).expect("write u16.ts");
    let u16_out = run_apply_edits_with_provider(
        json!({
            "format": true,
            "edits": [{ "path": "u16.ts", "target": "u=1", "replacement": "u=2" }]
        }),
        dir.path(),
        default_cfg(),
        None,
    )
    .await;
    assert!(!u16_out.is_error, "utf16 format failed: {}", u16_out.text);
    let expected_u16 =
        encode_text_buffer_strict(expected_norm, DetectedEncoding::Utf16Le, true, "u16.ts")
            .expect("expected utf16le");
    assert_eq!(fs::read(&u16_path).expect("read u16.ts"), expected_u16);

    // 5. Failing formatter exits non-zero -> edit still commits pre-format bytes with `[format: skipped (...)]`.
    fs::write(
        &biome_cmd,
        "@echo off\r\necho mock format syntax error 1>&2\r\nexit /b 2\r\n",
    )
    .expect("write failing biome.cmd");
    let fallback_path = dir.path().join("fallback.ts");
    fs::write(&fallback_path, "export const x=1;\n").expect("seed fallback.ts");
    let skip_out = run_apply_edits_with_provider(
        json!({
            "format": true,
            "edits": [{ "path": "fallback.ts", "target": "x=1", "replacement": "x=9" }]
        }),
        dir.path(),
        default_cfg(),
        None,
    )
    .await;
    assert!(
        !skip_out.is_error,
        "formatter error must not fail edit: {}",
        skip_out.text
    );
    assert!(
        skip_out.text.contains("[format: skipped ("),
        "expected skipped annotation: {}",
        skip_out.text
    );
    assert_eq!(
        fs::read_to_string(&fallback_path).expect("read fallback"),
        "export const x=9;\n"
    );
}

#[tokio::test]
async fn api_impact_hint_recommends_current_callers_in_preview_and_git_diff_only_after_commit() {
    let dir = TestDir::new("api-impact-hint");
    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);
    fs::write(
        dir.path().join("api.rs"),
        "pub fn compute(val: i32) -> i32 {\n    val\n}\n",
    )
    .expect("seed api.rs");

    let mut request = json!({
        "dry_run": true,
        "edits": [{
            "path": "api.rs",
            "hunks": [{ "target": "val: i32", "replacement": "val: i64" }]
        }]
    });
    let preview = run_apply_edits_with_provider(
        request.clone(),
        dir.path(),
        default_cfg(),
        Some(Arc::clone(&analyzer)),
    )
    .await;
    assert!(
        !preview.is_error
            && preview.text.contains("task_context")
            && !preview.text.contains("diff_impact")
            && !preview.text.contains("diff-impact"),
        "{}",
        preview.text
    );
    request["dry_run"] = false.into();
    let out =
        run_apply_edits_with_provider(request, dir.path(), default_cfg(), Some(analyzer)).await;
    assert!(!out.is_error, "{}", out.text);
    assert!(
        out.text.contains("[api-impact:")
            && out.text.contains("analyze(action: \"diff_impact\")")
            && out.text.contains("agyrs diff-impact"),
        "missing expected api-impact guidance: {}",
        out.text
    );
}

#[tokio::test]
async fn format_flag_cancels_promptly_without_mutating_disk() {
    use std::time::{Duration, Instant};
    use tokio_util::sync::CancellationToken;

    let dir = TestDir::new("format-cancel");
    let bin_dir = dir.path().join("node_modules").join(".bin");
    fs::create_dir_all(&bin_dir).expect("mkdir .bin");
    fs::write(
        bin_dir.join("biome.cmd"),
        "@echo off\r\nping -n 15 127.0.0.1 >nul\r\n",
    )
    .expect("write slow biome.cmd");

    let ts_path = dir.path().join("slow.ts");
    fs::write(&ts_path, "export const v = 1;\n").expect("seed slow.ts");

    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    let trigger_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        cancel_trigger.cancel();
    });

    let started = Instant::now();
    let out = tokio::time::timeout(
        Duration::from_secs(3),
        run_apply_edits_with_services(
            json!({
                "format": true,
                "edits": [{ "path": "slow.ts", "target": "v = 1", "replacement": "v = 2" }]
            }),
            dir.path(),
            default_cfg(),
            None,
            EditServices {
                cancel: Some(&cancel),
                ..Default::default()
            },
        ),
    )
    .await
    .expect("cancelled format: true edit must return promptly instead of waiting 10s");
    let elapsed = started.elapsed();
    trigger_task.await.expect("cancel trigger task");

    assert!(elapsed < Duration::from_secs(3), "elapsed={elapsed:?}");
    assert!(out.is_error, "expected cancelled error: {}", out.text);
    assert!(
        out.text.contains("[effects: none]"),
        "expected [effects: none] tag: {}",
        out.text
    );
    let state = out.structured_content.as_ref().expect("structured state");
    assert_eq!(state["effects"], "none");
    assert_eq!(
        fs::read_to_string(&ts_path).expect("read slow.ts"),
        "export const v = 1;\n"
    );
}
