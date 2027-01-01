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
async fn ambiguous_hunks_group_by_callable_without_relaxing_symbol_scope() {
    let dir = TestDir::new("hunk-owners");
    let path = dir.path().join("lib.rs");
    let source = "impl A {
    fn choose() {
        work();
        work();
    }
}
fn single() {
    work();
}
impl B {
    fn choose() {
        work();
        work();
        work();
    }
}
";
    fs::write(&path, source).unwrap();
    let mut args = json!({"dry_run":true, "show_diff":true, "edits":[{
        "path":"lib.rs", "hunks":[{"target":"work();", "replacement":"changed();"}]
    }]});
    let ambiguous = apply(&dir, args.clone()).await;
    assert!(ambiguous.is_error, "{}", ambiguous.text);
    for expected in [
        "matched 6 times",
        "L3,4",
        "A::choose",
        "L8",
        "single",
        "L12,13,14",
        "B::choose",
        "Hint: set symbol",
    ] {
        assert!(ambiguous.text.contains(expected), "{}", ambiguous.text);
    }
    assert!(!ambiguous.text.contains("work();"), "{}", ambiguous.text);
    args["edits"][0]["hunks"][0]["symbol"] = json!("single");
    let unique = apply(&dir, args.clone()).await;
    assert!(
        !unique.is_error && unique.text.contains("1 match"),
        "{}",
        unique.text
    );
    args["edits"][0]["hunks"][0]["symbol"] = json!("B::choose");
    let scoped = apply(&dir, args).await;
    assert!(
        scoped.is_error && scoped.text.contains("matched 3 times"),
        "{}",
        scoped.text
    );
    assert!(
        scoped.text.contains("L12,13,14")
            && scoped.text.contains("B::choose")
            && scoped
                .text
                .contains("replace 'symbol' with start_line/end_line")
            && !scoped.text.contains("Hint: set symbol"),
        "{}",
        scoped.text
    );
    assert_eq!(fs::read_to_string(path).unwrap(), source);
}

#[tokio::test]
async fn ambiguous_hunks_show_adjacent_context_once_within_one_callable() {
    let dir = TestDir::new("hunk-neighbors");
    let path = dir.path().join("lib.rs");
    let source = "fn dispatch() {
    before();
    work();
    shared();
    work();
    after();
    left();
    work();
    middle();
    work();
    right();
}
";
    fs::write(&path, source).unwrap();
    let out = apply(
        &dir,
        json!({"edits":[{"path":"lib.rs", "target":"work();", "replacement":"changed();"}]}),
    )
    .await;
    assert!(
        out.is_error && out.text.contains("matched 4 times"),
        "{}",
        out.text
    );
    assert!(out.text.contains("dispatch") && !out.text.contains("Hint: set symbol"));
    for line in [
        "before();",
        "shared();",
        "after();",
        "left();",
        "middle();",
        "right();",
    ] {
        assert_eq!(out.text.matches(line).count(), 1, "{}", out.text);
    }
    assert_eq!(fs::read(&path).unwrap(), source.as_bytes());

    let same_line = "fn dispatch() {\n    before();\n    work(); work();\n    after();\n}\n";
    fs::write(&path, same_line).unwrap();
    let out = apply(
        &dir,
        json!({"edits":[{"path":"lib.rs","target":"work();","replacement":"changed();"}]}),
    )
    .await;
    assert!(
        out.is_error && out.text.contains("matched 2 times"),
        "{}",
        out.text
    );
    for line in ["before();", "work(); work();", "after();"] {
        assert_eq!(out.text.matches(line).count(), 1, "{}", out.text);
    }
    assert_eq!(fs::read(&path).unwrap(), same_line.as_bytes());
}

