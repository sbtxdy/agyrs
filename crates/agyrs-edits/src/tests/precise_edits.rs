use super::{TestDir, default_cfg};
use crate::{EditServices, run_apply_edits_with_services, run_checkpoint};
use agyrs_core::{ToolOutput, ToolRuntimeConfig, rev::content_rev, workspace::WorkspaceEngine};
use agyrs_outline::TreeSitterAstAnalyzer;
use serde_json::{Value, json};
use std::{fs, sync::Arc};

fn config() -> ToolRuntimeConfig {
    ToolRuntimeConfig {
        workspace_engine: Some(WorkspaceEngine::global()),
        ..default_cfg()
    }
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

#[tokio::test]
async fn plan_id_binds_inputs_options_session_cwd_and_raw_bytes() {
    let dir = TestDir::new("plan-id");
    let other = TestDir::new("plan-id-other");
    let path = dir.path().join("file.txt");
    fs::write(&path, "old\n").unwrap();
    fs::write(other.path().join("file.txt"), "old\n").unwrap();
    let mut request = json!({"dry_run":true, "show_diff":true, "session_id":"first",
        "edits":[{"path":"file.txt","target":"old","replacement":"next"}]});
    let preview = apply(&dir, request.clone()).await;
    assert!(!preview.is_error, "{}", preview.text);
    let id = preview.structured_content.unwrap()["plan_id"].clone();
    assert!(id.is_string(), "{}", preview.text);
    request["plan_id"] = id;
    request["dry_run"] = false.into();
    request["show_diff"] = false.into();
    for (key, value) in [
        ("session_id", json!("second")),
        ("strict_rev", json!(true)),
        ("auto_mark", json!(true)),
        ("best_effort", json!(true)),
        ("verify", json!("echo should-not-run")),
        (
            "edits",
            json!([{"path":"file.txt","target":"old","replacement":"different"}]),
        ),
    ] {
        let mut stale = request.clone();
        stale[key] = value;
        let out = apply(&dir, stale).await;
        assert!(out.is_error && out.text.contains("plan_id"), "{}", out.text);
        assert_eq!(fs::read(&path).unwrap(), b"old\n");
    }
    assert!(apply(&other, request.clone()).await.is_error);
    fs::write(&path, "missing anchor\n").unwrap();
    let missing = apply(&dir, request.clone()).await;
    assert!(
        missing.is_error && missing.text.contains("plan_id"),
        "{}",
        missing.text
    );
    assert_eq!(fs::read(&path).unwrap(), b"missing anchor\n");
    fs::write(&path, "old\r\n").unwrap();
    assert!(apply(&dir, request.clone()).await.is_error);
    assert_eq!(fs::read(&path).unwrap(), b"old\r\n");
    fs::write(&path, "old\n").unwrap();
    let out = apply(&dir, request).await;
    assert!(!out.is_error, "{}", out.text);
    assert_eq!(fs::read(&path).unwrap(), b"next\n");
}

#[tokio::test]
async fn formatter_preview_is_explicit_permission_checked_and_binds_final_bytes() {
    let dir = TestDir::new("format-plan");
    let path = dir.path().join("subject.ts");
    let bin = dir.path().join("node_modules/.bin");
    fs::create_dir_all(&bin).unwrap();
    let fmt = bin.join("biome.cmd");
    let formatter =
        "@echo off\r\necho ran > \"%~dp0ran.flag\"\r\necho export const formatted = 1;\r\n";
    fs::write(&fmt, formatter).unwrap();
    let source = "export const raw=0;\r\n";
    fs::write(&path, source).unwrap();
    let mut request = json!({"dry_run":true, "show_diff":true, "format":true,
        "edits":[{"path":"subject.ts","target":"raw=0","replacement":"raw=1"}]});
    let skipped = apply(&dir, request.clone()).await;
    assert!(skipped.structured_content.unwrap().get("plan_id").is_none());
    request["preview_format"] = true.into();
    let denied = run_apply_edits_with_services(
        request.clone(),
        dir.path(),
        config(),
        None,
        EditServices {
            command_execution_allowed: false,
            ..Default::default()
        },
    )
    .await;
    assert!(
        denied.is_error && denied.text.contains("disabled"),
        "{}",
        denied.text
    );
    assert!(!bin.join("ran.flag").exists());
    let preview = apply(&dir, request.clone()).await;
    assert!(
        !preview.is_error && preview.text.contains("formatted = 1"),
        "{}",
        preview.text
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), source);
    request["plan_id"] = preview.structured_content.unwrap()["plan_id"].clone();
    request["preview_format"] = false.into();
    request["dry_run"] = false.into();
    fs::write(&fmt, formatter.replace("formatted = 1", "formatted = 2")).unwrap();
    let changed = apply(&dir, request.clone()).await;
    assert!(
        changed.is_error && changed.text.contains("plan_id"),
        "{}",
        changed.text
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), source);
    fs::write(&fmt, formatter).unwrap();
    let out = apply(&dir, request).await;
    assert!(!out.is_error, "{}", out.text);
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "export const formatted = 1;\r\n"
    );
}

