//! End-to-end tests for revision guards and line-anchored unified patches.
use super::{TestDir, default_cfg};
use crate::run_apply_edits;
use agyrs_core::rev::content_rev;
use serde_json::{Value, json};
use std::fs;

async fn apply(dir: &TestDir, entry: Value) -> agyrs_core::ToolOutput {
    run_apply_edits(json!({"edits":[entry]}), dir.path(), default_cfg()).await
}

#[tokio::test]
async fn stale_edits_require_exact_unique_anchors_and_return_latest_context() {
    let dir = TestDir::new("rev");
    let path = dir.path().join("a.txt");
    fs::write(&path, "header\r\nold\r\n").expect("write");
    let out = apply(
        &dir,
        json!({"path":"a.txt","target":"old","replacement":"new","expected_rev":"000000000000"}),
    )
    .await;
    assert!(
        !out.is_error
            && out.text.contains("[rebased: 000000000000 -> ")
            && out.text.contains("[rev:"),
        "{}",
        out.text
    );
    assert_eq!(fs::read(&path).expect("read"), b"header\r\nnew\r\n");
    let current_rev = out
        .text
        .split("[rev:")
        .nth(1)
        .expect("rev")
        .split(']')
        .next()
        .expect("end");
    let miss = apply(
        &dir,
        json!({"path":"a.txt","target":"gone","replacement":"else","expected_rev":"111111111111"}),
    )
    .await;
    assert!(
        miss.is_error
            && miss.text.contains(current_rev)
            && miss.text.contains("header")
            && miss.text.contains("new"),
        "{}",
        miss.text
    );
    for extra in [
        json!({"target":"^new","regex":true}),
        json!({"target":"new   \n"}),
    ] {
        let mut entry = json!({"path":"a.txt","expected_rev":"000000000000","replacement":"bad"});
        entry
            .as_object_mut()
            .expect("map")
            .extend(extra.as_object().expect("map").clone());
        assert!(apply(&dir, entry).await.is_error);
    }
}