#[tokio::test]
async fn ambiguous_hunks_offer_continuation_after_six_matches() {
    let dir = TestDir::new("hunk-continuation");
    let path = dir.path().join("lib.rs");
    let mut source = String::from("fn dispatch() {\n");
    for i in 1..=7 {
        source.push_str(&format!("    before{i}();\n    work();\n    after{i}();\n"));
    }
    source.push_str("}\n");
    fs::write(&path, &source).unwrap();
    let out = apply(
        &dir,
        json!({"edits":[{"path":"lib.rs", "target":"work();", "replacement":"changed();"}]}),
    )
    .await;
    assert!(
        out.is_error && out.text.contains("matched 7 times"),
        "{}",
        out.text
    );
    assert!(out.text.contains("more match lines") && !out.text.contains("after7();"));
    let (_, resume) = out.text.split_once("read_slices").expect(&out.text);
    assert!(resume.contains("lib.rs"), "{}", out.text);
    assert_eq!(fs::read(&path).unwrap(), source.as_bytes());
}

#[tokio::test]
async fn ambiguous_hunk_symbol_hints_always_resolve_or_keep_line_advice() {
    let dir = TestDir::new("hunk-symbol-hints");

    // 1. Top-level function colliding with a method name hints `::work` so scoping succeeds.
    let top_collision = dir.path().join("top_collision.rs");
    fs::write(
        &top_collision,
        "fn work() {\n    ping();\n}\nimpl A {\n    fn work() {\n        ping();\n    }\n}\n",
    )
    .unwrap();
    let mut top_args = json!({"dry_run": true, "edits": [{
        "path": "top_collision.rs", "hunks": [{"target": "ping();", "replacement": "pong();"}]
    }]});
    let top_err = apply(&dir, top_args.clone()).await;
    assert!(
        top_err.is_error
            && top_err.text.contains("::work")
            && top_err.text.contains("A::work")
            && top_err.text.contains("Hint: set symbol"),
        "{}",
        top_err.text
    );
    for selector in ["::work", "A::work"] {
        top_args["edits"][0]["hunks"][0]["symbol"] = json!(selector);
        let ok = apply(&dir, top_args.clone()).await;
        assert!(!ok.is_error, "selector {selector} failed: {}", ok.text);
    }

    // 2. Qualified Rust trait impls hint selectors that resolve cleanly.
    let trait_impls = dir.path().join("trait_impls.rs");
    fs::write(
        &trait_impls,
        "impl std::fmt::Display for Foo {\n    fn fmt(&self) {\n        ping();\n    }\n}\nimpl std::fmt::Debug for Foo {\n    fn fmt(&self) {\n        ping();\n    }\n}\n",
    )
    .unwrap();
    let mut trait_args = json!({"dry_run": true, "edits": [{
        "path": "trait_impls.rs", "hunks": [{"target": "ping();", "replacement": "pong();"}]
    }]});
    let trait_err = apply(&dir, trait_args.clone()).await;
    assert!(
        trait_err.is_error
            && trait_err.text.contains("std::fmt::Display for Foo::fmt")
            && trait_err.text.contains("std::fmt::Debug for Foo::fmt")
            && trait_err.text.contains("Hint: set symbol"),
        "{}",
        trait_err.text
    );
    for selector in [
        "std::fmt::Display for Foo::fmt",
        "std::fmt::Debug for Foo::fmt",
    ] {
        trait_args["edits"][0]["hunks"][0]["symbol"] = json!(selector);
        let ok = apply(&dir, trait_args.clone()).await;
        assert!(!ok.is_error, "selector {selector} failed: {}", ok.text);
    }

    // 3. Tuple trait impls that cannot be uniquely disambiguated by `symbol` keep line advice.
    let unresolvable = dir.path().join("tuple_impls.rs");
    fs::write(
        &unresolvable,
        "impl Trait for (A, B) {\n    fn run(&self) {\n        ping();\n    }\n}\nimpl Trait for (C, D) {\n    fn run(&self) {\n        ping();\n    }\n}\n",
    )
    .unwrap();
    let tuple_err = apply(
        &dir,
        json!({"dry_run": true, "edits": [{
            "path": "tuple_impls.rs", "hunks": [{"target": "ping();", "replacement": "pong();"}]
        }]}),
    )
    .await;
    assert!(
        tuple_err.is_error
            && !tuple_err.text.contains("Hint: set symbol")
            && tuple_err.text.contains("Provide start_line/end_line"),
        "{}",
        tuple_err.text
    );

    // 4. Single tuple trait impl with a unique trait base still resolves via `Trait::run`.
    let tuple_unique = dir.path().join("tuple_unique.rs");
    fs::write(
        &tuple_unique,
        "impl SpecialTrait for (A, B) {\n    fn run(&self) {\n        ping();\n    }\n}\nfn run() {\n    ping();\n}\n",
    )
    .unwrap();
    let mut unique_args = json!({"dry_run": true, "edits": [{
        "path": "tuple_unique.rs", "hunks": [{"target": "ping();", "replacement": "pong();"}]
    }]});
    let unique_err = apply(&dir, unique_args.clone()).await;
    assert!(
        unique_err.is_error
            && unique_err.text.contains("SpecialTrait::run")
            && unique_err.text.contains("::run")
            && unique_err.text.contains("Hint: set symbol"),
        "{}",
        unique_err.text
    );
    for selector in ["SpecialTrait::run", "::run"] {
        unique_args["edits"][0]["hunks"][0]["symbol"] = json!(selector);
        let ok = apply(&dir, unique_args.clone()).await;
        assert!(!ok.is_error, "selector {selector} failed: {}", ok.text);
    }

    // 5. Three-level nested callables inside modules + trait impls (both bare and
    // path-qualified) resolve cleanly when fed back as `symbol`.
    let nested_trait = dir.path().join("nested_trait.rs");
    fs::write(
        &nested_trait,
        "mod inner {\n    impl Display for Foo {\n        fn fmt(&self) {\n            ping();\n        }\n    }\n    impl std::fmt::Display for Bar {\n        fn fmt(&self) {\n            ping();\n        }\n    }\n}\n",
    )
    .unwrap();
    let mut nested_args = json!({"dry_run": true, "edits": [{
        "path": "nested_trait.rs", "hunks": [{"target": "ping();", "replacement": "pong();"}]
    }]});
    let nested_err = apply(&dir, nested_args.clone()).await;
    assert!(
        nested_err.is_error
            && nested_err.text.contains("inner::Display for Foo::fmt")
            && nested_err
                .text
                .contains("inner::std::fmt::Display for Bar::fmt")
            && nested_err.text.contains("Hint: set symbol"),
        "{}",
        nested_err.text
    );
    for selector in [
        "inner::Display for Foo::fmt",
        "inner::std::fmt::Display for Bar::fmt",
    ] {
        nested_args["edits"][0]["hunks"][0]["symbol"] = json!(selector);
        let ok = apply(&dir, nested_args.clone()).await;
        assert!(!ok.is_error, "selector {selector} failed: {}", ok.text);
    }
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
    // An unrelated read-only root changes the bound policy, even with identical file bytes.
    let changed_scope = run_apply_edits_with_services(
        request.clone(),
        dir.path(),
        config(),
        Some(Arc::new(TreeSitterAstAnalyzer)),
        EditServices {
            extra_read_only_dirs: &[other.path().to_owned()],
            ..Default::default()
        },
    )
    .await;
    assert!(
        changed_scope.is_error && changed_scope.text.contains("Stale plan_id"),
        "{}",
        changed_scope.text
    );
    assert_eq!(fs::read(&path).unwrap(), b"old\n");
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
async fn cached_plan_revalidates_the_session_boundaries_and_source_before_committing() {
    let dir = TestDir::new("plan-cache");
    let other = TestDir::new("plan-cache-peer");
    let path = dir.path().join("file.js");
    fs::write(&path, "let old = 1;\n").unwrap();
    let edits = json!([{"path":"file.js","target":"old","replacement":"fresh"}]);
    let preview = apply(
        &dir,
        json!({"dry_run":true,"edits":edits,"session_id":"owner"}),
    )
    .await;
    let data = preview.structured_content.unwrap();
    assert_eq!(data["edits_cached"], true, "{}", preview.text);
    assert!(preview.text.contains("keep session_id as sent"));
    assert!(preview.text.contains("[session] is a hash"));
    let commit = json!({"plan_id":data["plan_id"],"session_id":"owner","auto_mark":true,"verify":"node --check file.js"});
    assert!(apply(&other, commit.clone()).await.is_error);
    for (key, value) in [
        ("session_id", json!("peer")),
        ("verify", json!("node --check file.js > output.txt")),
        ("verify_shell", json!("python")),
        ("edits", json!([])),
        ("edits", Value::Null),
        ("strict_rev", json!(true)),
    ] {
        let mut wrong = commit.clone();
        wrong[key] = value;
        let out = apply(&dir, wrong).await;
        assert!(out.is_error, "{key}: {}", out.text);
        assert_eq!(fs::read(&path).unwrap(), b"let old = 1;\n");
    }
    let disabled = run_apply_edits_with_services(
        commit.clone(),
        dir.path(),
        config(),
        None,
        EditServices {
            command_execution_allowed: false,
            ..Default::default()
        },
    )
    .await;
    assert!(disabled.is_error && disabled.text.contains("disabled"));
    let standalone = run_apply_edits_with_services(
        commit.clone(),
        dir.path(),
        default_cfg(),
        None,
        EditServices::default(),
    )
    .await;
    assert!(
        standalone.is_error && standalone.text.contains("Resend"),
        "{}",
        standalone.text
    );
    fs::write(&path, "let old = 2;\n").unwrap();
    assert!(apply(&dir, commit.clone()).await.is_error);
    assert_eq!(fs::read(&path).unwrap(), b"let old = 2;\n");
    fs::write(&path, "let old = 1;\n").unwrap();
    let out = apply(&dir, commit).await;
    assert!(!out.is_error, "{}", out.text);
    assert_eq!(
        out.structured_content.unwrap()["verify"],
        "passed",
        "{}",
        out.text
    );
    assert_eq!(fs::read(&path).unwrap(), b"let fresh = 1;\n");
    assert!(!dir.path().join("output.txt").exists());
}

#[tokio::test]
async fn previewed_verify_and_auto_mark_can_neither_change_nor_be_removed() {
    let dir = TestDir::new("plan-options");
    let preview = apply(
        &dir,
        json!({
            "dry_run":true,"edits":[{"path":"new.txt","create":"created"}],
            "auto_mark":true,"verify":"node --version","session_id":"bound"
        }),
    )
    .await;
    let id = preview.structured_content.unwrap()["plan_id"].clone();
    for options in [
        json!({"auto_mark":true}),
        json!({"verify":"node --version"}),
        json!({"auto_mark":true,"verify":"git --version"}),
        json!({"auto_mark":true,"verify":"node --version","verify_timeout_ms":2000}),
    ] {
        let mut commit = options;
        commit["session_id"] = json!("bound");
        commit["plan_id"] = id.clone();
        let result = apply(&dir, commit).await;
        assert!(
            result.is_error && result.text.contains("plan_id"),
            "{}",
            result.text
        );
        assert!(!dir.path().join("new.txt").exists());
    }
    let result = apply(
        &dir,
        json!({"session_id":"bound","auto_mark":true,"verify":"node --version","plan_id":id}),
    )
    .await;
    assert!(!result.is_error, "{}", result.text);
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
async fn grammar_profile_gates_plain_edits_and_reports_unchecked_writes() {
    let dir = TestDir::new("grammar-profile-edits");
    let full = TreeSitterAstAnalyzer::GRAMMAR_PROFILE == "full";
    for (path, name, source) in [
        ("Main.cs", "c-sharp", "public class Main {}\n"),
        ("api.php", "php", "<?php\nfunction Main() {}\n"),
        ("api.rb", "ruby", "def Main\nend\n"),
    ] {
        let file = dir.path().join(path);
        let note = agyrs_core::lang::grammar_unavailable(name);
        for (mode, dry_run) in [
            ("strict", true),
            ("strict", false),
            ("warn", false),
            ("off", false),
        ] {
            fs::write(&file, source).unwrap();
            let out = apply(
                &dir,
                json!({"syntax_check":mode, "dry_run":dry_run, "edits":[
                    {"path":path, "target":"Main", "replacement":"Updated"}
                ]}),
            )
            .await;
            let rejected = !full && mode == "strict";
            assert_eq!(out.is_error, rejected, "{}", out.text);
            assert_eq!(
                out.text.contains(&note),
                !full && mode != "off",
                "{}",
                out.text
            );
            let status = match mode {
                "off" => "not_run",
                _ if full => "passed",
                "strict" => "failed",
                _ => "warning",
            };
            assert_eq!(
                out.structured_content.unwrap()["syntax"],
                status,
                "{}",
                out.text
            );
            let expected = if dry_run || rejected {
                source.to_owned()
            } else {
                source.replace("Main", "Updated")
            };
            assert_eq!(fs::read_to_string(&file).unwrap(), expected);
        }
    }
}

#[tokio::test]
async fn grammar_profile_preserves_symbol_error_reason_and_revision() {
    let dir = TestDir::new("grammar-profile-symbols");
    let file = dir.path().join("api.rb");
    let source = "def lookup\n  1\nend\n";
    fs::write(&file, source).unwrap();
    let full = TreeSitterAstAnalyzer::GRAMMAR_PROFILE == "full";
    for edit in [
        json!({"path":"api.rb", "symbol":"lookup", "target":"1", "replacement":"2"}),
        json!({"path":"api.rb", "symbol_edits":[{"delete_symbol":"lookup"}]}),
    ] {
        let out = apply(
            &dir,
            json!({"dry_run":true,"syntax_check":"off","edits":[edit]}),
        )
        .await;
        assert_eq!(out.is_error, !full, "{}", out.text);
        if !full {
            assert!(
                out.text
                    .contains(&agyrs_core::lang::grammar_unavailable("ruby")),
                "{}",
                out.text
            );
            assert!(out.text.contains(&content_rev(source)), "{}", out.text);
        }
        assert_eq!(fs::read_to_string(&file).unwrap(), source);
    }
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
async fn stale_config_revision_requires_a_fresh_read_even_without_strict_rev() {
    let dir = TestDir::new("config-edit-rev");
    let path = dir.path().join("config.toml");
    let original = "enabled = true\n";
    fs::write(&path, original).unwrap();
    let out = apply(
        &dir,
        json!({"strict_rev":false,"edits":[{
            "path":"config.toml","config_path":"/enabled","replacement":"false",
            "expected_rev":content_rev("enabled = false\n")
        }]}),
    )
    .await;
    assert!(
        out.is_error && out.text.contains("config_path"),
        "{}",
        out.text
    );
    assert!(out.text.contains(&content_rev(original)), "{}", out.text);
    assert!(!out.text.contains("strict_rev: true"), "{}", out.text);
    assert_eq!(fs::read_to_string(&path).unwrap(), original);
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
async fn config_path_uses_vscode_source_directory_and_strict_replacement_literals() {
    let dir = TestDir::new("config-vscode-cwd");
    let vscode = dir.path().join(".vscode");
    fs::create_dir(&vscode).unwrap();
    let path = vscode.join("settings.json");
    let source = "{\r\n  // keep\r\n  \"a\": 1, \"b\": false,\r\n}\r\n";
    fs::write(&path, source).unwrap();
    let mut request = json!({"edits":[{"path":"settings.json", "hunks":[
        {"config_path":"/a", "replacement":"2"},
        {"config_path":"/b", "replacement":"true"}
    ]}]});
    let out = crate::run_apply_edits(request.clone(), &vscode, default_cfg()).await;
    assert!(!out.is_error, "{}", out.text);
    let expected = source.replace('1', "2").replace("false", "true");
    assert_eq!(fs::read_to_string(&path).unwrap(), expected);

    for literal in ["3 // swallow the next key", "[3,]", "3, 4"] {
        request["edits"][0]["hunks"][0]["replacement"] = json!(literal);
        let out = crate::run_apply_edits(request.clone(), &vscode, default_cfg()).await;
        assert!(
            out.is_error && out.text.contains("one JSON value"),
            "{}",
            out.text
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), expected);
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
