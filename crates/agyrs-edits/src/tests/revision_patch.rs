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
    let state = out.structured_content.expect("state");
    assert_eq!(state["write"], "applied");
    assert_eq!(state["revisions"]["a.txt"], current_rev);
    assert_eq!(current_rev, content_rev("header\nnew\n"));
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
    assert_eq!(data["write"], "partial");
    assert_eq!(data["verify"], "skipped");
    assert_eq!(data["revisions"], json!({"good":content_rev("new")}));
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
    assert!(data.get("revisions").is_none());
    assert!(result.text.contains("edits[1] shared:"), "{}", result.text);
    assert!(!shared.exists());

    let result = run_apply_edits(
        json!({"best_effort": true, "edits":[
            {"path":"shared","delete":true},
            {"path":"shared","create":"replacement"}]}),
        dir.path(),
        default_cfg(),
    )
    .await;
    let data = result.structured_content.unwrap();
    assert_eq!(data["failed_edit_indices"], json!([0]));
    assert_eq!(data["applied_edit_indices"], json!([1]));
    assert!(result.text.contains("edits[0] shared:"), "{}", result.text);
    assert!(!result.text.contains("edits[1] shared:"), "{}", result.text);
    assert_eq!(fs::read_to_string(shared).unwrap(), "replacement");
}

#[tokio::test]
async fn best_effort_reports_occupied_rename_destination() {
    let dir = TestDir::new("occupied-rename");
    fs::write(dir.path().join("src"), "old").unwrap();
    fs::write(dir.path().join("dest"), "manual").unwrap();
    for partial in [false, true] {
        let mut edits = vec![json!({"path":"src", "rename_to":"dest"})];
        if partial {
            edits.push(json!({"path":"ok", "create":"ok"}));
        }
        let result = run_apply_edits(
            json!({"best_effort":true, "edits":edits}),
            dir.path(),
            default_cfg(),
        )
        .await;
        assert!(
            result.is_error && result.text.contains("already exists"),
            "{}",
            result.text
        );
        assert_eq!(fs::read_to_string(dir.path().join("src")).unwrap(), "old");
        assert_eq!(
            fs::read_to_string(dir.path().join("dest")).unwrap(),
            "manual"
        );
        assert_eq!(dir.path().join("ok").exists(), partial);
        let data = result.structured_content.unwrap();
        assert_eq!(data["failed_edit_indices"], json!([0]));
        assert_eq!(data["failed_paths"], json!(["dest"]), "{}", result.text);
        assert!(result.text.contains("edits[0] dest:"), "{}", result.text);
    }
}

#[tokio::test]
async fn best_effort_keeps_original_indices_file_names_and_reasons_at_one_kib() {
    let dir = TestDir::new("compact-partial");
    let prefix = "nested-with-a-long-prefix/".repeat(3);
    fs::create_dir_all(dir.path().join(&prefix)).unwrap();
    let mut edits = Vec::new();
    for i in 0..18 {
        let path = format!("{prefix}file-{i:02}.txt");
        fs::write(dir.path().join(&path), "old").unwrap();
        edits.push(json!({"path":path,"target":"missing","replacement":"new"}));
    }
    for partial in [false, true] {
        if partial {
            edits.insert(4, json!({"path":"good.txt","create":"ok"}));
        }
        let result = run_apply_edits(
            json!({"best_effort":true,"edits":edits}),
            dir.path(),
            agyrs_core::ToolRuntimeConfig::with_inline_max_bytes(1024),
        )
        .await;
        assert!(
            result.is_error && result.text.len() <= 1024,
            "{}",
            result.text
        );
        let mut failed_indices = Vec::new();
        for i in 0..18 {
            let index = i + usize::from(partial && i >= 4);
            failed_indices.push(index);
            let label = format!("edits[{index}] file-{i:02}.txt");
            assert!(
                result
                    .text
                    .lines()
                    .any(|line| line.contains(&label) && line.contains("not found")),
                "missing {label}: {}",
                result.text
            );
        }
        let data = result.structured_content.unwrap();
        assert_eq!(data["failed_edit_indices"], json!(failed_indices));
        if partial {
            assert_eq!(fs::read(dir.path().join("good.txt")).unwrap(), b"ok");
            assert_eq!(data["applied_edit_indices"], json!([4]));
        } else {
            assert_eq!(data["applied_edit_indices"], json!([]));
            assert_eq!(data["effects"], "none");
        }
    }
}