#[tokio::test]
async fn multiple_symbol_edits_share_snapshot_with_hunks_and_reject_overlap() {
    let dir = TestDir::new("symbol-array");
    let path = dir.path().join("file.rs");
    let original = "fn one() {}\nfn two() {}\nfn three() {}\nconst C: i32 = 1;\n";
    fs::write(&path, original).unwrap();
    let mut request = json!({"edits":[{"path":"file.rs", "symbol_edits":[
        {"replace_symbol":"one", "replacement":"fn renamed() {}"},
        {"delete_symbol":"two"},
        {"insert_symbol":"three", "insert":"after", "replacement":"fn four() {}"}],
        "hunks":[{"target":"one", "replacement":"oops"}]}]});
    let err = apply(&dir, request.clone()).await;
    assert!(err.is_error && err.text.contains("overlap"), "{}", err.text);
    assert_eq!(fs::read_to_string(&path).unwrap(), original);
    request["edits"][0]["hunks"][0] = json!({"target":"1", "replacement":"2"});
    let out = apply(&dir, request).await;
    assert!(!out.is_error, "{}", out.text);
    assert_eq!(
        fs::read_to_string(path).unwrap(),
        "fn renamed() {}\nfn three() {}\nfn four() {}\nconst C: i32 = 2;\n"
    );
}

#[tokio::test]
async fn config_path_replaces_only_selected_value_and_preserves_comments_and_encoding() {
    let dir = TestDir::new("config-edits");
    for (file, source, pointer) in [
        (
            "file.json",
            "\u{feff}{\r\n  \"a/b\": [3, 12], \"x\": 3\r\n}\r\n",
            "/a~1b/1",
        ),
        (
            "file.jsonc",
            "{ /* note */ \"a\": { \"x\": 12, }, // keep\r\n}\r\n",
            "/a/x",
        ),
        (
            "file.toml",
            "[a.b]\n\"a.b\"  =  [3, 12] # keep\n",
            "/a/b/a.b/1",
        ),
    ] {
        let path = dir.path().join(file);
        fs::write(&path, source).unwrap();
        let mut request = json!({"edits":[{"path":file,"config_path":pointer,"replacement":"7"}]});
        let out = apply(&dir, request.clone()).await;
        assert!(!out.is_error, "{}", out.text);
        request["edits"][0]["replacement"] = "7\ninjected=1".into();
        assert!(apply(&dir, request).await.is_error);
        assert_eq!(fs::read_to_string(path).unwrap(), source.replace("12", "7"));
    }
}

#[tokio::test]
async fn config_path_rejects_implicit_toml_keys_but_edits_values_under_them() {
    let dir = TestDir::new("config-dotted");
    let path = dir.path().join("file.toml");
    let source = "server = { host.name = \"localhost\", host.port = 443 } # keep\n";
    fs::write(&path, source).unwrap();
    let mut request = json!({"edits":[{"path":"file.toml","config_path":"/server/host"}]});
    for literal in ["123", "\"api\"", "true"] {
        request["edits"][0]["replacement"] = json!(literal);
        let out = apply(&dir, request.clone()).await;
        assert!(
            out.is_error && out.text.contains("existing value"),
            "{}",
            out.text
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), source);
    }
    request["edits"][0]["config_path"] = json!("/server/host/name");
    request["edits"][0]["replacement"] = json!("\"api\"");
    let out = apply(&dir, request).await;
    assert!(!out.is_error, "{}", out.text);
    assert_eq!(
        fs::read_to_string(path).unwrap(),
        source.replace("localhost", "api")
    );
}

#[tokio::test]
async fn config_path_rejects_structural_and_symbol_edits_in_the_same_entry() {
    let dir = TestDir::new("config-exclusive");
    for (key, value) in [
        ("symbol_edits", json!([{"delete_symbol":"name"}])),
        (
            "ast",
            json!({"language":"typescript","pattern":"name","replacement":"other"}),
        ),
    ] {
        let mut edit = json!({"path":"file.toml","config_path":"/name","replacement":"7"});
        edit[key] = value;
        let out = apply(&dir, json!({"edits":[edit]})).await;
        assert!(
            out.is_error && out.text.contains("'config_path' requires only"),
            "{}",
            out.text
        );
    }
}