#[tokio::test]
async fn count_free_patch_requires_unique_whole_line_anchor() {
    let dir = TestDir::new("count-free-patch");
    let path = dir.path().join("a.txt");
    fs::write(&path, "old\nold\nunique\n").unwrap();
    let ambiguous = apply(
        &dir,
        json!({"path":"a.txt","patch":"@@ @@\n-old\n+changed\n"}),
    )
    .await;
    assert!(ambiguous.text.contains("ambiguous"), "{}", ambiguous.text);
    let out = apply(
        &dir,
        json!({"path":"a.txt","patch":"@@ @@\n old\n-unique\n+changed\n"}),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    assert_eq!(fs::read_to_string(&path).unwrap(), "old\nold\nchanged\n");
    let invalid = apply(
        &dir,
        json!({"path":"a.txt","patch":"@@ -1,8 +1,8 @@\n-old\n+new\n"}),
    )
    .await;
    assert!(invalid.is_error);
}

#[tokio::test]
async fn symbol_scope_uses_the_snapshot_and_keeps_stale_rebases_globally_unique() {
    use crate::run_apply_edits_with_provider;
    use agyrs_outline::TreeSitterAstAnalyzer;
    use std::sync::Arc;
    let dir = TestDir::new("symbol-hunk");
    let path = dir.path().join("lib.rs");
    let source = "struct A; struct B;\nimpl A {\n    fn f() { same(); only_a(); }\n}\nimpl B {\n    fn f() { same(); }\n}\n";
    fs::write(&path, source).unwrap();
    let run = |entry: Value| {
        run_apply_edits_with_provider(
            json!({"edits": [entry]}),
            dir.path(),
            default_cfg(),
            Some(Arc::new(TreeSitterAstAnalyzer)),
        )
    };
    let make = |symbol: &str, target: &str| json!({"path":"lib.rs", "symbol":symbol, "target":target, "replacement":"done()"});
    let ambiguous = run(make("f", "same()")).await;
    assert!(
        ambiguous.is_error
            && ambiguous.text.contains("ambiguous symbol")
            && ambiguous.text.contains("L3")
            && ambiguous.text.contains("L6"),
        "{}",
        ambiguous.text
    );
    for target in ["same()", "only_a()"] {
        let mut entry = make("B::f", target);
        entry["expected_rev"] = "000000000000".into();
        let denied = run(entry).await;
        assert!(denied.is_error, "{}", denied.text);
    }
    let out = run(make("B::f", "same()")).await;
    assert!(!out.is_error, "{}", out.text);
    let after = fs::read_to_string(path).unwrap();
    assert!(after.contains("same(); only_a()"));
    assert!(after.contains("fn f() { done(); }"));
}

#[tokio::test]
async fn rust_symbol_scope_owns_attributes_but_rejects_shared_boundary_lines() {
    use agyrs_outline::TreeSitterAstAnalyzer;
    use std::sync::Arc;
    let dir = TestDir::new("rust-attribute-scope");
    let path = dir.path().join("lib.rs");
    for (source, symbol, target, allowed) in [
        (
            "#[inline]\n// applies to f\n#[allow(dead_code)]\nfn f() { work(); }\nfn g() { work(); }\n",
            "f",
            "work()",
            true,
        ),
        (
            "#[derive(Debug)]\nstruct S { value: usize }",
            "S",
            "Debug",
            true,
        ),
        (
            "struct S;\nimpl S {\n    #[inline]\n    fn f() { work(); }\n}\n",
            "S::f",
            "work()",
            true,
        ),
        (
            "fn g() {} #[inline]\nfn f() { work(); }\n",
            "f",
            "work()",
            false,
        ),
        (
            "#[inline]\nfn f() { work(); } fn g() {}\n",
            "f",
            "work()",
            false,
        ),
    ] {
        fs::write(&path, source).unwrap();
        let out = crate::run_apply_edits_with_provider(
            json!({"edits":[{"path":"lib.rs", "symbol":symbol, "target":target, "replacement":"Changed"}]}),
            dir.path(), default_cfg(), Some(Arc::new(TreeSitterAstAnalyzer))
        ).await;
        assert_eq!(!out.is_error, allowed, "{source}\n{}", out.text);
        let expected = if allowed {
            source.replacen(target, "Changed", 1)
        } else {
            source.to_owned()
        };
        assert_eq!(fs::read_to_string(&path).unwrap(), expected);
    }
}
#[tokio::test]
async fn symbol_scope_rejects_rows_shared_with_other_code() {
    use agyrs_outline::TreeSitterAstAnalyzer;
    use std::sync::Arc;
    let dir = TestDir::new("shared-symbol-lines");
    let path = dir.path().join("main.js");
    let mut cases = vec![
        (
            "function a(){return 1;} function b(){return 2;}\n",
            "return 2",
            json!({}),
        ),
        (
            "function a(){return 1;} other();\n",
            "other();",
            json!({"expected_rev":"000000000000"}),
        ),
        (
            "function a(){\n return 1;\n} other();\n",
            "function a()",
            json!({"end_target":"}"}),
        ),
        (
            "other(); function a(){\n return 1;\n}\n",
            "function a()",
            json!({"insert":"before"}),
        ),
    ];
    for (source, target, extra) in cases.drain(..) {
        fs::write(&path, source).unwrap();
        let mut entry =
            json!({"path":"main.js","symbol":"a","target":target,"replacement":"CHANGED"});
        entry
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let result = crate::run_apply_edits_with_provider(
            json!({"edits":[entry]}),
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
        assert_eq!(fs::read_to_string(&path).unwrap(), source);
    }
}

#[tokio::test]
async fn preview_and_failed_anchor_report_the_guard_for_the_read_snapshot() {
    use agyrs_outline::TreeSitterAstAnalyzer;
    use std::sync::Arc;
    let dir = TestDir::new("preview-retry-rev");
    let path = dir.path().join("lib.rs");
    let source = "pub fn original() {}\n";
    fs::write(&path, source).unwrap();
    let rev = content_rev(source);
    let result = crate::run_apply_edits_with_provider(
        json!({"dry_run":true,"edits":[{"path":"lib.rs","target":"original","replacement":"changed"}]}),
        dir.path(), default_cfg(), Some(Arc::new(TreeSitterAstAnalyzer)),
    ).await;
    assert!(
        !result.is_error && result.text.contains("[api-impact:") && result.text.contains(&rev),
        "{}",
        result.text
    );
    assert_eq!(result.structured_content.unwrap()["effects"], "none");
    let failed = apply(
        &dir,
        json!({"path":"lib.rs","target":"origina","replacement":"changed","end_target":"absent"}),
    )
    .await;
    assert!(failed.is_error && failed.text.contains(&rev));
    let preview_delete = run_apply_edits(
        json!({"dry_run":true, "edits":[{"path":"lib.rs","delete":true}]}),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        preview_delete.text.contains(&format!("[rev:{rev}]")),
        "{}",
        preview_delete.text
    );
    assert_eq!(fs::read_to_string(path).unwrap(), source);
}

#[tokio::test]
async fn partial_receipt_identifies_committed_and_failed_requests() {
    let dir = TestDir::new("partial-receipt");
    fs::write(dir.path().join("good"), "old").unwrap();
    fs::write(dir.path().join("bad"), "unchanged").unwrap();
    let result = run_apply_edits(
        json!({"best_effort": true, "verify": "echo skipped", "edits":[
        {"path":"bad","target":"missing","replacement":"nope"},
        {"path":"good","target":"old","replacement":"new"}]}),
        dir.path(),
        default_cfg(),
    )
    .await;
    let data = result.structured_content.unwrap();
    assert_eq!(data["effects"], "partial");
    assert_eq!(data["verify_status"], "skipped");
    assert_eq!(data["applied_paths"], json!(["good"]));
    assert_eq!(data["failed_paths"], json!(["bad"]));
    assert_eq!(data["failed_edit_indices"], json!([0]));
    assert_eq!(data["applied_edit_indices"], json!([1]));

    let shared = dir.path().join("shared");
    fs::write(&shared, "original").unwrap();
    let result = run_apply_edits(
        json!({"best_effort": true, "edits":[
        {"path":"shared","delete":true},
        {"path":"shared","create":"replacement","expected_rev":"111111111111"}]}),
        dir.path(),
        default_cfg(),
    )
    .await;
    let data = result.structured_content.unwrap();
    assert_eq!(data["effects"], "partial");
    assert_eq!(data["failed_paths"], json!(["shared"]));
    assert_eq!(data["failed_edit_indices"], json!([1]));
    assert_eq!(data["applied_edit_indices"], json!([0]));
    assert!(!shared.exists());
}

#[tokio::test]
async fn stale_line_hints_never_identify_a_repeated_target() {
    let dir = TestDir::new("stale-bounds");
    let path = dir.path().join("a.txt");
    fs::write(&path, "old\nold\n").expect("write");
    let edit = json!({"path":"a.txt","start_line":1,"end_line":1,"target":"old","replacement":"changed","expected_rev":"000000000000"});
    assert!(apply(&dir, edit.clone()).await.is_error);
    assert_eq!(fs::read_to_string(&path).expect("read"), "old\nold\n");
    fs::write(&path, "inserted\nold\n").expect("write");
    assert!(!apply(&dir, edit).await.is_error);
    assert_eq!(
        fs::read_to_string(&path).expect("read"),
        "inserted\nchanged\n"
    );
}

#[tokio::test]
async fn stale_patch_requires_unique_context_across_section_moves() {
    let dir = TestDir::new("stale-patch-sections");
    let path = dir.path().join("a.ini");
    let rev = content_rev("[primary]\ntimeout=30\n");
    for gap in [0, 1, 29, 30, 31, 64] {
        for primary_first in [false, true] {
            let sections = if primary_first {
                ["primary", "secondary"]
            } else {
                ["secondary", "primary"]
            };
            let before = format!(
                "[{}]\r\ntimeout=30\r\n{}[{}]\ntimeout=30\n",
                sections[0],
                "# inserted\n".repeat(gap),
                sections[1]
            );
            fs::write(&path, before.as_bytes()).unwrap();
            let edit = json!({
                "path": "a.ini", "expected_rev": rev,
                "patch": "@@ -2 +2 @@\n-timeout=30\n+timeout=60\n",
            });
            let out = apply(&dir, edit).await;
            assert!(
                out.is_error && out.text.contains("ambiguous"),
                "gap={gap}, {sections:?}: {}",
                out.text
            );
            assert_eq!(fs::read(&path).unwrap(), before.as_bytes());

            let edit = json!({
                "path": "a.ini", "expected_rev": rev,
                "patch": "@@ -1,2 +1,2 @@\n [primary]\n-timeout=30\n+timeout=60\n",
            });
            let out = apply(&dir, edit).await;
            assert!(
                !out.is_error && out.text.contains("rebased"),
                "{}",
                out.text
            );
            let eol = if primary_first { "\r\n" } else { "\n" };
            let expected = before.replace(
                &format!("[primary]{eol}timeout=30"),
                &format!("[primary]{eol}timeout=60"),
            );
            assert_eq!(fs::read(&path).unwrap(), expected.as_bytes());
        }
    }
}

#[tokio::test]
async fn unified_patches_are_line_anchored_and_never_fuzzy() {
    let dir = TestDir::new("patch");
    let path = dir.path().join("a.txt");
    fs::write(&path, b"prefixtail\r\ntail\r\nlast").expect("write");
    let patch = "--- a/a.txt\n+++ b/a.txt\n@@ -50 +50 @@\n-tail\n+changed\n@@ -70 +70 @@\n-last\n\\ No newline at end of file\n+done\n";
    let out = apply(&dir, json!({"path":"a.txt","patch":patch})).await;
    assert!(!out.is_error, "{}", out.text);
    assert_eq!(
        fs::read(&path).expect("read"),
        b"prefixtail\r\nchanged\r\ndone\r\n"
    );
    for bad in [
        "@@ -1 +1 @@\n-tail\n+oops\n",
        "@@ -1 +1 @@\n-changed   \n+oops\n",
        "@@ -0,0 +1 @@\n+oops\n",
        "@@ -1,2 +1 @@\n-changed\n+oops\n",
        "@@ -1 +1 @@\n-changed\n+oops\n--- a/z\n+++ b/z\n@@ -1 +1 @@\n-z\n+w\n",
    ] {
        assert!(
            apply(&dir, json!({"path":"a.txt","patch":bad}))
                .await
                .is_error,
            "{bad}"
        );
    }
}

#[tokio::test]
async fn patch_uses_line_hint_only_for_ambiguity_and_preserves_unedited_eols() {
    let dir = TestDir::new("patch-hints");
    let path = dir.path().join("a.txt");
    fs::write(&path, format!("copy\n{}copy\n", "space\n".repeat(61))).expect("write");
    let out = apply(
        &dir,
        json!({"path":"a.txt","patch":"@@ -64 +64 @@\n-copy\n+right\n"}),
    )
    .await;
    assert!(
        !out.is_error
            && fs::read_to_string(&path)
                .expect("read")
                .ends_with("right\n"),
        "{}",
        out.text
    );
    fs::write(&path, b"keep\r\nalso\nold\r\nend\n").expect("write");
    let out = apply(
        &dir,
        json!({"path":"a.txt","patch":"@@ -1,4 +1,4 @@\n keep\n also\n-old\n+new\n end\n"}),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    assert_eq!(
        fs::read(&path).expect("read"),
        b"keep\r\nalso\nnew\r\nend\n"
    );

    fs::write(&path, "same\nsame\n").expect("write");
    let out = apply(
        &dir,
        json!({"path":"a.txt","patch":"@@ -1 +1 @@\n-same\n+wrong\n"}),
    )
    .await;
    assert!(
        out.is_error && out.text.contains("ambiguous"),
        "{}",
        out.text
    );
}

#[tokio::test]
async fn stale_whole_file_operations_fail_closed_and_bom_revision_round_trips() {
    let dir = TestDir::new("rev-file-ops");
    let path = dir.path().join("a.txt");
    fs::write(&path, b"\xef\xbb\xbfhi\r\n").expect("write");
    for entry in [
        json!({"path":"a.txt","rename_to":"b.txt","expected_rev":"000000000000"}),
        json!({"path":"a.txt","delete":true,"expected_rev":"000000000000"}),
        json!({"path":"a.txt","create":"oops","overwrite":true,"expected_rev":"000000000000"}),
    ] {
        assert!(apply(&dir, entry).await.is_error);
        assert_eq!(fs::read(&path).expect("read"), b"\xef\xbb\xbfhi\r\n");
    }
    let out = apply(&dir,json!({"path":"a.txt","target":"hi","replacement":"hey","expected_rev":agyrs_core::rev::content_rev("hi\n")})).await;
    assert!(
        !out.is_error
            && !out.text.contains("rebased:")
            && out
                .text
                .contains(&format!("[rev:{}]", agyrs_core::rev::content_rev("hey\n"))),
        "{}",
        out.text
    );
    assert_eq!(fs::read(&path).expect("read"), b"\xef\xbb\xbfhey\r\n");
}

#[tokio::test]
async fn stale_replace_all_requires_fresh_revision_even_for_one_hit() {
    let dir = TestDir::new("stale-replace-all");
    let path = dir.path().join("a.txt");
    for original in ["old", "old old"] {
        fs::write(&path, original).expect("write");
        let mut entry = json!({"path":"a.txt","target":"old","replacement":"new","replace_all":true,"expected_rev":"000000000000"});
        let latest = agyrs_core::rev::content_rev(original);
        let failure = apply(&dir, entry.clone()).await;
        assert!(
            failure.is_error
                && failure.text.contains("replace_all")
                && failure.text.contains(&latest),
            "{}",
            failure.text
        );
        assert_eq!(fs::read_to_string(&path).expect("read"), original);
        entry["expected_rev"] = json!(latest);
        assert!(!apply(&dir, entry).await.is_error);
        assert_eq!(
            fs::read_to_string(&path).expect("read"),
            original.replace("old", "new")
        );
    }
}

#[tokio::test]
async fn patch_reports_unprefixed_blank_context_line_and_tolerates_empty_hunks_array() {
    let dir = TestDir::new("patch-blank-and-empty-hunks");
    let path = dir.path().join("a.txt");
    fs::write(&path, "old\n\nend\n").expect("write");

    // 1. Unprefixed empty line inside a counted hunk is tolerated as an empty context line.
    let unprefixed = apply(
        &dir,
        json!({"path": "a.txt", "patch": "@@ -1,3 +1,3 @@\n-old\n+new\n\n end\n"}),
    )
    .await;
    assert!(
        !unprefixed.is_error,
        "unprefixed blank context line in counted hunk should succeed: {}",
        unprefixed.text
    );
    assert_eq!(fs::read_to_string(&path).expect("updated"), "new\n\nend\n");

    // 1b. Line-count and context mismatch guards remain strictly enforced.
    let bad_count = apply(
        &dir,
        json!({"path": "a.txt", "patch": "@@ -1,4 +1,4 @@\n-new\n+again\n\n end\n"}),
    )
    .await;
    assert!(
        bad_count.is_error && bad_count.text.contains("[effects: none]"),
        "short hunk must still fail: {}",
        bad_count.text
    );

    // Reset and verify properly prefixed blank context line succeeds alongside default empty `"hunks": []`.
    fs::write(&path, "old\n\nend\n").expect("reset");
    let ok = apply(
        &dir,
        json!({
            "path": "a.txt",
            "patch": "@@ -1,3 +1,3 @@\n-old\n+new\n \n end\n",
            "hunks": []
        }),
    )
    .await;
    assert!(
        !ok.is_error,
        "patch with empty hunks should succeed: {}",
        ok.text
    );
    assert_eq!(fs::read_to_string(&path).expect("updated"), "new\n\nend\n");

    // 3. Non-empty `hunks` array and non-array corrupted `hunks` remain rejected with `patch`.
    let non_empty = apply(
        &dir,
        json!({
            "path": "a.txt",
            "patch": "@@ -1 +1 @@\n-new\n+again\n",
            "hunks": [{"target": "new", "replacement": "other"}]
        }),
    )
    .await;
    assert!(
        non_empty.is_error && non_empty.text.contains("'patch' is exclusive"),
        "expected exclusivity error: {}",
        non_empty.text
    );

    let corrupted = apply(
        &dir,
        json!({
            "path": "a.txt",
            "patch": "@@ -1 +1 @@\n-new\n+again\n",
            "hunks": true
        }),
    )
    .await;
    assert!(
        corrupted.is_error
            && corrupted
                .text
                .contains("nested argument serialization corruption"),
        "expected corruption error: {}",
        corrupted.text
    );
    assert_eq!(
        fs::read_to_string(&path).expect("still new"),
        "new\n\nend\n"
    );
}

#[tokio::test]
async fn patch_tolerates_git_diff_extended_headers() {
    let dir = TestDir::new("patch-git-ext-headers");
    let path = dir.path().join("mod.rs");
    fs::write(&path, "pub fn old_name() -> i32 {\n    1\n}\n").expect("seed mod.rs");

    let patch = concat!(
        "diff --git a/mod.rs b/mod.rs\n",
        "old mode 100644\n",
        "new mode 100755\n",
        "similarity index 90%\n",
        "rename from old_mod.rs\n",
        "rename to mod.rs\n",
        "index 1111111..2222222 100755\n",
        "--- a/mod.rs\n",
        "+++ b/mod.rs\n",
        "@@ -1,3 +1,3 @@\n",
        " pub fn old_name() -> i32 {\n",
        "-    1\n",
        "+    2\n",
        " }\n",
    );
    let out = apply(&dir, json!({"path": "mod.rs", "patch": patch})).await;
    assert!(
        !out.is_error,
        "git extended headers must be tolerated: {}",
        out.text
    );
    assert_eq!(
        fs::read_to_string(&path).expect("patched"),
        "pub fn old_name() -> i32 {\n    2\n}\n"
    );
}

#[tokio::test]
async fn stale_expected_rev_rebase_failure_preserves_whitespace_and_inline_diff_hints() {
    let dir = TestDir::new("stale-rev-rich-hints");
    let path = dir.path().join("app.rs");
    fs::write(&path, "fn main() {\n    let count = 1;\n}\n").expect("seed app.rs");
    let old_rev = content_rev("fn main() {\n    let count = 1;\n}\n");

    // External update changes indentation to a tab and updates value to 2.
    fs::write(&path, "fn main() {\n\tlet count = 2;\n}\n").expect("external update");
    let new_rev = content_rev("fn main() {\n\tlet count = 2;\n}\n");

    // 1. Whitespace-only mismatch on stale rebase preserves `Whitespace mismatch` hint.
    let ws_fail = apply(
        &dir,
        json!({
            "path": "app.rs",
            "expected_rev": old_rev,
            "target": "    let count = 2;",
            "replacement": "    let count = 3;"
        }),
    )
    .await;
    assert!(ws_fail.is_error);
    assert!(
        ws_fail.text.contains(&format!("[rev:{new_rev}]"))
            && ws_fail.text.contains("Whitespace mismatch")
            && ws_fail.text.contains("Current lines"),
        "expected whitespace mismatch hint on stale rebase: {}",
        ws_fail.text
    );

    // 2. Character-level token mismatch on stale rebase preserves inline `Diff L...` hint.
    let diff_fail = apply(
        &dir,
        json!({
            "path": "app.rs",
            "expected_rev": old_rev,
            "target": "\tlet count = 1;",
            "replacement": "\tlet count = 9;"
        }),
    )
    .await;
    assert!(diff_fail.is_error);
    assert!(
        diff_fail.text.contains(&format!("[rev:{new_rev}]"))
            && diff_fail.text.contains("Diff L2:")
            && diff_fail.text.contains("Current lines"),
        "expected char-level Diff hint on stale rebase: {}",
        diff_fail.text
    );
}

#[tokio::test]
async fn whole_file_expected_rev_mismatch_strips_cr_on_crlf_files() {
    let dir = TestDir::new("whole-file-rev-crlf");
    let path = dir.path().join("win.txt");
    fs::write(&path, "alpha\r\nbeta\r\ngamma\r\n").expect("seed win.txt");

    let out = apply(
        &dir,
        json!({
            "path": "win.txt",
            "delete": true,
            "expected_rev": "000000000000"
        }),
    )
    .await;
    assert!(out.is_error);
    assert!(
        out.text.contains("'expected_rev' mismatch") && out.text.contains("Current lines"),
        "unexpected whole-file rev error: {}",
        out.text
    );
    assert!(
        !out.text.contains('\r'),
        "whole-file expected_rev mismatch excerpt must not leak bare CR: {:?}",
        out.text
    );
}

#[tokio::test]
async fn patch_tolerates_blank_lines_outside_hunk_bodies_and_keeps_strict_guards() {
    let dir = TestDir::new("patch-outside-blanks");
    let path = dir.path().join("a.txt");
    fs::write(&path, "alpha\nkeep1\nkeep2\nbeta\n").expect("seed a.txt");

    // Leading blanks, blank between extended headers and `---`, blank after `+++`,
    // blank between hunks, and trailing blanks are all outside hunk bodies and tolerated.
    let patch = concat!(
        "\n\n",
        "diff --git a/a.txt b/a.txt\n",
        "index 1111111..2222222 100644\n",
        "\n",
        "--- a/a.txt\n",
        "+++ b/a.txt\n",
        "\n",
        "@@ -1,2 +1,2 @@\n",
        "-alpha\n",
        "+ALPHA\n",
        " keep1\n",
        "\n\n",
        "@@ -3,2 +3,2 @@\n",
        " keep2\n",
        "-beta\n",
        "+BETA\n",
        "\n\n",
    );
    let ok = apply(&dir, json!({"path": "a.txt", "patch": patch})).await;
    assert!(
        !ok.is_error,
        "blank lines outside hunk bodies must be tolerated: {}",
        ok.text
    );
    assert_eq!(
        fs::read_to_string(&path).expect("patched a.txt"),
        "ALPHA\nkeep1\nkeep2\nBETA\n"
    );

    // Blank line separating multiple file diffs must still fail with MULTI_FILE.
    let multi = apply(
        &dir,
        json!({
            "path": "a.txt",
            "patch": "@@ -1 +1 @@\n-ALPHA\n+alpha\n\n--- a/b.txt\n+++ b/b.txt\n@@ -1 +1 @@\n-x\n+y\n"
        }),
    )
    .await;
    assert!(
        multi.is_error
            && multi.text.contains("multiple file sections")
            && multi.text.contains("[effects: none]"),
        "blank-separated multi-file diff must fail: {}",
        multi.text
    );

    // A single-space `" "` context line overflowing the declared hunk count must NOT be skipped.
    let overflow_space = apply(
        &dir,
        json!({
            "path": "a.txt",
            "patch": "@@ -1,1 +1,1 @@\n-ALPHA\n+alpha\n \n"
        }),
    )
    .await;
    assert!(
        overflow_space.is_error && overflow_space.text.contains("[effects: none]"),
        "trailing single-space context line past hunk count must fail: {}",
        overflow_space.text
    );

    // Blank-only patch still fails with empty-hunk error.
    let blanks_only = apply(&dir, json!({"path": "a.txt", "patch": "\n\n\n"})).await;
    assert!(
        blanks_only.is_error
            && blanks_only
                .text
                .contains("patch requires at least one unified diff hunk"),
        "blank-only patch must fail: {}",
        blanks_only.text
    );
    assert_eq!(
        fs::read_to_string(&path).expect("a.txt unchanged after failures"),
        "ALPHA\nkeep1\nkeep2\nBETA\n"
    );
}

#[tokio::test]
async fn strict_rev_rejects_stale_unique_edit_while_default_rebases() {
    let dir = TestDir::new("strict-rev");
    let path = dir.path().join("a.txt");
    fs::write(&path, "header\nold\n").expect("seed");
    let stale_rev = "000000000000";

    // strict_rev: true refuses auto-rebase even when the hunk target is unique.
    let strict_err = run_apply_edits(
        json!({
            "strict_rev": true,
            "edits": [{
                "path": "a.txt",
                "expected_rev": stale_rev,
                "target": "old",
                "replacement": "new"
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        strict_err.is_error
            && strict_err.text.contains("[effects: none]")
            && strict_err.text.contains("strict_rev: true")
            && strict_err.text.contains(&content_rev("header\nold\n")),
        "expected strict_rev mismatch: {}",
        strict_err.text
    );
    assert_eq!(
        fs::read_to_string(&path).expect("unchanged"),
        "header\nold\n"
    );

    // Default (strict_rev omitted / false) rebases unique anchor onto current content.
    let rebased = run_apply_edits(
        json!({
            "edits": [{
                "path": "a.txt",
                "expected_rev": stale_rev,
                "target": "old",
                "replacement": "new"
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        !rebased.is_error && rebased.text.contains("[rebased: 000000000000 -> "),
        "default should rebase: {}",
        rebased.text
    );
    assert_eq!(fs::read_to_string(&path).expect("rebased"), "header\nnew\n");

    // strict_rev: true with the fresh rev succeeds.
    let fresh_ok = run_apply_edits(
        json!({
            "strict_rev": true,
            "edits": [{
                "path": "a.txt",
                "expected_rev": content_rev("header\nnew\n"),
                "target": "new",
                "replacement": "final"
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        !fresh_ok.is_error,
        "fresh strict_rev should pass: {}",
        fresh_ok.text
    );
    assert_eq!(fs::read_to_string(&path).expect("final"), "header\nfinal\n");
}

#[tokio::test]
async fn strict_rev_mismatch_centers_snippet_around_target_or_line_hint() {
    let dir = TestDir::new("strict-rev-center");
    let path = dir.path().join("big.txt");
    let content: String = (1..=40).map(|i| format!("line_{i}\n")).collect();
    fs::write(&path, &content).expect("seed big.txt");

    // 1. Literal target on line 30 centers the snippet around line 30 rather than line 1.
    let literal_err = run_apply_edits(
        json!({
            "strict_rev": true,
            "edits": [{
                "path": "big.txt",
                "expected_rev": "000000000000",
                "target": "line_30",
                "replacement": "line_30_updated"
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        literal_err.is_error
            && literal_err.text.contains("strict_rev: true")
            && literal_err.text.contains("line_30")
            && !literal_err.text.contains("line_1"),
        "expected literal strict_rev snippet centered near line 30, got: {}",
        literal_err.text
    );

    // 2. Regex target with start_line: 30 still centers the snippet around line 30.
    let regex_err = run_apply_edits(
        json!({
            "strict_rev": true,
            "edits": [{
                "path": "big.txt",
                "expected_rev": "000000000000",
                "target": "line_3\\d",
                "replacement": "line_3x",
                "regex": true,
                "start_line": 30
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        regex_err.is_error
            && regex_err.text.contains("strict_rev: true")
            && regex_err.text.contains("line_30")
            && !regex_err.text.contains("line_1"),
        "expected regex strict_rev snippet centered near line 30, got: {}",
        regex_err.text
    );
    assert_eq!(fs::read_to_string(&path).expect("unchanged"), content);

    // 3. Repeated target with start_line hint centers near the hinted occurrence rather than the first.
    let dup_content = format!(
        "fn first() {{\n    let dup = 1;\n}}\n{}\nfn second() {{\n    let dup = 1;\n}}\n",
        (1..=30)
            .map(|i| format!("// pad_{i}\n"))
            .collect::<String>()
    );
    fs::write(&path, &dup_content).expect("seed dup big.txt");
    let dup_err = run_apply_edits(
        json!({
            "strict_rev": true,
            "edits": [{
                "path": "big.txt",
                "expected_rev": "000000000000",
                "target": "    let dup = 1;",
                "replacement": "    let dup = 2;",
                "start_line": 36
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        dup_err.is_error
            && dup_err.text.contains("fn second()")
            && !dup_err.text.contains("fn first()"),
        "expected repeated-target strict_rev snippet centered near start_line 36, got: {}",
        dup_err.text
    );
}

#[tokio::test]
async fn patch_mismatch_without_expected_rev_emits_exact_diagnostics_and_context() {
    let dir = TestDir::new("patch-exact-diagnostics");
    let path = dir.path().join("app.rs");
    let orig = "fn main() {\n\tlet count = 2;\n}\n";
    fs::write(&path, orig).expect("seed app.rs");

    // 1. Whitespace mismatch emits `Whitespace mismatch` + `Current lines` without `ignore_indentation: true`.
    let ws_patch = "@@ -1,3 +1,3 @@\n fn main() {\n-    let count = 2;\n+    let count = 3;\n }\n";
    let ws_err = apply(&dir, json!({"path": "app.rs", "patch": ws_patch})).await;
    assert!(
        ws_err.is_error
            && ws_err.text.contains("Whitespace mismatch")
            && ws_err.text.contains("Current lines")
            && !ws_err.text.contains("ignore_indentation: true"),
        "expected patch whitespace mismatch diagnostic without ignore_indentation hint, got: {}",
        ws_err.text
    );

    // 2. Character-level diff emits `Diff L...` + `Current lines`.
    let diff_patch = "@@ -1,3 +1,3 @@\n fn main() {\n-\tlet count = 1;\n+\tlet count = 9;\n }\n";
    let diff_err = apply(&dir, json!({"path": "app.rs", "patch": diff_patch})).await;
    assert!(
        diff_err.is_error
            && diff_err.text.contains("Diff L2:")
            && diff_err.text.contains("Current lines")
            && !diff_err.text.contains("ignore_indentation: true"),
        "expected patch char-level Diff diagnostic, got: {}",
        diff_err.text
    );
    assert_eq!(fs::read_to_string(&path).expect("unchanged"), orig);
}

#[tokio::test]
async fn stale_expected_rev_rejects_ignore_indentation_without_modifying_disk() {
    let dir = TestDir::new("stale-ignore-indent");
    let path = dir.path().join("app.rs");
    let old_content = "fn main() {\n    let count = 1;\n}\n";
    let old_rev = content_rev(old_content);
    let new_content = "fn main() {\n\tlet count = 2;\n}\n";
    fs::write(&path, new_content).expect("seed updated app.rs");
    let new_rev = content_rev(new_content);

    let err = apply(
        &dir,
        json!({
            "path": "app.rs",
            "expected_rev": old_rev,
            "target": "    let count = 2;",
            "replacement": "    let count = 3;",
            "ignore_indentation": true
        }),
    )
    .await;
    assert!(
        err.is_error
            && err.text.contains("ignore_indentation")
            && err.text.contains(&format!("[rev:{new_rev}]"))
            && err.text.contains("Current lines")
            && !err.text.contains("retry with ignore_indentation: true"),
        "expected stale expected_rev + ignore_indentation rejection, got: {}",
        err.text
    );
    assert_eq!(fs::read_to_string(&path).expect("unchanged"), new_content);
}

#[tokio::test]
async fn symbol_scope_outside_match_diagnostics_omit_start_end_line_advice() {
    use agyrs_outline::TreeSitterAstAnalyzer;
    use std::sync::Arc;

    let dir = TestDir::new("symbol-outside-match-hint");
    let path = dir.path().join("lib.rs");
    let source = "fn alpha() {\n    keep();\n}\n\nfn beta() {\n    only_beta();\n    other();\n}\n";
    fs::write(&path, source).expect("seed lib.rs");
    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);

    // 1. Literal miss inside symbol 'alpha' that exists in 'beta' suggests adjusting/omitting 'symbol', never start_line/end_line.
    let literal_sym_miss = crate::run_apply_edits_with_provider(
        json!({
            "edits": [{
                "path": "lib.rs",
                "symbol": "alpha",
                "target": "only_beta();",
                "replacement": "changed();"
            }]
        }),
        dir.path(),
        default_cfg(),
        Some(Arc::clone(&analyzer)),
    )
    .await;
    assert!(literal_sym_miss.is_error);
    assert!(
        literal_sym_miss
            .text
            .contains("Exact match found outside symbol 'alpha' at L6 — adjust or omit 'symbol'.")
            && !literal_sym_miss.text.contains("start_line/end_line"),
        "symbol outside-match hint must not suggest start_line/end_line:\n{}",
        literal_sym_miss.text
    );

    // 2. Regex miss inside symbol 'alpha' that matches in 'beta' also avoids start_line/end_line.
    let regex_sym_miss = crate::run_apply_edits_with_provider(
        json!({
            "edits": [{
                "path": "lib.rs",
                "symbol": "alpha",
                "target": r"only_beta\(\);",
                "replacement": "changed();",
                "regex": true
            }]
        }),
        dir.path(),
        default_cfg(),
        Some(Arc::clone(&analyzer)),
    )
    .await;
    assert!(regex_sym_miss.is_error);
    assert!(
        regex_sym_miss
            .text
            .contains("regex matched outside symbol 'alpha' at L6 — adjust or omit 'symbol'.")
            && !regex_sym_miss.text.contains("start_line/end_line"),
        "symbol regex outside-match hint must not suggest start_line/end_line:\n{}",
        regex_sym_miss.text
    );

    // 3. Anchored-range miss inside symbol 'alpha' that exists in 'beta' also avoids start_line/end_line.
    let anchored_sym_miss = crate::run_apply_edits_with_provider(
        json!({
            "edits": [{
                "path": "lib.rs",
                "symbol": "alpha",
                "target": "    only_beta();",
                "end_target": "    other();",
                "replacement": "    changed();"
            }]
        }),
        dir.path(),
        default_cfg(),
        Some(Arc::clone(&analyzer)),
    )
    .await;
    assert!(anchored_sym_miss.is_error);
    assert!(
        anchored_sym_miss
            .text
            .contains("start target found outside symbol 'alpha' at L6 — adjust or omit 'symbol'.")
            && !anchored_sym_miss.text.contains("start_line/end_line"),
        "symbol anchored outside-match hint must not suggest start_line/end_line:\n{}",
        anchored_sym_miss.text
    );

    // 4. A strict manual range retains the original start_line/end_line guidance.
    let manual_range_miss = crate::run_apply_edits_with_provider(
        json!({
            "strict_rev": true,
            "edits": [{
                "path": "lib.rs",
                "start_line": 1,
                "end_line": 3,
                "target": "only_beta();",
                "replacement": "changed();"
            }]
        }),
        dir.path(),
        default_cfg(),
        Some(analyzer),
    )
    .await;
    assert!(manual_range_miss.is_error);
    assert!(
        manual_range_miss.text.contains(
            "Exact match found outside range at L6 — adjust start_line/end_line or omit them."
        ),
        "manual range hint must remain unchanged:\n{}",
        manual_range_miss.text
    );
    assert_eq!(fs::read_to_string(&path).expect("unchanged"), source);
}