#[tokio::test]
async fn best_effort_preserves_distinct_indices_for_dual_same_path_and_merged_failures() {
    let dir = TestDir::new("dual-and-merged-failures");
    fs::write(dir.path().join("shared.txt"), "existing").unwrap();
    fs::write(dir.path().join("multi.txt"), "line1\nline2\n").unwrap();

    // Same path delete + create both fail: edits[0] fails expected_rev, edits[1] fails already exists.
    let dual = run_apply_edits(
        json!({"best_effort": true, "edits": [
            {"path": "shared.txt", "delete": true, "expected_rev": "000000000000"},
            {"path": "shared.txt", "create": "replacement"},
            {"path": "good.txt", "create": "ok"}
        ]}),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(dual.is_error, "{}", dual.text);
    let data = dual.structured_content.unwrap();
    assert_eq!(data["failed_edit_indices"], json!([0, 1]));
    assert_eq!(data["failed_paths"], json!(["shared.txt", "shared.txt"]));
    assert!(
        dual.text
            .lines()
            .any(|line| line.starts_with("edits[0] shared.txt:") && line.contains("expected_rev")),
        "{}",
        dual.text
    );
    assert!(
        dual.text
            .lines()
            .any(|line| line.starts_with("edits[1] shared.txt:") && line.contains("already exists")),
        "{}",
        dual.text
    );

    // Merged requests (edits[0] and edits[2]) with two failing hunks must not cross-duplicate errors.
    let merged = run_apply_edits(
        json!({"best_effort": true, "edits": [
            {"path": "multi.txt", "target": "absent_a", "replacement": "x"},
            {"path": "shared.txt", "create": "replacement"},
            {"path": "multi.txt", "target": "absent_b", "replacement": "y"},
            {"path": "other.txt", "create": "ok"}
        ]}),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(merged.is_error, "{}", merged.text);
    let data = merged.structured_content.unwrap();
    assert_eq!(data["failed_edit_indices"], json!([0, 1, 2]));
    assert_eq!(data["failed_paths"], json!(["multi.txt", "shared.txt"]));
    let hunk1_lines: Vec<_> = merged
        .text
        .lines()
        .filter(|line| line.contains("edits[0,2] multi.txt hunk #1:"))
        .collect();
    let hunk2_lines: Vec<_> = merged
        .text
        .lines()
        .filter(|line| line.contains("edits[0,2] multi.txt hunk #2:"))
        .collect();
    assert_eq!(hunk1_lines.len(), 1, "{}", merged.text);
    assert_eq!(hunk2_lines.len(), 1, "{}", merged.text);
    assert!(
        !merged.text.contains("edits[0] multi.txt") && !merged.text.contains("edits[2] multi.txt"),
        "{}",
        merged.text
    );
}

#[tokio::test]
async fn applied_edit_indices_stay_sorted_for_mixed_ops_and_noops() {
    let dir = TestDir::new("sorted-applied-indices");
    fs::write(dir.path().join("hunk.txt"), "one\n").unwrap();
    fs::write(dir.path().join("del.txt"), "gone\n").unwrap();
    fs::write(dir.path().join("noop.txt"), "same\n").unwrap();

    // Mixed operation types (create -> hunk -> delete -> no-op) must report sorted indices.
    let ok = run_apply_edits(
        json!({"edits": [
            {"path": "new.txt", "create": "hello\n"},
            {"path": "hunk.txt", "target": "one", "replacement": "two"},
            {"path": "del.txt", "delete": true},
            {"path": "noop.txt", "target": "same", "replacement": "same"}
        ]}),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!ok.is_error, "{}", ok.text);
    assert_eq!(
        ok.structured_content.unwrap()["applied_edit_indices"],
        json!([0, 1, 2])
    );

    // Partial best_effort with merged straddling hunks and mixed op kinds must also stay sorted.
    fs::write(dir.path().join("multi.txt"), "alpha\nbeta\n").unwrap();
    fs::write(dir.path().join("del2.txt"), "bye\n").unwrap();
    let partial = run_apply_edits(
        json!({"best_effort": true, "edits": [
            {"path": "multi.txt", "target": "alpha", "replacement": "ALPHA"},
            {"path": "new2.txt", "create": "ok\n"},
            {"path": "multi.txt", "target": "beta", "replacement": "BETA"},
            {"path": "del2.txt", "delete": true},
            {"path": "missing.txt", "target": "nope", "replacement": "x"}
        ]}),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(partial.is_error, "{}", partial.text);
    let data = partial.structured_content.unwrap();
    assert_eq!(data["applied_edit_indices"], json!([0, 1, 2, 3]));
    assert_eq!(
        data["applied_paths"],
        json!(["multi.txt", "new2.txt", "del2.txt"])
    );
    assert_eq!(data["failed_edit_indices"], json!([4]));
}

#[tokio::test]
async fn best_effort_compact_failure_list_preserves_distinct_subdirectories() {
    let dir = TestDir::new("compact-distinct-subdirs");
    let shared_prefix = "workspace-root/packages-group/";
    let mut edits = Vec::new();
    for i in 0..10 {
        let path = format!("{shared_prefix}pkg-{i:02}/src/lib.rs");
        let full = dir.path().join(&path);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(&full, "fn old() {}\n").unwrap();
        edits.push(json!({"path": path, "target": "missing", "replacement": "new"}));
    }

    let result = run_apply_edits(
        json!({"best_effort": true, "edits": edits}),
        dir.path(),
        agyrs_core::ToolRuntimeConfig::with_inline_max_bytes(700),
    )
    .await;
    assert!(
        result.is_error && result.text.len() <= 700,
        "{}",
        result.text
    );
    assert!(
        result.text.contains(&format!(
            "Directory prefix: {shared_prefix}\nedits[0] pkg-00/src/lib.rs:"
        )),
        "{}",
        result.text
    );
    for i in 0..10 {
        let rel = format!("edits[{i}] pkg-{i:02}/src/lib.rs:");
        assert!(result.text.contains(&rel), "missing {rel}: {}", result.text);
    }
    assert!(
        !result.text.contains("edits[0] lib.rs:"),
        "must not drop intermediate subdirectories: {}",
        result.text
    );

    // Even under tighter wire budgets where reasons must truncate, distinct subdirectories
    // must never strip the shared prefix without emitting `Directory prefix:`.
    for tight_budget in [600, 420] {
        let tight = run_apply_edits(
            json!({"best_effort": true, "edits": edits}),
            dir.path(),
            agyrs_core::ToolRuntimeConfig::with_inline_max_bytes(tight_budget),
        )
        .await;
        assert!(
            tight.is_error && tight.text.len() <= tight_budget,
            "budget={tight_budget}: {}",
            tight.text
        );
        let has_prefix = tight
            .text
            .contains(&format!("Directory prefix: {shared_prefix}"));
        let has_full_path = tight
            .text
            .contains(&format!("edits[0] {shared_prefix}pkg-00/src/lib.rs:"));
        assert!(
            has_prefix || has_full_path,
            "budget={tight_budget} stripped prefix without a directory label: {}",
            tight.text
        );
    }

    // Disjoint directories keep full relative paths without emitting a misleading prefix.
    let mut disjoint_edits = Vec::new();
    for (dir_name, file_idx) in [
        ("alpha-module", 0),
        ("beta-module", 1),
        ("gamma-module", 2),
        ("delta-module", 3),
    ] {
        let path = format!("{dir_name}/src/lib.rs");
        let full = dir.path().join(&path);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(&full, format!("fn f{file_idx}() {{}}\n")).unwrap();
        disjoint_edits.push(json!({
            "path": path,
            "target": "definitely_missing_target_text_for_compact_mode",
            "replacement": "new"
        }));
    }
    let disjoint = run_apply_edits(
        json!({"best_effort": true, "edits": disjoint_edits}),
        dir.path(),
        agyrs_core::ToolRuntimeConfig::with_inline_max_bytes(260),
    )
    .await;
    assert!(
        disjoint.is_error && disjoint.text.len() <= 260,
        "{}",
        disjoint.text
    );
    assert!(
        !disjoint.text.contains("Directory prefix:"),
        "{}",
        disjoint.text
    );
    assert!(
        disjoint.text.contains("edits[0] alpha-module/src/lib.rs:")
            && disjoint.text.contains("edits[1] beta-module/src/lib.rs:"),
        "{}",
        disjoint.text
    );
}

#[tokio::test]
async fn receipt_revisions_survive_wire_clipping_and_feed_strict_rev() {
    for budget in [1024, 2048, 9800] {
        check_receipt_revisions(budget).await;
    }
}

async fn check_receipt_revisions(budget: usize) {
    let dir = TestDir::new("receipt-clipping");
    let mut edits: Vec<_> = (0..12)
        .rev()
        .map(|index| json!({"path":format!("{index:02}-{}.txt", "a".repeat(56)), "create":format!("original-{index}")}))
        .collect();
    let config = agyrs_core::ToolRuntimeConfig::with_inline_max_bytes(budget);
    for step in 0..3 {
        let partial = step == 2;
        if partial {
            edits[4]["target"] = "missing".into();
        }
        let out = run_apply_edits(
            json!({"edits":edits, "strict_rev":step > 0, "best_effort":partial}),
            dir.path(),
            config,
        )
        .await;
        assert_eq!(out.is_error, partial, "{}", out.text);
        let wire = agyrs_core::budget::clamp_tool_output_to_wire_bytes(out, budget);
        let state = wire.structured_content.expect("wire status");
        if partial {
            assert_eq!(state["write"], "partial");
            assert_eq!(state["failed_edit_indices"], json!([4]));
            let mut applied: Vec<usize> =
                serde_json::from_value(state["applied_edit_indices"].clone()).unwrap();
            applied.sort_unstable();
            assert_eq!(
                applied,
                (0..12).filter(|&index| index != 4).collect::<Vec<_>>()
            );
        } else {
            assert_eq!(state["write"], "applied");
            for field in ["rollback", "verify", "tests", "syntax"] {
                assert_eq!(state[field], "not_run");
            }
            if budget == 1024 {
                assert!(state.get("revisions_by_index").is_some());
            }
        }
        let mut returned = 0;
        for (index, edit) in edits.iter_mut().enumerate() {
            let path = edit["path"].as_str().unwrap();
            let text = fs::read_to_string(dir.path().join(path)).unwrap();
            let by_path = state["revisions"].get(path);
            let by_index = state["revisions_by_index"].get(index.to_string());
            if partial && index == 4 {
                assert!(by_path.is_none() && by_index.is_none());
                assert_eq!(edit["expected_rev"], content_rev(&text));
                continue;
            }
            assert_eq!(
                text,
                edit.get("create")
                    .unwrap_or(&edit["replacement"])
                    .as_str()
                    .unwrap()
            );
            for rev in by_path.into_iter().chain(by_index) {
                assert_eq!(
                    rev,
                    &content_rev(&text),
                    "{path}, step {step}, budget {budget}"
                );
                returned += 1;
            }
            if !partial {
                let rev = by_path
                    .or(by_index)
                    .expect("strict update needs a revision");
                *edit = json!({"path":path,"expected_rev":rev,"target":text,"replacement":format!("step-{step}-{index}")});
            }
        }
        let omitted = state["revisions_omitted"].as_u64().unwrap_or_default() as usize;
        assert_eq!(
            returned + omitted,
            edits.len() - usize::from(partial),
            "{state}"
        );
        assert!(returned > 0);
        edits.rotate_left(5);
    }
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
async fn stale_patch_requires_the_unique_body_to_remain_inside_explicit_anchors() {
    let dir = TestDir::new("stale-patch-anchor");
    for (file, anchor, block, old) in [
        (
            "cfg.ini",
            "[primary]",
            "[primary]\ntimeout=30\n",
            "timeout=30",
        ),
        ("doc.md", "## primary", "## primary\nold\n", "old"),
        (
            "lib.rs",
            "fn primary()",
            "fn primary() {\n    old();\n}\n",
            "    old();",
        ),
        (
            "demo.c",
            "void primary()",
            "void primary()\n{\n    old();\n}\n",
            "    old();",
        ),
    ] {
        let other = block.replace("primary", "secondary");
        let path = dir.path().join(file);
        for eol in ["\n", "\r\n"] {
            let original = format!("{block}{other}").replace('\n', eol);
            let edit = json!({"path":file, "expected_rev":content_rev(&original),
                "patch":format!("@@ {anchor}\n-{old}\n+updated\n")});
            for changed in [
                block.replace(old, "manual"),
                block.replace("primary", "renamed").replace(old, "manual"),
            ] {
                for before in [format!("{changed}{other}"), format!("{other}{changed}")] {
                    let before = before.replace('\n', eol);
                    fs::write(&path, &before).unwrap();
                    let rejected = apply(&dir, edit.clone()).await;
                    assert!(
                        rejected.is_error && rejected.text.contains("anchor"),
                        "{}",
                        rejected.text
                    );
                    assert_eq!(fs::read(&path).unwrap(), before.as_bytes());
                }
            }
            let moved = format!("{}{block}", other.replace(old, "manual")).replace('\n', eol);
            fs::write(&path, &moved).unwrap();
            let applied = apply(&dir, edit).await;
            assert!(!applied.is_error, "{}", applied.text);
            assert_eq!(
                fs::read_to_string(&path).unwrap(),
                moved.replace(old, "updated")
            );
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
        "@@ -1 +1 @@\n-  changed\n+oops\n",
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

    // 1. Whitespace mismatch emits `Whitespace mismatch` + `Current lines` and suggests `ignore_indentation: true`.
    let ws_patch = "@@ -1,3 +1,3 @@\n fn main() {\n-    let count = 2;\n+    let count = 3;\n }\n";
    let ws_err = apply(&dir, json!({"path": "app.rs", "patch": ws_patch})).await;
    assert!(
        ws_err.is_error
            && ws_err.text.contains("Whitespace mismatch")
            && ws_err.text.contains("Current lines")
            && ws_err.text.contains("ignore_indentation: true"),
        "expected patch whitespace mismatch diagnostic with ignore_indentation hint, got: {}",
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

#[tokio::test]
async fn count_free_patch_and_nested_context_anchors() {
    let dir = TestDir::new("patch-anchors");
    let path = dir.path().join("lib.rs");
    let source = concat!(
        "struct A;\n",
        "struct B;\n",
        "impl A {\n",
        "    fn f() {\n",
        "        same();\n",
        "    }\n",
        "    fn g() {\n",
        "        same();\n",
        "    }\n",
        "}\n",
        "impl B {\n",
        "    fn f() {\n",
        "        same();\n",
        "        only_b();\n",
        "    }\n",
        "}\n",
    );
    fs::write(&path, source).expect("seed lib.rs");

    // 1. Nested `@@ impl B` + `@@ fn f()` anchors disambiguate `same()` without line counts.
    let nested = apply(
        &dir,
        json!({
            "path": "lib.rs",
            "patch": "@@ impl B\n@@ fn f()\n-        same();\n+        done_b();\n"
        }),
    )
    .await;
    assert!(
        !nested.is_error,
        "nested anchor patch failed: {}",
        nested.text
    );
    assert!(
        fs::read_to_string(&path)
            .expect("read")
            .contains("impl B {\n    fn f() {\n        done_b();\n"),
        "expected impl B::f updated"
    );

    // 2. Single-level `@@ impl A` stays bounded to impl A and refuses to cross into impl B.
    let cross_block = apply(
        &dir,
        json!({
            "path": "lib.rs",
            "patch": "@@ impl A\n-        only_b();\n+        oops();\n"
        }),
    )
    .await;
    assert!(
        cross_block.is_error && cross_block.text.contains("within patch anchor 'impl A'"),
        "anchor must not cross into another block: {}",
        cross_block.text
    );

    // 3. Ambiguity inside an anchor block (`same()` appears in both A::f and A::g) is still rejected.
    let ambig_in_block = apply(
        &dir,
        json!({
            "path": "lib.rs",
            "patch": "@@ impl A\n-        same();\n+        oops();\n"
        }),
    )
    .await;
    assert!(
        ambig_in_block.is_error && ambig_in_block.text.contains("ambiguous"),
        "ambiguous match inside anchor must fail: {}",
        ambig_in_block.text
    );

    // 4. Bare `@@` works for unique hunks, and missing explicit `@@ <anchor>` fails cleanly.
    let bare = apply(
        &dir,
        json!({
            "path": "lib.rs",
            "patch": "@@\n-        only_b();\n+        updated_b();\n"
        }),
    )
    .await;
    assert!(!bare.is_error, "bare @@ patch failed: {}", bare.text);

    let missing_anchor = apply(
        &dir,
        json!({
            "path": "lib.rs",
            "patch": "@@ impl NonExistent\n-        updated_b();\n+        oops();\n"
        }),
    )
    .await;
    assert!(
        missing_anchor.is_error
            && missing_anchor
                .text
                .contains("patch anchor 'impl NonExistent' not found"),
        "missing explicit anchor must fail: {}",
        missing_anchor.text
    );

    // 5. Soft `@@ @@ <note>` stays backward-compatible when the hunk body is globally unique.
    let soft_note = apply(
        &dir,
        json!({
            "path": "lib.rs",
            "patch": "@@ @@ descriptive note not in file\n-        updated_b();\n+        final_b();\n"
        }),
    )
    .await;
    assert!(
        !soft_note.is_error,
        "soft @@ @@ note should still allow globally unique hunk: {}",
        soft_note.text
    );

    // 6. Malformed counted headers are still rejected instead of treated as anchors.
    for bad in [
        "@@ -1,abc +1,1 @@\n-struct A;\n+struct X;\n",
        "@@ -1 +1\n-struct A;\n+struct X;\n",
    ] {
        let err = apply(&dir, json!({"path": "lib.rs", "patch": bad})).await;
        assert!(err.is_error, "malformed counted header must fail: {bad}");
    }

    // 7. Stale expected_rev ignores `@@ <anchor>` disambiguation and enforces globally unique context.
    let stale_ambig = apply(
        &dir,
        json!({
            "path": "lib.rs",
            "expected_rev": "000000000000",
            "patch": "@@ impl A\n@@ fn g()\n-        same();\n+        stale_oops();\n"
        }),
    )
    .await;
    assert!(
        stale_ambig.is_error && stale_ambig.text.contains("ambiguous"),
        "stale rev must not rely on anchor disambiguation: {}",
        stale_ambig.text
    );
}

#[tokio::test]
async fn patch_anchors_support_ini_markdown_and_allman_blocks() {
    let dir = TestDir::new("patch-block-kinds");

    // INI sections
    let ini = dir.path().join("cfg.ini");
    fs::write(&ini, "[primary]\ntimeout=30\n\n[secondary]\ntimeout=30\n").expect("write ini");
    let out = apply(
        &dir,
        json!({"path": "cfg.ini", "patch": "@@ [primary]\n-timeout=30\n+timeout=60\n"}),
    )
    .await;
    assert!(!out.is_error, "ini anchor failed: {}", out.text);
    assert_eq!(
        fs::read_to_string(&ini).expect("read ini"),
        "[primary]\ntimeout=60\n\n[secondary]\ntimeout=30\n"
    );

    // Markdown headings
    let md = dir.path().join("doc.md");
    fs::write(&md, "## Alpha\nstatus: draft\n\n## Beta\nstatus: draft\n").expect("write md");
    let out = apply(
        &dir,
        json!({"path": "doc.md", "patch": "@@ ## Alpha\n-status: draft\n+status: final\n"}),
    )
    .await;
    assert!(!out.is_error, "markdown anchor failed: {}", out.text);
    assert_eq!(
        fs::read_to_string(&md).expect("read md"),
        "## Alpha\nstatus: final\n\n## Beta\nstatus: draft\n"
    );

    // Allman-style C blocks
    let c_file = dir.path().join("demo.c");
    fs::write(
        &c_file,
        "void foo()\n{\n    work();\n}\nvoid bar()\n{\n    work();\n}\n",
    )
    .expect("write c");
    let out = apply(
        &dir,
        json!({"path": "demo.c", "patch": "@@ void foo()\n-    work();\n+    fast_work();\n"}),
    )
    .await;
    assert!(!out.is_error, "Allman anchor failed: {}", out.text);
    assert_eq!(
        fs::read_to_string(&c_file).expect("read c"),
        "void foo()\n{\n    fast_work();\n}\nvoid bar()\n{\n    work();\n}\n"
    );

    // Multiline Rust and Python function signatures stay bounded to their own bodies.
    let rs_sig = dir.path().join("sig.rs");
    fs::write(
        &rs_sig,
        concat!(
            "fn alpha<T>(\n",
            "    a: T,\n",
            ")\n",
            "where\n",
            "    T: Copy,\n",
            "{\n",
            "    same();\n",
            "}\n",
            "fn beta(\n",
            "    b: usize,\n",
            ") -> usize {\n",
            "    same();\n",
            "    b\n",
            "}\n",
        ),
    )
    .expect("write sig.rs");
    let out = apply(
        &dir,
        json!({"path": "sig.rs", "patch": "@@ fn alpha<T>(\n-    same();\n+    alpha_work();\n"}),
    )
    .await;
    assert!(
        !out.is_error,
        "multiline Rust sig anchor failed: {}",
        out.text
    );
    let sig_content = fs::read_to_string(&rs_sig).expect("read sig.rs");
    assert!(
        sig_content.contains("alpha_work();\n}\nfn beta(")
            && sig_content.contains(") -> usize {\n    same();\n"),
        "expected only alpha body updated:\n{sig_content}"
    );

    let py_sig = dir.path().join("sig.py");
    fs::write(
        &py_sig,
        concat!(
            "def first(\n",
            "    x: int,\n",
            ") -> int:\n",
            "    return x\n",
            "\n",
            "def second(\n",
            "    x: int,\n",
            ") -> int:\n",
            "    return x\n",
        ),
    )
    .expect("write sig.py");
    let out = apply(
        &dir,
        json!({"path": "sig.py", "patch": "@@ def first(\n-    return x\n+    return x + 1\n"}),
    )
    .await;
    assert!(
        !out.is_error,
        "multiline Python sig anchor failed: {}",
        out.text
    );
    assert_eq!(
        fs::read_to_string(&py_sig).expect("read sig.py"),
        "def first(\n    x: int,\n) -> int:\n    return x + 1\n\ndef second(\n    x: int,\n) -> int:\n    return x\n"
    );
}
#[tokio::test]
async fn patch_anchor_multiline_signatures_and_literals_remain_bounded() {
    let dir = TestDir::new("anchor-where-allman-literals");
    let cases = [
        ("where.rs", "fn alpha<T>()", "where\n    T: Copy,\n{"),
        (
            "ret.rs",
            "fn alpha()",
            "-> ()\n/* signature details */\n{ // body",
        ),
        (
            "empty_args.rs",
            "fn alpha(",
            ")\n// bounds below\nwhere\n    (): Copy,\n{",
        ),
        (
            "allman.c",
            "void alpha()",
            "// documentation\n/* details\n * here\n */\n{ // body",
        ),
        (
            "raw.rs",
            "fn alpha() {",
            "    let s = br##\"\n}\nraw text\n\"# is content\n\"##;",
        ),
        (
            "template.ts",
            "function alpha() {",
            "const s = `\n}\nescaped \\` and ${`nested`}\n`;",
        ),
        (
            "header_raw.rs",
            "fn alpha() { let s = r#\"",
            "}\nraw text\n\"#;",
        ),
        (
            "literal_trivia.ts",
            "function alpha() {",
            "    const key = '`';\n    const regex = /[`]/;\n    /*\n ignored `\n */",
        ),
    ];
    for (path, signature, body_start) in cases {
        let sibling = match path {
            "allman.c" => "void beta() {",
            "template.ts" | "literal_trivia.ts" => "function beta() {",
            _ => "fn beta() {",
        };
        let source = format!(
            "{signature}\n{body_start}\n    alpha_only();\n}} /* closing comment\n */\n{sibling}\n    beta_only();\n}}\n"
        );
        let file = dir.path().join(path);
        fs::write(&file, &source).expect("seed");
        let patch = format!("@@ {signature}\n-    beta_only();\n+    hijacked();\n");
        let rejected = apply(&dir, json!({"path": path, "patch": patch})).await;
        assert!(
            rejected.is_error && rejected.text.contains("within patch anchor"),
            "{path}: {}",
            rejected.text
        );
        assert_eq!(fs::read_to_string(&file).unwrap(), source);
        let patch = format!("@@ {signature}\n-    alpha_only();\n+    updated();\n");
        let accepted = apply(&dir, json!({"path": path, "patch": patch})).await;
        assert!(!accepted.is_error, "{path}: {}", accepted.text);
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            source.replace("alpha_only();", "updated();")
        );
    }

    // Even a globally unique hit cannot grant an unstructured label unbounded reach.
    let source = format!("// section A\n{}unrelated();\n", "// padding\n".repeat(35));
    fs::write(dir.path().join("flat.rs"), &source).unwrap();
    let rejected = apply(
        &dir,
        json!({"path":"flat.rs", "patch":"@@ // section A\n-unrelated();\n+incorrect();\n"}),
    )
    .await;
    assert!(
        rejected.is_error && rejected.text.contains("within patch anchor"),
        "{}",
        rejected.text
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("flat.rs")).unwrap(),
        source
    );
}

#[tokio::test]
async fn reindent_patch_protects_literal_body_and_preserves_aligned_changes() {
    let dir = TestDir::new("reindent-patch");
    let path = dir.path().join("demo.py");
    let before = "def demo():\n    s = '''\n    old\n    '''\n    call()\n";
    fs::write(&path, before).unwrap();
    let run = |patch: &str| {
        super::run_with_ast(
            &dir,
            json!({"edits":[{
                "path":"demo.py", "expected_rev":content_rev(before),
                "patch":patch, "ignore_indentation":true
            }]}),
        )
    };
    let err = run("@@\n-old\n+new\n").await;
    assert!(
        err.is_error && err.text.contains("reindent"),
        "{}",
        err.text
    );
    assert_eq!(fs::read(&path).unwrap(), before.as_bytes());
    let ok = run("@@\n-call()\n+    changed()\n").await;
    assert!(!ok.is_error, "{}", ok.text);
    assert_eq!(
        fs::read(&path).unwrap(),
        before.replace("call()", "changed()").as_bytes()
    );
}

#[tokio::test]
async fn patch_opt_in_ignore_indentation_handles_trailing_ws_reindent_and_preserves_context() {
    let dir = TestDir::new("patch-ignore-indent");

    // 1. Trailing whitespace fallback preserves unedited context bytes and CRLF.
    let ws_file = dir.path().join("ws.txt");
    fs::write(&ws_file, b"keep  \r\nold   \r\nend\t\r\n").expect("write ws");
    let patch_tw = "@@\n keep\n-old\n+new\n end\n";
    let default_ok = apply(&dir, json!({"path": "ws.txt", "patch": patch_tw})).await;
    assert!(
        !default_ok.is_error && default_ok.text.contains("[trailing-ws normalized]"),
        "{}",
        default_ok.text
    );
    assert_eq!(
        fs::read(&ws_file).expect("read ws"),
        b"keep  \r\nnew\r\nend\t\r\n"
    );
    fs::write(&ws_file, b"keep  \r\nold   \r\nend\t\r\n").expect("reset ws");
    let tw_ok = apply(
        &dir,
        json!({"path": "ws.txt", "patch": patch_tw, "ignore_indentation": true}),
    )
    .await;
    assert!(
        !tw_ok.is_error && tw_ok.text.contains("[trailing-ws normalized]"),
        "opt-in trailing-ws patch failed: {}",
        tw_ok.text
    );
    assert_eq!(
        fs::read(&ws_file).expect("read ws"),
        b"keep  \r\nnew\r\nend\t\r\n"
    );

    // 2. Indentation re-indent works for modified lines and pure insertions, preserving untouched context.
    let rs_file = dir.path().join("app.rs");
    fs::write(
        &rs_file,
        "fn main() {\r\n\tif ok {\r\n\t\told_call();\r\n\t\tkeep();\r\n\t}\r\n}\r\n",
    )
    .expect("write rs");
    let space_patch = concat!(
        "@@ fn main()\n",
        "   if ok {\n",
        "-    old_call();\n",
        "+    new_call();\n",
        "+    extra_call();\n",
        "     keep();\n",
        "   }\n",
    );
    let indent_ok = apply(
        &dir,
        json!({"path": "app.rs", "patch": space_patch, "ignore_indentation": true}),
    )
    .await;
    assert!(
        !indent_ok.is_error && indent_ok.text.contains("[indent-adjusted]"),
        "opt-in indent patch failed: {}",
        indent_ok.text
    );
    assert_eq!(
        fs::read(&rs_file).expect("read rs"),
        b"fn main() {\r\n\tif ok {\r\n\t\tnew_call();\r\n\t\textra_call();\r\n\t\tkeep();\r\n\t}\r\n}\r\n"
    );

    // Pure insertion in 4-space file using 2-space patch re-indents from adjacent context.
    let ins_file = dir.path().join("ins.rs");
    fs::write(
        &ins_file,
        "fn run() {\n    if ok {\n        keep();\n    }\n}\n",
    )
    .expect("write ins");
    let ins_patch = "@@\n   if ok {\n+    added();\n     keep();\n   }\n";
    let ins_ok = apply(
        &dir,
        json!({"path": "ins.rs", "patch": ins_patch, "ignore_indentation": true}),
    )
    .await;
    assert!(
        !ins_ok.is_error && ins_ok.text.contains("[indent-adjusted]"),
        "pure insertion reindent patch failed: {}",
        ins_ok.text
    );
    assert_eq!(
        fs::read_to_string(&ins_file).expect("read ins"),
        "fn run() {\n    if ok {\n        added();\n        keep();\n    }\n}\n"
    );

    // 3. Stale expected_rev + patch + ignore_indentation: true is strictly rejected.
    let stale_err = apply(
        &dir,
        json!({
            "path": "ins.rs",
            "expected_rev": "000000000000",
            "patch": ins_patch,
            "ignore_indentation": true
        }),
    )
    .await;
    assert!(
        stale_err.is_error && stale_err.text.contains("ignore_indentation"),
        "stale rev must reject patch ignore_indentation: {}",
        stale_err.text
    );

    // 4. Other flat hunk keys remain exclusive with patch, and non-bool ignore_indentation fails cleanly.
    let bad_combo = apply(
        &dir,
        json!({"path": "ins.rs", "patch": ins_patch, "regex": true}),
    )
    .await;
    assert!(
        bad_combo.is_error && bad_combo.text.contains("'patch' is exclusive"),
        "patch + regex must fail: {}",
        bad_combo.text
    );
    let bad_type = apply(
        &dir,
        json!({"path": "ins.rs", "patch": ins_patch, "ignore_indentation": "yes"}),
    )
    .await;
    assert!(
        bad_type.is_error
            && bad_type
                .text
                .contains("'ignore_indentation' must be a boolean"),
        "non-bool ignore_indentation must fail: {}",
        bad_type.text
    );
}

#[tokio::test]
async fn overwrite_truncation_guard_checks_original_lines_drop_and_placeholder_presence() {
    let dir = TestDir::new("overwrite-thresholds");
    let path = dir.path().join("sample.txt");
    for (old_count, new_count, marker, blocked) in [
        (59, 2, "// ... rest of file", false),
        (60, 31, "// ... rest of file", false),
        (60, 30, "// ... rest of file", true),
        (61, 31, "…", false),
        (61, 30, "…", true),
        (60, 1, "...", true),
        (60, 1, "# … 其余保持不变", true),
        (60, 1, "/* ... omitted ... */", true),
        (60, 1, "let args = [...values];", false),
        (60, 1, "// wait...", false),
        (60, 31, "// ... existing example", false),
        (60, 30, "// ... existing example", true),
        (60, 1, "// ... existing example", true),
        (
            60,
            2,
            "// ... existing example\r\n// ... existing example",
            true,
        ),
    ] {
        let before = format!(
            "// ... existing example\r\n{}",
            "line\r\n".repeat(old_count - 1)
        );
        let kept = "keep\r\n".repeat(new_count - marker.lines().count());
        let after = format!("{kept}{marker}");
        fs::write(&path, &before).expect("seed");
        let out = apply(
            &dir,
            json!({"path":"sample.txt", "create":after, "overwrite":true}),
        )
        .await;
        assert_eq!(
            out.is_error, blocked,
            "{old_count}->{new_count} {marker}: {}",
            out.text
        );
        if blocked {
            assert!(out.text.contains("sample.txt") && out.text.contains("hunks"));
            assert!(
                out.text
                    .contains(&format!("{old_count}->{new_count} lines"))
            );
            assert!(out.text.contains("allow_truncation: true"), "{}", out.text);
            assert_eq!(out.structured_content.expect("receipt")["effects"], "none");
        }
        let expected = if blocked { before } else { after };
        assert_eq!(fs::read(&path).expect("disk"), expected.as_bytes());
    }
}

#[tokio::test]
async fn overwrite_truncation_counts_undecodable_lines_and_allows_utf8_recovery() {
    let dir = TestDir::new("overwrite-undecodable");
    let path = dir.path().join("broken.txt");
    let terminated = b"bad\xff\r\n".repeat(59);
    let mut unterminated = terminated.clone();
    unterminated.push(0xff);
    let half = format!("{}...", "keep\n".repeat(29));
    let over_half = format!("{half}\nlast\n");
    for (before, after, allow, blocked) in [
        (&terminated, "...", false, false),
        (&unterminated, over_half.as_str(), false, false),
        (&unterminated, half.as_str(), false, true),
        (&unterminated, half.as_str(), true, false),
        (&unterminated, "恢复完成\n", false, false),
    ] {
        fs::write(&path, before).expect("seed invalid UTF-8 and GB18030");
        let out = apply(
            &dir,
            json!({"path":"broken.txt", "create":after, "overwrite":true, "allow_truncation":allow}),
        )
        .await;
        assert_eq!(out.is_error, blocked, "{}", out.text);
        if blocked {
            assert!(out.text.contains("60->30 lines"), "{}", out.text);
            assert!(out.text.contains("allow_truncation: true"), "{}", out.text);
            assert_eq!(out.structured_content.expect("receipt")["effects"], "none");
        }
        let expected = if blocked {
            before.as_slice()
        } else {
            after.as_bytes()
        };
        assert_eq!(fs::read(&path).expect("disk"), expected);
    }
}

#[tokio::test]
async fn overwrite_truncation_counts_utf16_line_feeds_despite_invalid_surrogates() {
    use agyrs_core::encoding::{DetectedEncoding, encode_text_buffer};

    let dir = TestDir::new("overwrite-damaged-utf16");
    let path = dir.path().join("broken.txt");
    let after = format!("{}…", "keep\n".repeat(29));
    for (encoding, surrogate) in [
        (DetectedEncoding::Utf16Le, 0xd800_u16.to_le_bytes()),
        (DetectedEncoding::Utf16Be, 0xd800_u16.to_be_bytes()),
    ] {
        // U+4E0A contains a 0x0A byte that must not count as an extra line feed.
        let mut before = encode_text_buffer(&"上\r\n".repeat(60), encoding, true);
        before[2..4].copy_from_slice(&surrogate);
        fs::write(&path, &before).expect("seed malformed UTF-16");
        let out = apply(
            &dir,
            json!({"path":"broken.txt", "create":after, "overwrite":true}),
        )
        .await;
        assert!(
            out.is_error && out.text.contains("60->30 lines"),
            "{encoding:?}: {}",
            out.text
        );
        assert_eq!(fs::read(&path).expect("unchanged"), before);
    }
}

#[tokio::test]
async fn overwrite_truncation_is_per_edit_atomic_and_preserves_encoded_bytes() {
    use agyrs_core::encoding::{DetectedEncoding, encode_text_buffer};

    let dir = TestDir::new("overwrite-allow");
    let first = dir.path().join("first.txt");
    let second = dir.path().join("second.txt");
    let before = format!("# … 其余省略\r\n{}", "名称=旧值\r\n".repeat(59));
    let after = "# … 其余省略\r\n名称=新值\r\n";
    let utf16 = encode_text_buffer(&before, DetectedEncoding::Utf16Le, true);
    let gb = encode_text_buffer(&before, DetectedEncoding::Gb18030, false);
    fs::write(&first, &utf16).expect("seed UTF-16");
    fs::write(&second, &gb).expect("seed GB18030");
    let mut args = json!({"edits":[
        {"path":"first.txt", "create":after, "overwrite":true, "allow_truncation":true},
        {"path":"second.txt", "create":after, "overwrite":true, "allow_truncation":false}
    ]});
    for dry_run in [true, false] {
        args["dry_run"] = json!(dry_run);
        let out = run_apply_edits(args.clone(), dir.path(), default_cfg()).await;
        assert!(
            out.is_error && out.text.contains("second.txt"),
            "{}",
            out.text
        );
        assert!(out.text.contains("allow_truncation: true"), "{}", out.text);
        assert_eq!(fs::read(&first).expect("UTF-16"), utf16);
        assert_eq!(fs::read(&second).expect("GB18030"), gb);
    }
    args["dry_run"] = json!(true);
    args["best_effort"] = json!(true);
    let partial = run_apply_edits(args.clone(), dir.path(), default_cfg()).await;
    assert!(
        partial.is_error && partial.text.contains("Validated:\n"),
        "{}",
        partial.text
    );
    assert!(!partial.text.contains("Applied:"));
    assert!(partial.text.contains("[effects: none]"), "{}", partial.text);
    let receipt = partial.structured_content.expect("receipt");
    assert_eq!(receipt["effects"], "none");
    assert_eq!(receipt["applied_edit_indices"], json!([]));
    assert_eq!(receipt["failed_edit_indices"], json!([1]));
    assert_eq!(fs::read(&first).expect("preview"), utf16);

    args["best_effort"] = json!(false);
    args["edits"][1]["allow_truncation"] = json!(true);
    let preview = run_apply_edits(args.clone(), dir.path(), default_cfg()).await;
    assert!(!preview.is_error, "{}", preview.text);
    args["plan_id"] = preview.structured_content.expect("preview")["plan_id"].clone();
    assert!(args["plan_id"].is_string());
    args["dry_run"] = json!(false);
    let result = run_apply_edits(args, dir.path(), default_cfg()).await;
    assert!(!result.is_error, "{}", result.text);
    assert_eq!(
        fs::read(first).expect("overwrite UTF-16"),
        encode_text_buffer(after, DetectedEncoding::Utf16Le, true)
    );
    assert_eq!(
        fs::read(second).expect("overwrite GB18030"),
        encode_text_buffer(after, DetectedEncoding::Gb18030, false)
    );
}

#[tokio::test]
async fn overwrite_truncation_opt_in_is_bound_to_preview_and_keeps_revision_checks() {
    let dir = TestDir::new("overwrite-rev");
    let path = dir.path().join("sample.txt");
    let before = "line\n".repeat(60);
    fs::write(&path, &before).expect("seed");
    let mut args = json!({"dry_run":true, "edits":[{
        "path":"sample.txt", "overwrite":true, "create":"short\n", "expected_rev":content_rev(&before)
    }]});
    let preview = run_apply_edits(args.clone(), dir.path(), default_cfg()).await;
    assert!(!preview.is_error, "{}", preview.text);
    args["plan_id"] = preview.structured_content.expect("preview")["plan_id"].clone();
    args["dry_run"] = json!(false);
    args["edits"][0]["allow_truncation"] = json!(true);
    let changed = run_apply_edits(args.clone(), dir.path(), default_cfg()).await;
    assert!(
        changed.is_error && changed.text.contains("plan_id"),
        "{}",
        changed.text
    );
    let mut edit = args["edits"][0].clone();
    edit["expected_rev"] = json!("000000000000");
    edit["create"] = json!("...");
    let stale = apply(&dir, edit).await;
    assert!(
        stale.is_error && stale.text.contains("'expected_rev' mismatch"),
        "{}",
        stale.text
    );
    assert_eq!(fs::read_to_string(&path).expect("unchanged"), before);
    args["edits"][0]["allow_truncation"] = json!(false);
    let normal = run_apply_edits(args, dir.path(), default_cfg()).await;
    assert!(!normal.is_error, "{}", normal.text);
    assert_eq!(fs::read(&path).expect("normal overwrite"), b"short\n");
}

#[tokio::test]
async fn overwrite_emits_non_blocking_truncation_warning_without_false_positives() {
    let dir = TestDir::new("overwrite-truncation-warn");

    // 1. Large file (>=100 lines) shrunk by >50% emits non-blocking warning in dry_run and apply.
    let big = dir.path().join("big.rs");
    let big_src: String = (1..=120).map(|i| format!("let x_{i} = {i};\n")).collect();
    fs::write(&big, &big_src).expect("seed big.rs");
    let short_src: String = (1..=30).map(|i| format!("let x_{i} = {i};\n")).collect();
    let dry = run_apply_edits(
        json!({
            "dry_run": true,
            "edits": [{"path": "big.rs", "create": short_src, "overwrite": true}]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        !dry.is_error
            && dry
                .text
                .contains("warning: overwrite shrank 120->30 lines (-75%)"),
        "expected dry_run shrink warning: {}",
        dry.text
    );
    let applied = apply(
        &dir,
        json!({"path": "big.rs", "create": short_src, "overwrite": true}),
    )
    .await;
    assert!(
        !applied.is_error
            && applied
                .text
                .contains("warning: overwrite shrank 120->30 lines (-75%)"),
        "expected non-blocking shrink warning: {}",
        applied.text
    );
    assert_eq!(fs::read_to_string(&big).expect("written"), short_src);

    // 2. Medium file (>=30 lines) shrunk with newly added ellipsis placeholder comment warns.
    let med = dir.path().join("med.ts");
    let med_src: String = (1..=40)
        .map(|i| format!("export const v{i} = {i};\n"))
        .collect();
    fs::write(&med, &med_src).expect("seed med.ts");
    let truncated =
        "export const v1 = 1;\n// ... rest of existing code unchanged\nexport const v40 = 40;\n";
    let ph_warn = apply(
        &dir,
        json!({"path": "med.ts", "create": truncated, "overwrite": true}),
    )
    .await;
    assert!(
        !ph_warn.is_error
            && ph_warn
                .text
                .contains("warning: overwrite shrank 40->3 lines with truncation placeholder"),
        "expected placeholder truncation warning: {}",
        ph_warn.text
    );

    // 3. No false positives: pre-existing placeholder, moderate shrink, small file, or brand-new file.
    let existing_ph = dir.path().join("doc.rs");
    let doc_src = format!(
        "// ... existing example\n{}",
        (1..=40)
            .map(|i| format!("let a_{i} = {i};\n"))
            .collect::<String>()
    );
    fs::write(&existing_ph, &doc_src).expect("seed doc.rs");
    let no_new_ph = apply(
        &dir,
        json!({
            "path": "doc.rs",
            "create": "// ... existing example\nlet a_1 = 1;\n",
            "overwrite": true
        }),
    )
    .await;
    assert!(
        !no_new_ph.is_error && !no_new_ph.text.contains("warning: overwrite shrank"),
        "pre-existing placeholder should not trigger warning: {}",
        no_new_ph.text
    );

    let moderate = dir.path().join("moderate.rs");
    fs::write(&moderate, &big_src).expect("seed moderate.rs");
    let mod_new: String = (1..=80).map(|i| format!("let x_{i} = {i};\n")).collect();
    let mod_out = apply(
        &dir,
        json!({"path": "moderate.rs", "create": mod_new, "overwrite": true}),
    )
    .await;
    assert!(
        !mod_out.is_error && !mod_out.text.contains("warning: overwrite shrank"),
        "moderate shrink without placeholder should not warn: {}",
        mod_out.text
    );

    let fresh = apply(
        &dir,
        json!({"path": "new.rs", "create": "// ... rest of file\n"}),
    )
    .await;
    assert!(
        !fresh.is_error && !fresh.text.contains("warning: overwrite shrank"),
        "new file creation should never emit overwrite shrink warning: {}",
        fresh.text
    );
}

#[tokio::test]
async fn patch_anchors_bound_single_line_blocks_decls_col0_trivia_and_md_fences() {
    let dir = TestDir::new("anchor-bounds-and-fences");

    // 1. Single-line closed block `impl A {}` stays bounded to its own row and never leaks into `impl B`.
    let single_block = dir.path().join("single_block.rs");
    let single_block_src = concat!(
        "struct A;\n",
        "struct B;\n",
        "impl A {}\n",
        "impl B {\n",
        "    fn f() {\n",
        "        same();\n",
        "    }\n",
        "}\n",
    );
    fs::write(&single_block, single_block_src).expect("seed single_block.rs");
    let leak_block = apply(
        &dir,
        json!({
            "path": "single_block.rs",
            "patch": "@@ impl A\n-        same();\n+        oops();\n"
        }),
    )
    .await;
    assert!(
        leak_block.is_error && leak_block.text.contains("within patch anchor 'impl A'"),
        "single-line `impl A {{}}` must not leak into impl B: {}",
        leak_block.text
    );
    assert_eq!(
        fs::read_to_string(&single_block).expect("read single_block.rs"),
        single_block_src
    );
    let edit_self_block = apply(
        &dir,
        json!({
            "path": "single_block.rs",
            "patch": "@@ impl A\n-impl A {}\n+impl A { fn ok() {} }\n"
        }),
    )
    .await;
    assert!(
        !edit_self_block.is_error,
        "editing the single-line anchor line itself must still succeed: {}",
        edit_self_block.text
    );

    // 2. Single-line declaration `fn work();` stays bounded to its own row; forward decl + def resolves def uniquely.
    let trait_file = dir.path().join("decl.rs");
    let trait_src = "trait T {\n    fn work();\n    fn other() {\n        same();\n    }\n}\n";
    fs::write(&trait_file, trait_src).expect("seed decl.rs");
    let leak_decl = apply(
        &dir,
        json!({
            "path": "decl.rs",
            "patch": "@@ fn work();\n-        same();\n+        oops();\n"
        }),
    )
    .await;
    assert!(
        leak_decl.is_error && leak_decl.text.contains("within patch anchor 'fn work();'"),
        "declaration `fn work();` must not leak into sibling method: {}",
        leak_decl.text
    );
    assert_eq!(
        fs::read_to_string(&trait_file).expect("read decl.rs"),
        trait_src
    );

    let fwd_c = dir.path().join("fwd.c");
    fs::write(
        &fwd_c,
        "void alpha();\nvoid alpha() {\n    same();\n}\nvoid beta() {\n    same();\n}\n",
    )
    .expect("seed fwd.c");
    let fwd_ok = apply(
        &dir,
        json!({
            "path": "fwd.c",
            "patch": "@@ void alpha()\n-    same();\n+    alpha_done();\n"
        }),
    )
    .await;
    assert!(
        !fwd_ok.is_error,
        "forward declaration + definition must still resolve alpha uniquely: {}",
        fwd_ok.text
    );
    assert_eq!(
        fs::read_to_string(&fwd_c).expect("read fwd.c"),
        "void alpha();\nvoid alpha() {\n    alpha_done();\n}\nvoid beta() {\n    same();\n}\n"
    );

    // 3. Brace-headed block with col-0 `#ifdef`/`#endif` or `// TODO` stays bounded to its own closing `}`.
    let ifdef_c = dir.path().join("ifdef.c");
    fs::write(
        &ifdef_c,
        concat!(
            "void alpha() {\n",
            "#ifdef DEBUG\n",
            "    same();\n",
            "#endif\n",
            "    tail();\n",
            "}\n",
            "void beta() {\n",
            "    same();\n",
            "    tail();\n",
            "}\n",
        ),
    )
    .expect("seed ifdef.c");
    let ifdef_ok = apply(
        &dir,
        json!({
            "path": "ifdef.c",
            "patch": "@@ void alpha()\n-    same();\n+    alpha_debug();\n"
        }),
    )
    .await;
    assert!(
        !ifdef_ok.is_error,
        "col-0 #ifdef inside brace header must stay bounded to alpha: {}",
        ifdef_ok.text
    );
    let after_endif_ok = apply(
        &dir,
        json!({
            "path": "ifdef.c",
            "patch": "@@ void alpha()\n-    tail();\n+    alpha_tail();\n"
        }),
    )
    .await;
    assert!(
        !after_endif_ok.is_error,
        "lines after col-0 #endif inside brace header must stay inside alpha: {}",
        after_endif_ok.text
    );
    assert_eq!(
        fs::read_to_string(&ifdef_c).expect("read ifdef.c"),
        concat!(
            "void alpha() {\n",
            "#ifdef DEBUG\n",
            "    alpha_debug();\n",
            "#endif\n",
            "    alpha_tail();\n",
            "}\n",
            "void beta() {\n",
            "    same();\n",
            "    tail();\n",
            "}\n",
        )
    );

    let todo_rs = dir.path().join("todo.rs");
    fs::write(
        &todo_rs,
        "fn alpha() {\n// TODO: refactor\n    same();\n}\nfn beta() {\n    same();\n}\n",
    )
    .expect("seed todo.rs");
    let todo_ok = apply(
        &dir,
        json!({
            "path": "todo.rs",
            "patch": "@@ fn alpha()\n-    same();\n+    alpha_clean();\n"
        }),
    )
    .await;
    assert!(
        !todo_ok.is_error,
        "col-0 // TODO inside brace header must stay bounded to alpha: {}",
        todo_ok.text
    );
    assert_eq!(
        fs::read_to_string(&todo_rs).expect("read todo.rs"),
        "fn alpha() {\n// TODO: refactor\n    alpha_clean();\n}\nfn beta() {\n    same();\n}\n"
    );

    let empty_todo_rs = dir.path().join("empty_todo.rs");
    fs::write(
        &empty_todo_rs,
        "fn alpha() {\n// TODO: empty\n}\nfn beta() {\n    same();\n}\n",
    )
    .expect("seed empty_todo.rs");
    let empty_leak = apply(
        &dir,
        json!({
            "path": "empty_todo.rs",
            "patch": "@@ fn alpha()\n-    same();\n+    oops();\n"
        }),
    )
    .await;
    assert!(
        empty_leak.is_error && empty_leak.text.contains("within patch anchor 'fn alpha()'"),
        "trivia-only brace block must not leak into beta: {}",
        empty_leak.text
    );

    // 4. Flat comment label anchor `@@ // section A` keeps existing proximity disambiguation.
    let flat_rs = dir.path().join("flat.rs");
    let flat_src = format!(
        "// section A\nsame();\n{}// section B\nsame();\n",
        "// pad\n".repeat(35)
    );
    fs::write(&flat_rs, &flat_src).expect("seed flat.rs");
    let flat_ok = apply(
        &dir,
        json!({
            "path": "flat.rs",
            "patch": "@@ // section A\n-same();\n+section_a_done();\n"
        }),
    )
    .await;
    assert!(
        !flat_ok.is_error,
        "flat comment header anchor must keep working: {}",
        flat_ok.text
    );
    assert!(
        fs::read_to_string(&flat_rs)
            .expect("read flat.rs")
            .starts_with("// section A\nsection_a_done();\n")
    );

    // 5. Markdown heading anchors ignore `# ...` comments inside ``` and ~~~ fenced code blocks.
    let md_file = dir.path().join("guide.md");
    fs::write(
        &md_file,
        concat!(
            "## Alpha\n",
            "```bash\n",
            "# bash comment\n",
            "## Fake heading inside backtick fence\n",
            "```\n",
            "~~~python\n",
            "# python comment\n",
            "## Fake heading inside tilde fence\n",
            "~~~\n",
            "status: draft\n",
            "\n",
            "## Beta\n",
            "status: draft\n",
        ),
    )
    .expect("seed guide.md");
    let md_ok = apply(
        &dir,
        json!({
            "path": "guide.md",
            "patch": "@@ ## Alpha\n-status: draft\n+status: final\n"
        }),
    )
    .await;
    assert!(
        !md_ok.is_error,
        "markdown heading anchor must skip fenced code comments: {}",
        md_ok.text
    );
    let md_after = fs::read_to_string(&md_file).expect("read guide.md");
    assert!(
        md_after.contains("~~~\nstatus: final\n\n## Beta\nstatus: draft\n"),
        "expected only Alpha section updated:\n{md_after}"
    );
}

#[tokio::test]
async fn patch_ignore_indentation_picks_min_indent_base_for_python_continuation_and_closer() {
    let dir = TestDir::new("patch-py-min-indent-base");
    let py_file = dir.path().join("job.py");
    fs::write(
        &py_file,
        concat!(
            "def run():\n",
            "    call(\n",
            "      old_arg,\n",
            "    )\n",
            "    return 1\n",
        ),
    )
    .expect("seed job.py");

    let two_space_patch = concat!(
        "@@ def run():\n",
        "   call(\n",
        "-    old_arg,\n",
        "-  )\n",
        "+    new_arg,\n",
        "+  )\n",
        "   return 1\n",
    );
    let out = apply(
        &dir,
        json!({
            "path": "job.py",
            "patch": two_space_patch,
            "ignore_indentation": true
        }),
    )
    .await;
    assert!(
        !out.is_error && out.text.contains("[indent-adjusted]"),
        "python continuation reindent patch failed: {}",
        out.text
    );
    assert_eq!(
        fs::read_to_string(&py_file).expect("read job.py"),
        concat!(
            "def run():\n",
            "    call(\n",
            "        new_arg,\n",
            "    )\n",
            "    return 1\n",
        )
    );
}

#[tokio::test]
async fn count_free_patch_allows_sql_lua_comment_deletions_followed_by_plus_additions() {
    let dir = TestDir::new("count-free-sql-lua-dashes");

    // 1. Inline `- -- old` immediately followed by `+ ++ new` inside a count-free hunk.
    let sql_file = dir.path().join("query.sql");
    fs::write(&sql_file, "SELECT 1;\n-- old\nSELECT 2;\n").expect("seed query.sql");
    let sql_out = apply(
        &dir,
        json!({
            "path": "query.sql",
            "patch": "@@\n SELECT 1;\n--- old\n+++ new\n SELECT 2;\n"
        }),
    )
    .await;
    assert!(
        !sql_out.is_error,
        "count-free SQL `- -- old` / `+ ++ new` must not trigger multi-file error: {}",
        sql_out.text
    );
    assert_eq!(
        fs::read_to_string(&sql_file).expect("read query.sql"),
        "SELECT 1;\n++ new\nSELECT 2;\n"
    );

    // 2. Internal blank line + `- -- old` / `+ ++ new` directly preceding a second `@@ <anchor>` hunk.
    let lua_file = dir.path().join("script.lua");
    fs::write(
        &lua_file,
        "local function a()\n\n-- old\nend\nlocal function b()\n    old_b()\nend\n",
    )
    .expect("seed script.lua");
    let lua_patch = concat!(
        "@@ local function a()\n",
        " local function a()\n",
        "\n",
        "--- old\n",
        "+++ new\n",
        "@@ local function b()\n",
        "-    old_b()\n",
        "+    new_b()\n",
    );
    let lua_out = apply(&dir, json!({"path": "script.lua", "patch": lua_patch})).await;
    assert!(
        !lua_out.is_error,
        "count-free Lua `- -- old` / `+ ++ new` before next hunk must succeed: {}",
        lua_out.text
    );
    assert_eq!(
        fs::read_to_string(&lua_file).expect("read script.lua"),
        "local function a()\n\n++ new\nend\nlocal function b()\n    new_b()\nend\n"
    );

    // 3. Genuine multi-file sections remain rejected with `multiple file sections`.
    for multi_patch in [
        "@@\n-SELECT 1;\n+SELECT 9;\n--- a/other.sql\n+++ b/other.sql\n@@\n-x\n+y\n",
        "@@\n-SELECT 1;\n+SELECT 9;\n\n--- a/other.sql\n+++ b/other.sql\n@@ fn x()\n-x\n+y\n",
        "@@\n-SELECT 1;\n+SELECT 9;\ndiff --git a/other.sql b/other.sql\n--- a/other.sql\n+++ b/other.sql\n@@\n-x\n+y\n",
    ] {
        let err = apply(&dir, json!({"path": "query.sql", "patch": multi_patch})).await;
        assert!(
            err.is_error && err.text.contains("multiple file sections"),
            "expected multi-file rejection for {multi_patch:?}, got: {}",
            err.text
        );
    }
}

#[tokio::test]
async fn patch_anchors_handle_multiline_headers_allman_returns_and_empty_if_else() {
    let dir = TestDir::new("anchor-multiline-headers");

    // 1. Multiline C `for` header ending with `;` must not collapse to line 1.
    let c_file = dir.path().join("loop.c");
    fs::write(
        &c_file,
        "void f(int n) {\n    for (int i = 0;\n         i < n;\n         i++) {\n        work(i);\n    }\n}\n",
    )
    .expect("seed loop.c");
    let c_out = apply(
        &dir,
        json!({
            "path": "loop.c",
            "patch": "@@ for (int i = 0;\n-        work(i);\n+        run(i);\n"
        }),
    )
    .await;
    assert!(
        !c_out.is_error,
        "multiline for header failed: {}",
        c_out.text
    );
    assert!(
        fs::read_to_string(&c_file)
            .expect("read")
            .contains("run(i);")
    );

    // 2. Allman-style function with `{ ok: boolean }` return type on header line.
    let ts_allman = dir.path().join("allman.ts");
    fs::write(
        &ts_allman,
        "function make(): { ok: boolean }\n{\n    return { ok: false };\n}\n",
    )
    .expect("seed allman.ts");
    let ts_allman_out = apply(
        &dir,
        json!({
            "path": "allman.ts",
            "patch": "@@ function make(): { ok: boolean }\n-    return { ok: false };\n+    return { ok: true };\n"
        }),
    )
    .await;
    assert!(
        !ts_allman_out.is_error,
        "Allman header with inline object return type failed: {}",
        ts_allman_out.text
    );
    assert!(
        fs::read_to_string(&ts_allman)
            .expect("read")
            .contains("ok: true")
    );

    // 3. Multiline signatures with trailing comment, Promise<...>, Rust impl<T>, and `}) {`.
    let sigs = dir.path().join("sigs.rs");
    fs::write(
        &sigs,
        concat!(
            "fn alpha(\n    a: i32,\n) { // open\n    old_a();\n}\n",
            "impl<\n    T,\n> Foo<T> {\n    fn m() { old_m(); }\n}\n",
        ),
    )
    .expect("seed sigs.rs");
    let sigs_out = apply(
        &dir,
        json!({
            "path": "sigs.rs",
            "patch": "@@ fn alpha(\n-    old_a();\n+    new_a();\n@@ impl<\n-    fn m() { old_m(); }\n+    fn m() { new_m(); }\n"
        }),
    )
    .await;
    assert!(
        !sigs_out.is_error,
        "multiline headers failed: {}",
        sigs_out.text
    );
    let sigs_after = fs::read_to_string(&sigs).expect("read sigs.rs");
    assert!(sigs_after.contains("new_a();") && sigs_after.contains("new_m();"));

    let ts_sigs = dir.path().join("ts_sigs.ts");
    fs::write(
        &ts_sigs,
        concat!(
            "function load(\n    a: number,\n): Promise<\n    string\n> {\n    return old_load();\n}\n",
            "export function cfg(opts: {\n    url: string;\n}) {\n    return old_cfg();\n}\n",
        ),
    )
    .expect("seed ts_sigs.ts");
    let ts_out = apply(
        &dir,
        json!({
            "path": "ts_sigs.ts",
            "patch": "@@ function load(\n-    return old_load();\n+    return new_load();\n@@ export function cfg(opts: {\n-    return old_cfg();\n+    return new_cfg();\n"
        }),
    )
    .await;
    assert!(
        !ts_out.is_error,
        "TS multiline signatures failed: {}",
        ts_out.text
    );
    let ts_after = fs::read_to_string(&ts_sigs).expect("read ts_sigs.ts");
    assert!(ts_after.contains("new_load()") && ts_after.contains("new_cfg()"));

    // 4. Empty `if cond {\n} else {` stays bounded to the if/else block and never leaks to `fn g()`.
    let empty_if = dir.path().join("empty_if.rs");
    let empty_if_src = concat!(
        "fn f(cond: bool) {\n",
        "    if cond {\n",
        "    } else {\n",
        "        work();\n",
        "    }\n",
        "}\n",
        "fn g() {\n",
        "    other_only();\n",
        "}\n",
    );
    fs::write(&empty_if, empty_if_src).expect("seed empty_if.rs");
    let leak_err = apply(
        &dir,
        json!({
            "path": "empty_if.rs",
            "patch": "@@ if cond {\n-    other_only();\n+    hijacked();\n"
        }),
    )
    .await;
    assert!(
        leak_err.is_error,
        "empty `if {{ }} else {{` must not leak into `fn g()`: {}",
        leak_err.text
    );
    assert_eq!(fs::read_to_string(&empty_if).expect("read"), empty_if_src);

    let in_else = apply(
        &dir,
        json!({
            "path": "empty_if.rs",
            "patch": "@@ if cond {\n-        work();\n+        updated();\n"
        }),
    )
    .await;
    assert!(
        !in_else.is_error,
        "edit inside else branch should succeed: {}",
        in_else.text
    );
}