#[tokio::test]
async fn failed_commit_does_not_consume_the_first_write_mark() {
    let dir = TestDir::new("retry-auto-mark");
    let path = dir.path().join("file.txt");
    fs::write(&path, "old").unwrap();
    let original = fs::metadata(&path).unwrap().permissions();
    let mut readonly = original.clone();
    readonly.set_readonly(true);
    fs::set_permissions(&path, readonly).unwrap();
    let request = json!({"auto_mark":true, "session_id":"retry",
        "edits":[{"path":"file.txt", "target":"old", "replacement":"new"}]});
    let failed = apply(&dir, request.clone()).await;
    fs::set_permissions(&path, original).unwrap();
    assert!(
        failed.is_error && failed.text.contains("read-only"),
        "{}",
        failed.text
    );
    assert_eq!(failed.structured_content.unwrap()["effects"], "none");
    let intervening = apply(
        &dir,
        json!({"session_id":"retry",
        "edits":[{"path":"other.txt","create":"keep"}]}),
    )
    .await;
    assert!(!intervening.is_error, "{}", intervening.text);
    let retry = apply(&dir, request).await;
    assert!(!retry.is_error, "{}", retry.text);
    let rollback = run_checkpoint(
        json!({"action":"rollback", "session_id":"retry", "target":"first-write"}),
        dir.path(),
        config(),
    )
    .await;
    assert!(!rollback.is_error, "{}", rollback.text);
    assert_eq!(fs::read(&path).unwrap(), b"old");
    assert_eq!(fs::read(dir.path().join("other.txt")).unwrap(), b"keep");
}

#[tokio::test]
async fn auto_mark_keeps_a_single_restore_point_before_the_first_effective_write() {
    let dir = TestDir::new("auto-mark");
    let path = dir.path().join("file.txt");
    fs::write(&path, "before").unwrap();
    let mut request = json!({"auto_mark":true, "session_id":"test", "dry_run":true,
        "edits":[{"path":"file.txt", "target":"before", "replacement":"after"}]});
    let preview = apply(&dir, request.clone()).await;
    assert!(!preview.is_error && !preview.text.contains("first-write"));
    request["dry_run"] = false.into();
    request["edits"][0]["replacement"] = "before".into();
    let noop = apply(&dir, request).await;
    assert!(!noop.is_error && !noop.text.contains("first-write"));
    for (old, new) in [("before", "after"), ("after", "again")] {
        let out = apply(
            &dir,
            json!({"auto_mark":true, "session_id":"test",
            "edits":[{"path":"file.txt", "target":old, "replacement":new}]}),
        )
        .await;
        assert!(
            !out.is_error && out.text.contains("first-write"),
            "{}",
            out.text
        );
    }
    let out = run_checkpoint(
        json!({"action":"rollback", "session_id":"test", "target":"first-write"}),
        dir.path(),
        config(),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    assert_eq!(fs::read(&path).unwrap(), b"before");
    let standalone = crate::run_apply_edits(
        json!({"auto_mark":true, "edits":[{"path":"file.txt", "target":"before", "replacement":"after"}]}),
        dir.path(), default_cfg(),
    ).await;
    assert!(
        !standalone.is_error && standalone.text.contains("auto_mark: unavailable"),
        "{}",
        standalone.text
    );
}

#[tokio::test]
async fn ast_count_guard_precedes_match_selection_and_rejects_missing_match_ids() {
    let dir = TestDir::new("match-guard");
    let path = dir.path().join("file.ts");
    let source = "old(1); old(2);\n";
    fs::write(&path, source).unwrap();
    let rev = content_rev(source);
    let mut request = json!({"edits":[{"path":"file.ts","expected_rev":rev,"ast":{
        "language":"typescript", "pattern":"old($X)","replacement":"newFn($X)",
        "expected_matches":1, "match_id":"missing"}}]});
    let out = apply(&dir, request.clone()).await;
    assert!(
        out.is_error && out.text.contains("expected_matches"),
        "{}",
        out.text
    );
    request["edits"][0]["ast"]["expected_matches"] = 2.into();
    let out = apply(&dir, request.clone()).await;
    assert!(
        out.is_error && out.text.contains("match_id"),
        "{}",
        out.text
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), source);
    request["edits"][0]["ast"]["match_id"] = agyrs_core::structural::match_id(&rev, 8..14).into();
    let out = apply(&dir, request).await;
    assert!(!out.is_error, "{}", out.text);
    assert_eq!(fs::read_to_string(&path).unwrap(), "old(1); newFn(2);\n");
}
