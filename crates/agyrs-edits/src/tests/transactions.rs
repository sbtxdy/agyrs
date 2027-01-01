//! Phase 2 CAS conflict, best-effort commit, read-only guard, and rollback tests.

use super::{TestDir, default_cfg};
use crate::commit::cas::verify_plans_unchanged_on_disk;
use crate::commit::transaction::commit_planned_writes_with_hook;
use crate::parse::validation::prepare_batch_entries;
use crate::plan::planner::plan_batch_entries;
use crate::types::MAX_EDIT_FILE_BYTES;
use crate::{run_apply_edits, run_apply_edits_with_services_and_mutation};
use agyrs_core::encoding::{DetectedEncoding, encode_text_buffer};
use agyrs_core::process::find_windows_git_bash;
use serde_json::json;
use std::fs;
use std::io;
use std::path::Path;

#[test]
fn unclaimed_commit_result_still_invalidates_resident_cache_once() {
    use agyrs_core::workspace::WorkspaceEngine;
    use std::sync::OnceLock;

    static ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
    let engine = ENGINE.get_or_init(WorkspaceEngine::new_default);
    let dir = TestDir::new("dropped-commit-notice");
    let notice = || crate::MutationNotice {
        engine,
        paths: vec![dir.path().join("before.rs"), dir.path().join("after.rs")],
    };
    engine.put_diff_cache("commit".into(), "before".into());
    drop(notice());
    assert!(engine.get_diff_cache("commit").is_none());
    let mut normal = notice();
    assert_eq!(normal.notify().len(), 2);
    engine.put_diff_cache("commit".into(), "after".into());
    drop(normal);
    assert!(engine.get_diff_cache("commit").is_some());
}

#[test]
fn cas_conflict_detection_blocks_stale_disk_writes() {
    let dir = TestDir::new("cas");
    let file = dir.path().join("state.txt");
    fs::write(&file, "version = 1\n").expect("write");

    let args = json!({
        "edits": [{
            "path": "state.txt",
            "hunks": [{ "target": "version = 1", "replacement": "version = 2" }]
        }]
    });
    let batch = prepare_batch_entries(&args, dir.path(), default_cfg()).expect("prepare");
    let (plans, errors) =
        plan_batch_entries(&batch.all_entries, Default::default(), &Default::default());
    assert!(errors.is_empty());
    assert_eq!(plans.len(), 1);

    // Externally mutate the file on disk between Phase 1 planning and Phase 2 CAS verification.
    fs::write(&file, "version = 9\n").expect("external write");

    let cas = verify_plans_unchanged_on_disk(plans, &Default::default());
    assert_eq!(cas.failures.len(), 1);
    assert!(cas.fresh_plans.is_empty());
    assert!(
        cas.failures[0]
            .message
            .contains("changed on disk since planning"),
        "unexpected cas errors: {:?}",
        cas.failures
    );
}

#[test]
fn real_disk_rollback_restores_modified_created_deleted_and_renamed_files() {
    let dir = TestDir::new("rollback");
    let mod_path = dir.path().join("mod.txt");
    let del_path = dir.path().join("del.txt");
    let ren_src = dir.path().join("ren_src.txt");
    let ren_dst = dir.path().join("ren_dst.txt");
    let new_path = dir.path().join("nested").join("new.txt");
    let fail_path = dir.path().join("zzz_fail.txt");

    fs::write(&mod_path, "orig-mod\n").expect("write mod");
    fs::write(&del_path, "orig-del\n").expect("write del");
    fs::write(&ren_src, "orig-ren\n").expect("write ren");
    fs::write(&fail_path, "orig-fail\n").expect("write fail");

    let args = json!({
        "edits": [
            { "path": "del.txt", "delete": true },
            { "path": "ren_src.txt", "rename_to": "ren_dst.txt", "hunks": [{ "target": "orig-ren", "replacement": "moved-ren" }] },
            { "path": "mod.txt", "hunks": [{ "target": "orig-mod", "replacement": "edited-mod" }] },
            { "path": "nested/new.txt", "create": "brand-new\n" },
            { "path": "zzz_fail.txt", "hunks": [{ "target": "orig-fail", "replacement": "edited-fail" }] }
        ]
    });

    let batch = prepare_batch_entries(&args, dir.path(), default_cfg()).expect("prepare");
    let (plans, errors) =
        plan_batch_entries(&batch.all_entries, Default::default(), &Default::default());
    assert!(errors.is_empty(), "plan errors: {errors:?}");
    assert_eq!(plans.len(), 5);

    // Inject a real Phase 2 I/O failure on the very last write after delete/rename/mod/create hit disk.
    let err = commit_planned_writes_with_hook(&plans, |target| {
        if target
            .file_name()
            .is_some_and(|n| n.to_string_lossy() == "zzz_fail.txt")
        {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "injected disk write failure",
            ))
        } else {
            Ok(())
        }
    })
    .expect_err("expected injected failure");
    assert!(err.rollback_failures.is_empty(), "rollback failed: {err}");

    // Every single file and directory must be back to its exact Phase 1 disk state.
    assert_eq!(fs::read_to_string(&mod_path).expect("mod"), "orig-mod\n");
    assert_eq!(fs::read_to_string(&del_path).expect("del"), "orig-del\n");
    assert_eq!(fs::read_to_string(&ren_src).expect("ren_src"), "orig-ren\n");
    assert!(!ren_dst.exists(), "renamed destination should be removed");
    assert!(!new_path.exists(), "created file should be removed");
    assert!(
        !dir.path().join("nested").exists(),
        "created dir should be removed"
    );
    assert_eq!(fs::read_to_string(&fail_path).expect("fail"), "orig-fail\n");

    // No stray .agy-tmp / .agy-bak files left in workspace.
    for entry in fs::read_dir(dir.path()).expect("read_dir").flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        assert!(
            !name.contains(".agy-tmp-") && !name.contains(".agy-bak-"),
            "stray temp/backup file left behind: {name}"
        );
    }
}

#[test]
fn failed_rollback_preserves_agy_bak_backup_on_disk_and_reports_incomplete_rollback() {
    let dir = TestDir::new("rollback-preserve-bak");
    let first_path = dir.path().join("first.txt");
    let second_path = dir.path().join("second.txt");
    fs::write(&first_path, "orig-first\n").expect("write first");
    fs::write(&second_path, "orig-second\n").expect("write second");

    let args = json!({
        "edits": [
            { "path": "first.txt", "hunks": [{ "target": "orig-first", "replacement": "new-first" }] },
            { "path": "second.txt", "hunks": [{ "target": "orig-second", "replacement": "new-second" }] }
        ]
    });
    let batch = prepare_batch_entries(&args, dir.path(), default_cfg()).expect("prepare");
    let (plans, errors) =
        plan_batch_entries(&batch.all_entries, Default::default(), &Default::default());
    assert!(errors.is_empty(), "plan errors: {errors:?}");
    assert_eq!(plans.len(), 2);

    // After first.txt commits (leaving its sibling .agy-bak backup), replace first.txt
    // with a directory right before second.txt fails so rolling back first.txt cannot
    // rename the backup back nor overwrite the directory.
    let err = commit_planned_writes_with_hook(&plans, |target| {
        if target
            .file_name()
            .is_some_and(|n| n.to_string_lossy() == "second.txt")
        {
            fs::remove_file(&first_path).expect("remove committed first.txt");
            fs::create_dir(&first_path).expect("place blocking dir at first.txt");
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "injected second.txt write failure",
            ))
        } else {
            Ok(())
        }
    })
    .expect_err("expected injected failure");

    assert!(
        !err.rollback_failures.is_empty(),
        "expected rollback failure to be recorded, got: {err}"
    );
    let rendered = err.to_string();
    assert!(
        rendered.contains("incomplete rollback"),
        "expected incomplete rollback message: {rendered}"
    );
    assert!(
        rendered.contains(".agy-bak-"),
        "expected stranded .agy-bak path in rollback error: {rendered}"
    );

    let backups: Vec<_> = fs::read_dir(dir.path())
        .expect("read_dir")
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .contains(".first.txt.agy-bak-")
        })
        .collect();
    assert_eq!(
        backups.len(),
        1,
        "expected exactly one preserved .agy-bak recovery file for first.txt"
    );
    assert_eq!(
        fs::read_to_string(backups[0].path()).expect("read preserved backup"),
        "orig-first\n"
    );
}

#[test]
fn best_effort_preview_labels_packed_and_omitted_successes_as_validated() {
    use crate::render::format::{PartialResultParams, format_best_effort_partial_result};
    use crate::types::EditFailure;

    let lines = ["- short.txt".to_string(), "x".repeat(600)];
    let errors = [EditFailure::unattributed("bad.txt".to_string())];
    for (summary_lines, expected) in [
        (
            &lines[..],
            "Validated:\n- short.txt\n... (+1 more validated",
        ),
        (&lines[1..], "Validated: 1 file(s) valid (list omitted"),
    ] {
        let text = format_best_effort_partial_result(&PartialResultParams {
            partial_header: "Partial dry-run",
            errors: &errors,
            summary_lines,
            no_op_count: 0,
            dry_run: true,
            verify_skipped: false,
            max_bytes: 320,
        });
        assert!(
            text.contains(expected) && !text.contains("Applied:"),
            "{text}"
        );
        assert!(text.len() <= 320);
    }
}

#[tokio::test]
async fn edit_size_limit_blocks_one_extra_byte_before_preview_or_commit() {
    let dir = TestDir::new("edit-size");
    let large = dir.path().join("large.txt");
    let small = dir.path().join("small.txt");
    let mut original = b"old\n".to_vec();
    original.resize(MAX_EDIT_FILE_BYTES as usize - 1, b'x');
    fs::write(&large, &original).unwrap();
    fs::write(&small, "before").unwrap();
    for dry_run in [true, false] {
        let out = run_apply_edits(
            json!({
                "dry_run": dry_run,
                "edits": [
                    {"path": "small.txt", "target": "before", "replacement": "after"},
                    {"path": "large.txt", "target": "old", "replacement": "new!!"}
                ]
            }),
            dir.path(),
            default_cfg(),
        )
        .await;
        assert!(
            out.is_error && out.text.contains("large.txt: File exceeds maximum size"),
            "dry_run={dry_run}: {}",
            out.text
        );
        assert_eq!(fs::read(&small).unwrap(), b"before");
        assert!(fs::read(&large).unwrap() == original);
    }

    // A write exactly at the cap is still readable by the rollback verifier.
    let out = run_apply_edits(
        json!({
            "rollback_on_verify_fail": true, "verify": "exit 1",
            "edits": [{"path": "large.txt", "target": "old", "replacement": "new!"}]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(out.is_error, "{}", out.text);
    assert_eq!(out.structured_content.unwrap()["rollback"], "completed");
    assert!(fs::read(&large).unwrap() == original);
}

#[tokio::test]
async fn edit_size_limit_counts_encoded_overwrites_and_renames_in_best_effort() {
    let dir = TestDir::new("edit-size-encoded");
    let utf16 = encode_text_buffer("old", DetectedEncoding::Utf16Le, true);
    let input = "x".repeat(MAX_EDIT_FILE_BYTES as usize / 2);
    for path in ["overwrite.txt", "rename.txt"] {
        fs::write(dir.path().join(path), &utf16).unwrap();
    }
    let out = run_apply_edits(
        json!({
            "best_effort": true,
            "edits": [
                {"path": "overwrite.txt", "create": input, "overwrite": true},
                {"path": "rename.txt", "rename_to": "moved.txt", "target": "old", "replacement": input},
                {"path": "small.txt", "create": "ok"}
            ]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        out.is_error && out.text.contains("Partial edit applied"),
        "{}",
        out.text
    );
    for path in ["overwrite.txt", "rename.txt"] {
        assert!(
            out.text
                .contains(&format!("{path}: File exceeds maximum size")),
            "{}",
            out.text
        );
        assert_eq!(fs::read(dir.path().join(path)).unwrap(), utf16);
    }
    assert!(!dir.path().join("moved.txt").exists());
    assert_eq!(fs::read(dir.path().join("small.txt")).unwrap(), b"ok");
}

#[tokio::test]
async fn edit_size_limit_skips_formatter_output_that_expands_after_encoding() {
    let dir = TestDir::new("edit-size-format");
    let bin = dir.path().join("node_modules/.bin");
    fs::create_dir_all(&bin).unwrap();
    fs::write(
        bin.join("biome.cmd"),
        "@echo off\r\ntype \"%~dp0output.txt\"\r\n",
    )
    .unwrap();
    fs::write(
        bin.join("output.txt"),
        vec![b'x'; MAX_EDIT_FILE_BYTES as usize / 2],
    )
    .unwrap();
    let file = dir.path().join("subject.ts");
    let encode = |s| encode_text_buffer(s, DetectedEncoding::Utf16Le, true);
    fs::write(&file, encode("const a=1;\n")).unwrap();
    for dry_run in [true, false] {
        let out = run_apply_edits(
            json!({
                "dry_run": dry_run, "preview_format": dry_run, "format": true,
                "edits": [{"path": "subject.ts", "target": "a=1", "replacement": "a=2"}]
            }),
            dir.path(),
            default_cfg(),
        )
        .await;
        assert!(
            !out.is_error
                && out.text.contains("format: skipped")
                && out.text.contains("exceeds size limit after re-encoding"),
            "dry_run={dry_run}: {}",
            out.text
        );
        let expected = if dry_run {
            "const a=1;\n"
        } else {
            "const a=2;\n"
        };
        assert_eq!(fs::read(&file).unwrap(), encode(expected));
    }
}

#[tokio::test]
async fn reindent_failure_keeps_batch_atomic_unless_best_effort_is_explicit() {
    let dir = TestDir::new("reindent-batch");
    let safe = dir.path().join("safe.txt");
    let risky = dir.path().join("risky.rs");
    let before = b"\xef\xbb\xbffn f() {\r\n    old();\r\n}\r\n";
    fs::write(&safe, b"old\r\n").unwrap();
    fs::write(&risky, before).unwrap();
    for (preview, partial) in [(true, false), (false, false), (false, true)] {
        let mut args = json!({"dry_run":preview, "edits":[
            {"path":"safe.txt","target":"old","replacement":"new"},
            {"path":"risky.rs","target":"old();","ignore_indentation":true,
             "replacement":"let s = r#\"\nbody\n\"#;"}
        ]});
        if partial {
            args["best_effort"] = true.into();
        }
        let out = if preview {
            // Library callers without a parser must also fail closed.
            run_apply_edits(args, dir.path(), default_cfg()).await
        } else {
            super::run_with_ast(&dir, args).await
        };
        assert!(
            out.is_error && out.text.contains("reindent"),
            "{}",
            out.text
        );
        assert_eq!(
            fs::read(&safe).unwrap(),
            if partial { b"new\r\n" } else { b"old\r\n" }
        );
        assert_eq!(fs::read(&risky).unwrap(), before);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }
}

#[tokio::test]
async fn best_effort_commits_valid_files_and_reports_failed_ones() {
    let dir = TestDir::new("best-effort");
    let ok_file = dir.path().join("ok.txt");
    let bad_file = dir.path().join("bad.txt");
    fs::write(&ok_file, "alpha = 1\n").expect("write ok");
    fs::write(&bad_file, "beta = 2\n").expect("write bad");

    let out = run_apply_edits(
        json!({
            "best_effort": true,
            "edits": [
                { "path": "ok.txt", "hunks": [{ "target": "alpha = 1", "replacement": "alpha = 42" }] },
                { "path": "bad.txt", "hunks": [{ "target": "nonexistent", "replacement": "x" }] }
            ]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;

    assert!(out.is_error);
    assert!(out.text.contains("Partial edit applied"));
    assert!(out.text.contains("[effects: partial]"), "{}", out.text);
    assert_eq!(
        out.structured_content.as_ref().unwrap()["effects"],
        "partial"
    );
    assert!(out.text.contains("Applied:\n") && !out.text.contains("Validated:"));
    assert!(out.text.contains("ok.txt"));
    assert!(out.text.contains("bad.txt"));
    assert_eq!(
        fs::read_to_string(&ok_file).expect("read ok"),
        "alpha = 42\n"
    );
    assert_eq!(
        fs::read_to_string(&bad_file).expect("read bad"),
        "beta = 2\n"
    );
}

#[tokio::test]
async fn delete_and_rename_respect_readonly_files_without_leaking_backups() {
    let dir = TestDir::new("readonly_vacate");
    let ro_del = dir.path().join("ro_del.txt");
    let ro_ren = dir.path().join("ro_ren.txt");
    fs::write(&ro_del, "locked-delete\n").expect("write ro_del");
    fs::write(&ro_ren, "locked-rename\n").expect("write ro_ren");

    let set_ro = |p: &Path, readonly: bool| {
        let mut perms = fs::metadata(p).expect("meta").permissions();
        perms.set_readonly(readonly);
        fs::set_permissions(p, perms).expect("set_permissions");
    };
    set_ro(&ro_del, true);
    set_ro(&ro_ren, true);

    let del_res = run_apply_edits(
        json!({
            "edits": [{ "path": "ro_del.txt", "delete": true }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    let ren_res = run_apply_edits(
        json!({
            "edits": [{ "path": "ro_ren.txt", "rename_to": "moved.txt" }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;

    // Restore write permission before assertions so TempDir cleanup always succeeds.
    set_ro(&ro_del, false);
    set_ro(&ro_ren, false);

    assert!(del_res.is_error, "deleting read-only file must fail");
    assert!(ren_res.is_error, "renaming read-only file must fail");
    assert!(
        ro_del.exists(),
        "read-only file must remain after rejected delete"
    );
    assert!(
        ro_ren.exists(),
        "read-only file must remain after rejected rename"
    );
    assert!(!dir.path().join("moved.txt").exists());
    for entry in fs::read_dir(dir.path()).expect("read_dir").flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        assert!(
            !name.contains(".agy-bak-"),
            "must not leak backup file: {name}"
        );
    }
}

#[tokio::test]
async fn rollback_on_verify_fail_restores_all_operations_and_keeps_changes_on_pass() {
    let dir = TestDir::new("verify-rollback");
    let mod_path = dir.path().join("mod.txt");
    let utf16_path = dir.path().join("utf16.txt");
    let del_path = dir.path().join("del.txt");
    let ren_src = dir.path().join("ren_src.txt");
    let ren_dst = dir.path().join("ren_dst.txt");
    let ov_src = dir.path().join("ov_src.txt");
    let ov_dst = dir.path().join("ov_dst.txt");
    let new_path = dir.path().join("deep").join("sub").join("new.txt");

    let orig_utf16 = encode_text_buffer("orig-utf16\r\n", DetectedEncoding::Utf16Le, true);
    fs::write(&mod_path, "orig-mod\n").expect("write mod");
    fs::write(&utf16_path, &orig_utf16).expect("write utf16");
    fs::write(&del_path, "orig-del\n").expect("write del");
    fs::write(&ren_src, "orig-ren\n").expect("write ren_src");
    fs::write(&ov_src, "orig-ov-src\n").expect("write ov_src");
    fs::write(&ov_dst, "orig-ov-dst\n").expect("write ov_dst");

    // 1. Invalid rollback_on_verify_fail values (including string "true") rejected in Phase 0
    for bad in [json!("not-a-bool"), json!("true")] {
        let invalid_flag = run_apply_edits(
            json!({
                "rollback_on_verify_fail": bad,
                "edits": [{ "path": "mod.txt", "hunks": [{ "target": "orig-mod", "replacement": "x" }] }]
            }),
            dir.path(),
            default_cfg(),
        )
        .await;
        assert!(invalid_flag.is_error);
        assert!(
            invalid_flag
                .text
                .contains("'rollback_on_verify_fail' must be a boolean"),
            "unexpected error for {bad}: {}",
            invalid_flag.text
        );
    }

    let make_edits = || {
        json!([
            { "path": "mod.txt", "hunks": [{ "target": "orig-mod", "replacement": "new-mod" }] },
            { "path": "utf16.txt", "hunks": [{ "target": "orig-utf16", "replacement": "new-utf16" }] },
            { "path": "deep/sub/new.txt", "create": "brand-new\n" },
            { "path": "del.txt", "delete": true },
            { "path": "ren_src.txt", "rename_to": "ren_dst.txt", "hunks": [{ "target": "orig-ren", "replacement": "moved-ren" }] },
            { "path": "ov_src.txt", "rename_to": "ov_dst.txt", "overwrite": true }
        ])
    };

    let fail_cmd = if find_windows_git_bash().is_none() {
        "echo verify-check-failed 1>&2 & exit /b 1"
    } else {
        "echo verify-check-failed >&2; exit 1"
    };

    // 2. Verify failure with rollback_on_verify_fail: true atomically rolls back every operation
    let failed = run_apply_edits(
        json!({
            "edits": make_edits(),
            "verify": fail_cmd,
            "rollback_on_verify_fail": true
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        failed.is_error,
        "expected error on rolled-back verify fail: {}",
        failed.text
    );
    assert!(
        failed
            .text
            .contains("Verify failed — rolled back 6 file(s) to pre-edit state."),
        "missing rollback summary: {}",
        failed.text
    );
    assert!(failed.text.contains("Verify [FAIL"));
    assert!(failed.text.contains("verify-check-failed"));

    assert_eq!(fs::read_to_string(&mod_path).expect("mod"), "orig-mod\n");
    assert_eq!(fs::read(&utf16_path).expect("utf16"), orig_utf16);
    assert_eq!(fs::read_to_string(&del_path).expect("del"), "orig-del\n");
    assert_eq!(fs::read_to_string(&ren_src).expect("ren_src"), "orig-ren\n");
    assert!(!ren_dst.exists(), "renamed destination should be removed");
    assert_eq!(
        fs::read_to_string(&ov_src).expect("ov_src"),
        "orig-ov-src\n"
    );
    assert_eq!(
        fs::read_to_string(&ov_dst).expect("ov_dst"),
        "orig-ov-dst\n"
    );
    assert!(!new_path.exists(), "created file should be removed");
    assert!(
        !dir.path().join("deep").join("sub").exists(),
        "created nested subdir should be removed"
    );
    assert!(
        !dir.path().join("deep").exists(),
        "created top subdir should be removed"
    );
    for entry in fs::read_dir(dir.path()).expect("read_dir").flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        assert!(
            !name.contains(".agy-tmp-")
                && !name.contains(".agy-bak-")
                && !name.contains(".agy-rb-"),
            "stray temp/backup file left behind: {name}"
        );
    }

    // 3. Verify pass with rollback_on_verify_fail: true keeps all edits on disk
    let passed = run_apply_edits(
        json!({
            "edits": make_edits(),
            "verify": "echo verify-passed",
            "rollback_on_verify_fail": true
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!passed.is_error, "expected pass: {}", passed.text);
    assert!(passed.text.contains("Verify [PASS"));
    assert_eq!(fs::read_to_string(&mod_path).expect("mod"), "new-mod\n");
    assert_eq!(
        fs::read(&utf16_path).expect("utf16"),
        encode_text_buffer("new-utf16\r\n", DetectedEncoding::Utf16Le, true)
    );
    assert!(!del_path.exists());
    assert!(!ren_src.exists());
    assert_eq!(
        fs::read_to_string(&ren_dst).expect("ren_dst"),
        "moved-ren\n"
    );
    assert!(!ov_src.exists());
    assert_eq!(
        fs::read_to_string(&ov_dst).expect("ov_dst"),
        "orig-ov-src\n"
    );
    assert_eq!(fs::read_to_string(&new_path).expect("new"), "brand-new\n");
}

#[tokio::test]
async fn clean_verify_rollback_does_not_report_created_paths() {
    let dir = TestDir::new("verify-rollback-mutation-set");
    let (out, mutation) = run_apply_edits_with_services_and_mutation(
        &mut json!({
            "edits": [{ "path": "new.txt", "create": "hello\n" }],
            "verify": "exit 1",
            "rollback_on_verify_fail": true
        }),
        dir.path(),
        default_cfg(),
        None,
        crate::EditServices::default(),
    )
    .await;

    assert!(out.is_error, "verify failure should be reported");
    assert_eq!(mutation.effects, crate::EditEffects::None);
    assert_eq!(mutation.rollback, crate::RollbackState::Completed);
    assert!(mutation.changed_paths.is_empty());
    assert!(mutation.created_paths.is_empty());
    assert!(!dir.path().join("new.txt").exists());
}

#[test]
fn cas_rejects_same_size_tampering_with_restored_aged_fresh_and_future_mtimes() {
    use std::fs::OpenOptions;
    use std::time::{Duration, SystemTime};

    fn set_file_mtime(path: &Path, mtime: SystemTime) {
        let f = OpenOptions::new().write(true).open(path).expect("open");
        f.set_modified(mtime).expect("set_modified");
    }

    let dir = TestDir::new("cas-fast-window");

    // 1. An aged file must detect an in-place rewrite even after restoring mtime.
    let aged = dir.path().join("aged.txt");
    let write_started = SystemTime::now();
    fs::write(&aged, "alpha\n").expect("write aged");
    let old_mtime = write_started
        .checked_sub(Duration::from_secs(10))
        .expect("old mtime");
    set_file_mtime(&aged, old_mtime);

    let args_aged = json!({
        "edits": [{
            "path": "aged.txt",
            "hunks": [{ "target": "alpha", "replacement": "delta" }]
        }]
    });
    let batch = prepare_batch_entries(&args_aged, dir.path(), default_cfg()).expect("prepare");
    let (plans, errors) =
        plan_batch_entries(&batch.all_entries, Default::default(), &Default::default());
    assert!(errors.is_empty());
    assert_eq!(plans.len(), 1);

    let ok_res = verify_plans_unchanged_on_disk(plans.clone(), &Default::default());
    assert!(
        ok_res.distinct_messages().is_empty(),
        "untouched aged file must pass CAS"
    );
    assert_eq!(ok_res.fresh_plans.len(), 1);
    assert_eq!(ok_res.failures.len(), 0);

    // Model a same-tick rewrite: all observed metadata matches, but the planned
    // bytes differ. Do not rely on Windows scheduling both writes in one tick.
    let mut collision = plans.clone();
    let crate::types::DiskSnapshot::RegularFile {
        bytes,
        meta: Some(meta),
    } = &mut collision[0].source
    else {
        panic!("expected a regular file snapshot");
    };
    meta.captured_at = write_started;
    bytes[0] = b'X';
    let collision_res = verify_plans_unchanged_on_disk(collision, &Default::default());
    assert!(collision_res.fresh_plans.is_empty());
    assert_eq!(collision_res.failures.len(), 1);

    // Normal external same-size overwrite updates mtime -> must be caught immediately.
    fs::write(&aged, "omega\n").expect("external write aged");
    let stale_res = verify_plans_unchanged_on_disk(plans.clone(), &Default::default());
    assert!(stale_res.fresh_plans.is_empty());
    assert_eq!(stale_res.failures.len(), 1);
    assert_eq!(stale_res.distinct_messages().len(), 1);
    assert!(
        stale_res.failures[0]
            .message
            .contains("changed on disk since planning")
    );

    set_file_mtime(&aged, old_mtime);
    let restored = fs::metadata(&aged).expect("restored metadata");
    let planned = plans[0].source.meta().expect("planned metadata");
    assert_eq!(restored.len(), planned.len);
    assert_eq!(restored.modified().ok(), planned.modified);
    let restored_res = verify_plans_unchanged_on_disk(plans, &Default::default());
    assert!(restored_res.fresh_plans.is_empty());
    assert_eq!(restored_res.failures.len(), 1);
    assert!(
        restored_res.failures[0]
            .message
            .contains("changed on disk since planning")
    );

    // 2. Fresh file (< 2s safety window): same-size tampering with IDENTICAL restored mtime
    //    MUST still be caught by the full-byte fallback!
    let fresh = dir.path().join("fresh.txt");
    fs::write(&fresh, "alpha\n").expect("write fresh");
    let orig_mtime = fs::metadata(&fresh)
        .expect("meta fresh")
        .modified()
        .expect("mtime fresh");

    let args_fresh = json!({
        "edits": [{
            "path": "fresh.txt",
            "hunks": [{ "target": "alpha", "replacement": "delta" }]
        }]
    });
    let batch = prepare_batch_entries(&args_fresh, dir.path(), default_cfg()).expect("prepare");
    let (plans, errors) =
        plan_batch_entries(&batch.all_entries, Default::default(), &Default::default());
    assert!(errors.is_empty());
    assert_eq!(plans.len(), 1);

    // Same-length overwrite AND explicitly restore exact original mtime to simulate
    // a coarse-clock / same-second silent overwrite within the 2s window.
    fs::write(&fresh, "beta!\n").expect("tamper fresh");
    set_file_mtime(&fresh, orig_mtime);

    let caught_res = verify_plans_unchanged_on_disk(plans, &Default::default());
    assert!(
        caught_res.fresh_plans.is_empty(),
        "same-size tampering within 2s safety window must NOT slip past CAS"
    );
    assert_eq!(caught_res.failures.len(), 1);
    assert_eq!(caught_res.distinct_messages().len(), 1);
    assert!(
        caught_res.failures[0]
            .message
            .contains("changed on disk since planning")
    );

    // 3. Future mtime (clock skew): same-size tampering with identical restored future mtime
    //    MUST fall back conservatively to full-byte comparison and be caught.
    let future = dir.path().join("future.txt");
    fs::write(&future, "alpha\n").expect("write future");
    let future_mtime = SystemTime::now() + Duration::from_secs(60);
    set_file_mtime(&future, future_mtime);

    let args_future = json!({
        "edits": [{
            "path": "future.txt",
            "hunks": [{ "target": "alpha", "replacement": "delta" }]
        }]
    });
    let batch = prepare_batch_entries(&args_future, dir.path(), default_cfg()).expect("prepare");
    let (plans, errors) =
        plan_batch_entries(&batch.all_entries, Default::default(), &Default::default());
    assert!(errors.is_empty());

    fs::write(&future, "gamma\n").expect("tamper future");
    set_file_mtime(&future, future_mtime);

    let skew_res = verify_plans_unchanged_on_disk(plans, &Default::default());
    assert!(
        skew_res.fresh_plans.is_empty(),
        "future mtime must fall back to byte comparison"
    );
    assert_eq!(skew_res.failures.len(), 1);
    assert_eq!(skew_res.distinct_messages().len(), 1);
    assert!(
        skew_res.failures[0]
            .message
            .contains("changed on disk since planning")
    );
}

#[test]
fn cas_fast_window_requires_matching_handle_stamps_and_falls_back_when_unavailable() {
    use crate::types::{DiskSnapshot, PlanOp};
    use agyrs_core::workspace::FileChangeStamp;
    use std::time::SystemTime;

    let dir = TestDir::new("cas-stamp");
    let write_aged = |name: &str, body: &str| {
        let path = dir.path().join(name);
        fs::write(&path, body).expect("write");
        fs::File::options()
            .write(true)
            .open(path)
            .expect("open")
            .set_modified(SystemTime::UNIX_EPOCH)
            .expect("restore aged mtime");
    };
    for name in ["edit", "replace", "delete", "dst"] {
        write_aged(name, "alpha");
    }
    write_aged("src", "other");
    let args = json!({"edits": [
        {"path": "edit", "target": "alpha", "replacement": "delta"},
        {"path": "replace", "create": "delta", "overwrite": true},
        {"path": "delete", "delete": true},
        {"path": "src", "rename_to": "dst", "overwrite": true}
    ]});
    let batch = prepare_batch_entries(&args, dir.path(), default_cfg()).expect("prepare");
    let (plans, errors) =
        plan_batch_entries(&batch.all_entries, Default::default(), &Default::default());
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(plans.len(), 4);
    for plan in &plans {
        let stamp = plan.source.meta().expect("source metadata").stamp;
        assert_ne!(stamp, FileChangeStamp::default());
        let file = fs::File::open(&plan.write_target_path).expect("open source");
        assert_eq!(stamp, FileChangeStamp::capture(&file));
        if let PlanOp::MoveRename(dest) = &plan.op {
            let destination = dest.snapshot.meta().expect("destination metadata");
            assert_ne!(destination.stamp, FileChangeStamp::default());
            assert_ne!(destination.stamp, stamp);
        }
    }
    let verify = |plans| verify_plans_unchanged_on_disk(plans, &Default::default());
    assert_eq!(verify(plans.clone()).fresh_plans.len(), 4);

    // Replace real entries with equal length and mtime. A new file ID is observable
    // even when two writes land in the same clock tick and the bytes are identical.
    for name in ["edit", "replace", "delete", "dst"] {
        write_aged("staged", if name == "replace" { "omega" } else { "alpha" });
        crate::commit::fs_ops::rename_with_retry(
            &dir.path().join("staged"),
            &dir.path().join(name),
        )
        .expect("replace with aged sibling");
    }
    assert_eq!(verify(plans.clone()).failures.len(), 4);

    // Metadata-only snapshots still require an exact byte comparison.
    let clear_stamp = |snapshot: &mut DiskSnapshot| {
        let DiskSnapshot::RegularFile {
            meta: Some(meta), ..
        } = snapshot
        else {
            panic!("expected regular-file snapshot");
        };
        meta.stamp = FileChangeStamp::default();
    };
    let mut unstamped = plans;
    for plan in &mut unstamped {
        clear_stamp(&mut plan.source);
        if let PlanOp::MoveRename(dest) = &mut plan.op {
            clear_stamp(&mut dest.snapshot);
        }
    }
    let missing_source = verify(unstamped.clone());
    assert_eq!(missing_source.fresh_plans.len(), 3);
    assert!(
        missing_source.failures[0]
            .message
            .contains("replace changed on disk since planning")
    );
    write_aged("replace", "alpha");
    write_aged("dst", "omega");
    let missing = verify(unstamped);
    assert_eq!(missing.failures.len(), 1);
    assert!(
        missing.failures[0]
            .message
            .contains("dst changed on disk since planning")
    );
}

#[test]
fn cas_attributes_rename_conflicts_to_the_changed_side() {
    let dir = TestDir::new("cas-rename-paths");
    let root = dir.path();
    for name in ["Makefile backup", "source", "dest", "incoming"] {
        fs::write(root.join(name), "original").unwrap();
    }
    let args = json!({"edits":[
        {"path":"Makefile backup", "rename_to":"Makefile"},
        {"path":"ok", "create":"ok"},
        {"path":"source", "rename_to":"dest", "overwrite":true},
        {"path":"incoming", "rename_to":"Makefile backup"}
    ]});
    let batch = prepare_batch_entries(&args, root, default_cfg()).unwrap();
    let (plans, errors) =
        plan_batch_entries(&batch.all_entries, Default::default(), &Default::default());
    assert!(errors.is_empty(), "{errors:?}");

    // The first source starts with the destination plus a space.
    fs::write(root.join("Makefile backup"), "external source").unwrap();
    fs::write(root.join("dest"), "external destination").unwrap();
    let checked = verify_plans_unchanged_on_disk(plans, &Default::default());
    assert_eq!(checked.fresh_plans.len(), 1);
    assert_eq!(checked.fresh_plans[0].request_indices, [1]);
    assert_eq!(checked.failures.len(), 3);
    let source = &checked.failures[0];
    assert_eq!(source.request_indices, [0]);
    assert_eq!(source.rel_path.as_deref(), Some("Makefile backup"));
    let destination = &checked.failures[1];
    assert_eq!(destination.request_indices, [2]);
    assert_eq!(destination.rel_path.as_deref(), Some("dest"));
    let dependent = &checked.failures[2];
    assert_eq!(dependent.request_indices, [3]);
    assert_eq!(dependent.rel_path.as_deref(), Some("Makefile backup"));
    assert!(dependent.message.contains("not vacated"), "{dependent:?}");
}

#[tokio::test]
async fn sig_impact_reuses_ast_cache_in_parallel_and_verify_pass_preserves_warm_cache() {
    use crate::{EditServices, run_apply_edits_with_services};
    use agyrs_core::workspace::{FileFingerprint, WorkspaceEngine};
    use agyrs_core::{AstAnalyzer, OutlineSymbol, SyntaxCheckReport};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingExportAstAnalyzer {
        extract_calls: Arc<AtomicUsize>,
    }

    impl AstAnalyzer for CountingExportAstAnalyzer {
        fn is_supported_path(&self, path: &Path) -> bool {
            path.extension().and_then(|e| e.to_str()) == Some("rs")
        }

        fn extract_symbols(&self, _path: &Path, lines: &[&str]) -> Vec<OutlineSymbol> {
            self.extract_calls.fetch_add(1, Ordering::SeqCst);
            let mut out = Vec::new();
            for (idx, line) in lines.iter().enumerate() {
                let trimmed = line.trim();
                if let Some(rest) = trimmed.strip_prefix("pub fn ")
                    && let Some(name) = rest.split('(').next()
                {
                    out.push(OutlineSymbol {
                        name: name.trim().to_string(),
                        kind: "fn".to_string(),
                        start_line: idx + 1,
                        end_line: idx + 1,
                        decl_line: idx + 1,
                        exported: true,
                        inline_test: false,
                        name_position: None,
                        detail: None,
                        fields: Vec::new(),
                        children: Vec::new(),
                    });
                }
            }
            out
        }

        fn check_syntax(&self, path: &Path, _source: &str) -> SyntaxCheckReport {
            if self.is_supported_path(path) {
                SyntaxCheckReport {
                    supported: true,
                    issues: Vec::new(),
                }
            } else {
                SyntaxCheckReport::unsupported()
            }
        }
    }

    let dir = TestDir::new("sig-cache-parallel");
    let engine: &'static WorkspaceEngine = Box::leak(Box::new(WorkspaceEngine::new_default()));
    let mut cfg = default_cfg();
    cfg.workspace_engine = Some(engine);

    let extract_calls = Arc::new(AtomicUsize::new(0));
    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(CountingExportAstAnalyzer {
        extract_calls: Arc::clone(&extract_calls),
    });

    // 5 files >= 4 exercises parallel Phase 0, parallel boundary check, parallel sig_impact,
    // and parallel diff generation while preserving deterministic output ordering.
    let mut edits = Vec::new();
    let mut paths = Vec::new();
    for i in 0..5 {
        let name = format!("f{i}.rs");
        let file = dir.path().join(&name);
        let src = format!("pub fn api_{i}(a: i32) -> i32 {{\n    a\n}}\n");
        fs::write(&file, &src).expect("write rs");
        let fp = FileFingerprint::from_path(&file).expect("fp");
        let pre_syms = vec![OutlineSymbol {
            name: format!("api_{i}"),
            kind: "fn".to_string(),
            start_line: 1,
            end_line: 1,
            decl_line: 1,
            exported: true,
            inline_test: false,
            name_position: None,
            detail: None,
            fields: Vec::new(),
            children: Vec::new(),
        }];
        engine
            .ast_cache()
            .put_outline(&file, fp, Arc::from(src.as_str()), Arc::from(pre_syms));
        let hit = engine
            .ast_cache()
            .get_outline(&file, fp)
            .expect("pre-edit outline");
        assert_eq!(hit.source_text.as_ref(), src);
        paths.push(file);
        edits.push(json!({
            "path": name,
            "target": "a: i32",
            "replacement": "a: i64"
        }));
    }

    let passed = run_apply_edits_with_services(
        json!({
            "edits": edits,
            "show_diff": true,
            "verify": "echo verify-ok",
            "rollback_on_verify_fail": true
        }),
        dir.path(),
        cfg,
        Some(Arc::clone(&analyzer)),
        EditServices::default(),
    )
    .await;

    assert!(!passed.is_error, "expected pass: {}", passed.text);
    assert!(passed.text.contains("Verify [PASS"), "{}", passed.text);
    assert!(
        passed
            .text
            .contains("[api-impact: 5 exported symbol(s) changed/removed:"),
        "missing api-impact summary: {}",
        passed.text
    );
    // Deterministic ordering across parallel Rayon workers (first 4 displayed in input order).
    let pos0 = passed.text.find("f0.rs:api_0").expect("f0 in api-impact");
    let pos1 = passed.text.find("f1.rs:api_1").expect("f1 in api-impact");
    let pos2 = passed.text.find("f2.rs:api_2").expect("f2 in api-impact");
    let pos3 = passed.text.find("f3.rs:api_3").expect("f3 in api-impact");
    assert!(
        pos0 < pos1 && pos1 < pos2 && pos2 < pos3,
        "api-impact entries must preserve input order: {}",
        passed.text
    );
    // Pre-edit symbols came from ast_cache (0 old parses); only the 5 new texts were parsed.
    assert_eq!(
        extract_calls.load(Ordering::SeqCst),
        5,
        "pre-edit symbols should be reused from ast_cache without re-parsing old text"
    );

    // Post-edit writes invalidate pre-edit entries safely without unlocked cache poisoning.
    // Re-warming post-edit entries simulates subsequent reads; verifying rollback evicts them.
    for file in &paths {
        let fp = FileFingerprint::from_path(file).expect("post fp");
        let text = fs::read_to_string(file).expect("read post");
        engine
            .ast_cache()
            .put_outline(file, fp, Arc::from(text.as_str()), Arc::from([]));
        let hit = engine
            .ast_cache()
            .get_outline(file, fp)
            .expect("post-edit outline");
        assert_eq!(hit.source_text.as_ref(), text);
    }
    let warm_bytes_with_five = engine.ast_cache().approx_bytes();
    assert!(warm_bytes_with_five > 0);

    // Now verify FAILS with rollback_on_verify_fail: true -> must roll back AND invalidate cache!
    let fail_cmd = "echo verify-fail 1>&2 & exit /b 1";

    let failed = run_apply_edits_with_services(
        json!({
            "edits": [{
                "path": "f0.rs",
                "target": "a: i64",
                "replacement": "a: u128"
            }],
            "verify": fail_cmd,
            "rollback_on_verify_fail": true
        }),
        dir.path(),
        cfg,
        Some(analyzer),
        EditServices::default(),
    )
    .await;
    assert!(failed.is_error, "expected rollback error: {}", failed.text);
    assert!(
        fs::read_to_string(&paths[0])
            .expect("read f0")
            .contains("a: i64"),
        "f0.rs should be rolled back"
    );
    assert!(
        engine.ast_cache().approx_bytes() < warm_bytes_with_five,
        "actual rollback must evict rolled-back f0.rs entry from ast_cache"
    );
}

#[test]
fn rollback_reports_non_empty_created_dir_and_preserves_bystander_file() {
    use crate::render::format::format_write_failure_text;

    let dir = TestDir::new("rollback-nonempty-dir");
    let nested_dir = dir.path().join("nested");
    let new_path = nested_dir.join("new.txt");
    let bystander_path = nested_dir.join("bystander.txt");
    let fail_path = dir.path().join("zzz_fail.txt");

    // Put both files in `create` mode so `nested/new.txt` commits first in `create_order`
    // and genuinely creates `nested/` before `zzz_fail.txt` fails.
    let args = json!({
        "edits": [
            { "path": "nested/new.txt", "create": "brand-new\n" },
            { "path": "zzz_fail.txt", "create": "will-fail\n" }
        ]
    });
    let batch = prepare_batch_entries(&args, dir.path(), default_cfg()).expect("prepare");
    let (plans, errors) =
        plan_batch_entries(&batch.all_entries, Default::default(), &Default::default());
    assert!(errors.is_empty(), "plan errors: {errors:?}");

    // Place a bystander file into the newly created directory right before the second create fails.
    let err = commit_planned_writes_with_hook(&plans, |target| {
        if target
            .file_name()
            .is_some_and(|n| n.to_string_lossy() == "zzz_fail.txt")
        {
            assert!(
                nested_dir.is_dir() && new_path.is_file(),
                "nested/new.txt must have committed before zzz_fail.txt hook runs"
            );
            fs::write(&bystander_path, "keep-me\n").expect("write bystander");
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "injected disk write failure",
            ))
        } else {
            Ok(())
        }
    })
    .expect_err("expected injected failure");

    assert!(
        !new_path.exists() && !fail_path.exists(),
        "created file should still be removed during rollback"
    );
    assert!(nested_dir.is_dir(), "non-empty created dir must remain");
    assert_eq!(
        fs::read_to_string(&bystander_path).expect("read bystander"),
        "keep-me\n"
    );
    assert!(
        err.rollback_failures
            .iter()
            .any(|f| f.path.contains("nested") && !f.reason.trim().is_empty()),
        "expected rollback failure naming nested dir and OS reason, got: {:?}",
        err.rollback_failures
    );
    let rendered = format_write_failure_text(&err, 8_192);
    assert!(
        rendered.contains("[effects: unknown") && rendered.contains("nested"),
        "rendered failure must expose unknown effects and residual dir: {rendered}"
    );
}

#[tokio::test]
async fn rollback_on_verify_fail_reports_unknown_when_created_dir_has_bystander_file() {
    let dir = TestDir::new("verify-rollback-nonempty-dir");
    let created_dir = dir.path().join("created_dir");
    let bystander = created_dir.join("bystander.txt");
    let verify_cmd = if find_windows_git_bash().is_none() {
        "echo keep-me> created_dir\\bystander.txt & exit /b 1"
    } else {
        "printf 'keep-me\\n' > created_dir/bystander.txt && exit 1"
    };

    let out = run_apply_edits(
        json!({
            "edits": [{ "path": "created_dir/new.txt", "create": "hello\n" }],
            "verify": verify_cmd,
            "rollback_on_verify_fail": true
        }),
        dir.path(),
        default_cfg(),
    )
    .await;

    assert!(
        out.is_error,
        "incomplete verify rollback must error: {}",
        out.text
    );
    assert_eq!(
        fs::read_to_string(&bystander)
            .expect("bystander file must stay intact")
            .trim(),
        "keep-me"
    );
    let state = out.structured_content.as_ref().expect("structured state");
    assert_eq!(state["effects"], "unknown");
    assert_eq!(state["verify_status"], "failed");
    assert!(
        out.text.contains("[effects: unknown") && out.text.contains("created_dir"),
        "output must report unknown effects and created_dir: {}",
        out.text
    );

    // A clean rollback removes the created directory and reports no effects.
    let clean_dir = TestDir::new("verify-rollback-clean-state");
    let clean_rb = run_apply_edits(
        json!({
            "edits": [{ "path": "clean_dir/new.txt", "create": "hello\n" }],
            "verify": "exit 1",
            "rollback_on_verify_fail": true
        }),
        clean_dir.path(),
        default_cfg(),
    )
    .await;
    assert!(clean_rb.is_error);
    assert!(!clean_dir.path().join("clean_dir").exists());
    assert_eq!(
        clean_rb.structured_content.as_ref().expect("state")["effects"],
        "none"
    );
}

#[tokio::test]
async fn rollback_on_verify_fail_false_keeps_created_file_after_failed_check() {
    let keep_dir = TestDir::new("verify-keep-state");
    let kept = run_apply_edits(
        json!({
            "edits": [{ "path": "keep_dir/new.txt", "create": "hello\n" }],
            "verify": "exit 1",
            "rollback_on_verify_fail": false
        }),
        keep_dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!kept.is_error, "{}", kept.text);
    assert!(keep_dir.path().join("keep_dir/new.txt").is_file());
    let state = kept.structured_content.as_ref().expect("structured state");
    assert_eq!(state["effects"], "applied");
    assert_eq!(state["verify_status"], "failed");
}

#[cfg(windows)]
#[tokio::test]
async fn deleting_hardlinked_file_is_rejected_before_checkpoint_can_lose_identity() {
    let dir = TestDir::new("delete-hardlink-refused");
    let target = dir.path().join("target.txt");
    let alias = dir.path().join("alias.txt");
    fs::write(&target, b"shared body").expect("seed target");
    fs::hard_link(&target, &alias).expect("create alias");
    let before = crate::commit::fs_ops::query_file_identity(&target, false)
        .expect("query target identity")
        .expect("target file identity");
    assert_eq!(before.n_links, 2);

    let out = run_apply_edits(
        json!({"edits": [{"path": "target.txt", "delete": true}]}),
        dir.path(),
        default_cfg(),
    )
    .await;

    assert!(out.is_error, "{}", out.text);
    assert!(
        out.text
            .contains("cannot recreate this directory entry with its original file identity"),
        "{}",
        out.text
    );
    assert_eq!(
        out.structured_content.as_ref().expect("state")["effects"],
        "none"
    );
    assert_eq!(fs::read(&target).expect("target retained"), b"shared body");
    assert_eq!(fs::read(&alias).expect("alias retained"), b"shared body");
    assert_eq!(
        crate::commit::fs_ops::query_file_identity(&target, false)
            .expect("query target after rejection"),
        Some(before)
    );
}

#[test]
fn publish_exclusive_new_file_fallback_does_not_delete_existing_target() {
    use crate::commit::transaction::publish_exclusive_new_file_with_link;

    let dir = TestDir::new("exclusive-fallback-preserve");
    let existing = dir.path().join("existing.txt");
    let existing_bytes = b"keep-existing-content\r\n";
    fs::write(&existing, existing_bytes).expect("seed existing target");

    let tmp_existing = dir.path().join("staged-existing.tmp");
    fs::write(&tmp_existing, b"new-content\n").expect("seed staged temp");
    let err = publish_exclusive_new_file_with_link(
        &tmp_existing,
        &existing,
        b"new-content\n",
        None,
        |_src, _dst| {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "simulated unsupported hard_link",
            ))
        },
    )
    .expect_err("fallback must reject existing target");
    assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
    assert!(
        !tmp_existing.exists(),
        "staged temp file must be cleaned on fallback error"
    );
    assert_eq!(
        fs::read(&existing).expect("existing target must remain intact"),
        existing_bytes
    );

    let fresh = dir.path().join("fresh.txt");
    let tmp_fresh = dir.path().join("staged-fresh.tmp");
    let fresh_bytes = b"fresh-content\r\n";
    fs::write(&tmp_fresh, fresh_bytes).expect("seed fresh temp");
    let extra = publish_exclusive_new_file_with_link(
        &tmp_fresh,
        &fresh,
        fresh_bytes,
        None,
        |_src, _dst| {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "simulated unsupported hard_link",
            ))
        },
    )
    .expect("fallback create_new should succeed for absent target");
    assert!(extra.is_none());
    assert!(!tmp_fresh.exists());
    assert_eq!(fs::read(&fresh).expect("read fresh"), fresh_bytes);
}

#[test]
fn exclusive_publication_retries_sharing_but_falls_back_immediately_on_invalid_flags() {
    use crate::commit::transaction::publish_exclusive_new_file_with_link;

    let dir = TestDir::new("exclusive-link-retry");
    let tmp = dir.path().join("staged.tmp");
    let target = dir.path().join("target.txt");
    fs::write(&tmp, b"staged").expect("stage");
    let mut attempts = 0;
    let extra = publish_exclusive_new_file_with_link(&tmp, &target, b"staged", None, |src, dst| {
        attempts += 1;
        if attempts == 1 {
            return Err(io::Error::from_raw_os_error(32));
        }
        fs::hard_link(src, dst)
    })
    .expect("retry hard_link");
    assert_eq!(attempts, 2);
    assert!(extra.is_none() && !tmp.exists());
    assert_eq!(fs::read(&target).expect("published"), b"staged");

    let fallback = dir.path().join("fallback.txt");
    fs::write(&tmp, b"fallback").expect("stage fallback");
    let mut attempts = 0;
    publish_exclusive_new_file_with_link(&tmp, &fallback, b"fallback", None, |_, _| {
        attempts += 1;
        Err(io::Error::from_raw_os_error(1004)) // ERROR_INVALID_FLAGS
    })
    .expect("exclusive fallback");
    assert_eq!(attempts, 1);
    assert!(!tmp.exists());
    assert_eq!(fs::read(fallback).expect("fallback"), b"fallback");
}

#[test]
fn cancelled_hardlink_retry_cleans_staging_without_fallback_creation() {
    use crate::commit::transaction::publish_exclusive_new_file_with_link;
    use tokio_util::sync::CancellationToken;

    let dir = TestDir::new("exclusive-link-cancel");
    let tmp = dir.path().join("staged.tmp");
    let target = dir.path().join("target.txt");
    fs::write(&tmp, b"staged").expect("stage");
    let cancel = CancellationToken::new();
    let err =
        publish_exclusive_new_file_with_link(&tmp, &target, b"staged", Some(&cancel), |_, _| {
            cancel.cancel();
            Err(io::Error::from_raw_os_error(32))
        })
        .expect_err("cancel link retry");
    assert_eq!(err.kind(), io::ErrorKind::Interrupted);
    assert!(!tmp.exists() && !target.exists());
}

#[test]
fn partial_commit_rollback_failure_invalidates_workspace_ast_cache() {
    use agyrs_core::workspace::{FileFingerprint, WorkspaceEngine};
    use std::sync::Arc;

    let dir = TestDir::new("unknown-effects-cache-invalidation");
    let nested_dir = dir.path().join("nested");
    let bystander_path = nested_dir.join("bystander.txt");
    let keep_path = dir.path().join("keep.rs");
    let fail_path = dir.path().join("zzz_fail.rs");
    let keep_src = "pub fn keep() -> i32 { 1 }\n";
    let fail_src = "pub fn fail() -> i32 { 2 }\n";
    fs::write(&keep_path, keep_src).expect("seed keep.rs");
    fs::write(&fail_path, fail_src).expect("seed zzz_fail.rs");

    let engine: &'static WorkspaceEngine = Box::leak(Box::new(WorkspaceEngine::new_default()));
    for (path, src) in [(&keep_path, keep_src), (&fail_path, fail_src)] {
        let fp = FileFingerprint::from_path(path).expect("fp");
        engine
            .ast_cache()
            .put_outline(path, fp, Arc::from(src), Arc::from([]));
        let hit = engine
            .ast_cache()
            .get_outline(path, fp)
            .expect("pre-rollback outline");
        assert_eq!(hit.source_text.as_ref(), src);
    }
    assert!(engine.ast_cache().approx_bytes() > 0);

    let args = json!({
        "edits": [
            { "path": "keep.rs", "rename_to": "nested/moved.rs" },
            { "path": "zzz_fail.rs", "hunks": [{ "target": "{ 2 }", "replacement": "{ 20 }" }] }
        ]
    });
    let batch = prepare_batch_entries(&args, dir.path(), default_cfg()).expect("prepare");
    let (plans, errors) =
        plan_batch_entries(&batch.all_entries, Default::default(), &Default::default());
    assert!(errors.is_empty(), "plan errors: {errors:?}");

    let commit_err = commit_planned_writes_with_hook(&plans, |target| {
        if target
            .file_name()
            .is_some_and(|n| n.to_string_lossy() == "zzz_fail.rs")
        {
            fs::write(&bystander_path, "keep-me\n").expect("write bystander");
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "injected disk write failure",
            ))
        } else {
            Ok(())
        }
    })
    .expect_err("expected injected failure");
    assert!(
        !commit_err.rollback_failures.is_empty(),
        "expected incomplete rollback failure"
    );

    let out = crate::handle_commit_write_error(
        commit_err,
        &plans,
        Some(engine),
        &crate::lock_diagnostics::LockConflicts::default(),
        crate::types::VerifyStatus::NotRun,
        8_192,
    );
    assert!(out.is_error);
    let state = out.structured_content.as_ref().expect("structured state");
    assert_eq!(state["effects"], "unknown");
    assert_eq!(
        engine.ast_cache().approx_bytes(),
        0,
        "incomplete rollback (effects: unknown) must invalidate cached paths in WorkspaceEngine"
    );
}

#[tokio::test]
async fn apply_edits_cancels_while_waiting_for_file_lock_without_mutating_disk() {
    use crate::commit::file_lock::acquire_for_paths_with_timeout;
    use crate::{EditServices, run_apply_edits_with_services};
    use std::time::{Duration, Instant};
    use tokio_util::sync::CancellationToken;

    let dir = TestDir::new("apply-cancel-file-lock");
    let existing = dir.path().join("existing.txt");
    let created = dir.path().join("created.txt");
    fs::write(&existing, "v1\n").expect("seed existing");

    // Hold the sharded file lock slot for the target path before calling apply_edits.
    let lock_guard = acquire_for_paths_with_timeout(
        &[existing.as_path(), created.as_path()],
        Duration::from_secs(5),
    )
    .expect("acquire outer file lock");

    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    let trigger_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel_trigger.cancel();
    });

    let started = Instant::now();
    let out = tokio::time::timeout(
        Duration::from_secs(2),
        run_apply_edits_with_services(
            json!({
                "edits": [
                    { "path": "existing.txt", "hunks": [{ "target": "v1", "replacement": "v2" }] },
                    { "path": "created.txt", "create": "created content\n" }
                ]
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
    .expect("cancelled apply_edits must return promptly instead of waiting 10s lock timeout");
    let elapsed = started.elapsed();
    trigger_task.await.expect("cancel trigger task");

    assert!(elapsed < Duration::from_secs(2), "elapsed={elapsed:?}");
    assert!(out.is_error, "expected error output: {}", out.text);
    assert!(
        out.text.contains("[effects: none]"),
        "expected [effects: none] tag, got: {}",
        out.text
    );
    let state = out.structured_content.as_ref().expect("structured state");
    assert_eq!(state["effects"], "none");

    drop(lock_guard);
    assert_eq!(
        fs::read_to_string(&existing).expect("read existing"),
        "v1\n"
    );
    assert!(
        !created.exists(),
        "created file must not exist after pre-commit cancellation"
    );
}

fn snapshot_tree_and_dirs(
    root: &Path,
) -> (
    std::collections::BTreeMap<String, Vec<u8>>,
    std::collections::BTreeSet<String>,
    Vec<String>,
) {
    fn walk(
        base: &Path,
        dir: &Path,
        files: &mut std::collections::BTreeMap<String, Vec<u8>>,
        dirs: &mut std::collections::BTreeSet<String>,
        stray_artifacts: &mut Vec<String>,
    ) {
        let mut entries: Vec<_> = fs::read_dir(dir)
            .expect("read_dir")
            .map(|e| e.expect("dir entry"))
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            let rel = path
                .strip_prefix(base)
                .expect("under base")
                .to_string_lossy()
                .replace('\\', "/");
            if name.contains(".agy-tmp") || name.contains(".agy-bak") || name.contains(".agy-rb") {
                stray_artifacts.push(rel.clone());
            }
            let meta = fs::symlink_metadata(&path).expect("metadata");
            if meta.is_dir() {
                dirs.insert(rel);
                walk(base, &path, files, dirs, stray_artifacts);
            } else {
                files.insert(rel, fs::read(&path).expect("read file"));
            }
        }
    }

    let mut files = std::collections::BTreeMap::new();
    let mut dirs = std::collections::BTreeSet::new();
    let mut stray = Vec::new();
    walk(root, root, &mut files, &mut dirs, &mut stray);
    (files, dirs, stray)
}

#[test]
fn atomic_commit_fault_injection_covers_first_and_partial_writes_and_moves() {
    let dir = TestDir::new("rollback-boundaries");
    let root = dir.path();
    fs::write(root.join("a.txt"), "a").unwrap();
    fs::write(root.join("b.txt"), "b").unwrap();
    let initial = snapshot_tree_and_dirs(root);
    for (args, steps) in [
        (
            json!({"edits": [
                {"path": "c.txt", "create": "c"},
                {"path": "d.txt", "create": "d"}
            ]}),
            2,
        ),
        (
            json!({"edits": [
                {"path": "a.txt", "rename_to": "c.txt"},
                {"path": "b.txt", "rename_to": "d.txt"}
            ]}),
            4,
        ),
    ] {
        for inject_at in 0..steps {
            let batch = prepare_batch_entries(&args, root, default_cfg()).expect("prepare");
            let (plans, errors) =
                plan_batch_entries(&batch.all_entries, Default::default(), &Default::default());
            assert!(errors.is_empty(), "plan errors: {errors:?}");
            let mut step = 0;
            let err = commit_planned_writes_with_hook(&plans, |_| {
                if step == inject_at {
                    if step == steps - 1 {
                        // The first destination must already be visible before the second fails.
                        assert_ne!(root.join("c.txt").exists(), root.join("d.txt").exists());
                    }
                    return Err(io::Error::other("injected boundary fault"));
                }
                step += 1;
                Ok(())
            })
            .expect_err("expected injected failure");
            assert_eq!(err.primary_message, "injected boundary fault");
            assert!(err.rollback_failures.is_empty(), "rollback failed: {err}");
            assert_eq!(snapshot_tree_and_dirs(root), initial, "step {inject_at}");
        }
    }
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(64))]

    #[test]
    fn atomic_commit_fault_injection_rollback_restores_exact_initial_tree_and_leaves_no_temps(
        seed_mask in 0u8..32u8,
        nested_mask in 0u8..32u8,
        op_specs in proptest::collection::vec((0u8..5u8, 0usize..5usize, 0usize..5usize, proptest::prelude::any::<bool>(), "[a-z0-9]{1,8}"), 1..=5),
        fail_step_seed in 0usize..32usize,
    ) {
        use crate::types::PlanOp;

        let dir = TestDir::new("model-atomic-rollback");
        let root = dir.path();

        // 5 disjoint logical path slots (some flat, some nested) with mixed initial existence.
        let mut slot_paths: Vec<String> = Vec::with_capacity(5);
        for i in 0..5usize {
            let rel = if (nested_mask & (1 << i)) != 0 {
                format!("Dir_{i}/Sub/Item_{i}.txt")
            } else {
                format!("Item_{i}.txt")
            };
            if (seed_mask & (1 << i)) != 0 {
                let p = root.join(&rel);
                if let Some(parent) = p.parent() {
                    fs::create_dir_all(parent).expect("mkdir seed parent");
                }
                fs::write(&p, format!("init_{i}_v0\n")).expect("seed file");
            }
            slot_paths.push(rel);
        }

        // Build 1..=5 non-colliding operations over distinct source/destination slots.
        let mut used_slots = [false; 5];
        let mut edits = Vec::new();
        for (kind_sel, s1, s2, flag, tag) in op_specs {
            let src = s1 % 5;
            if used_slots[src] {
                continue;
            }
            let src_rel = &slot_paths[src];
            let src_exists = (seed_mask & (1 << src)) != 0;
            match kind_sel % 5 {
                0 if src_exists => {
                    used_slots[src] = true;
                    edits.push(json!({
                        "path": src_rel,
                        "hunks": [{ "target": format!("init_{src}_v0"), "replacement": format!("upd_{tag}") }]
                    }));
                }
                1 if !src_exists => {
                    used_slots[src] = true;
                    edits.push(json!({
                        "path": src_rel,
                        "create": format!("created_{tag}\n")
                    }));
                }
                2 if src_exists => {
                    used_slots[src] = true;
                    edits.push(json!({
                        "path": src_rel,
                        "delete": true
                    }));
                }
                3 if src_exists => {
                    let dst = if s2 % 5 == src { (src + 1) % 5 } else { s2 % 5 };
                    if used_slots[dst] {
                        continue;
                    }
                    let dst_exists = (seed_mask & (1 << dst)) != 0;
                    if dst_exists && !flag {
                        continue;
                    }
                    used_slots[src] = true;
                    used_slots[dst] = true;
                    let dst_rel = &slot_paths[dst];
                    let mut entry = json!({
                        "path": src_rel,
                        "rename_to": dst_rel,
                        "overwrite": dst_exists
                    });
                    if flag {
                        entry["hunks"] = json!([{ "target": format!("init_{src}_v0"), "replacement": format!("ren_{tag}") }]);
                    }
                    edits.push(entry);
                }
                4 if src_exists => {
                    used_slots[src] = true;
                    let lower_rel = if let Some((parent, name)) = src_rel.rsplit_once('/') {
                        format!("{parent}/{}", name.to_ascii_lowercase())
                    } else {
                        src_rel.to_ascii_lowercase()
                    };
                    let mut entry = json!({
                        "path": src_rel,
                        "rename_to": lower_rel
                    });
                    if flag {
                        entry["hunks"] = json!([{ "target": format!("init_{src}_v0"), "replacement": format!("case_{tag}") }]);
                    }
                    edits.push(entry);
                }
                _ => {}
            }
        }

        if edits.is_empty() {
            // Ensure at least one guaranteed mutation op if random slots couldn't pair.
            let target = &slot_paths[0];
            if (seed_mask & 1) != 0 {
                edits.push(json!({ "path": target, "delete": true }));
            } else {
                edits.push(json!({ "path": target, "create": "fallback_create\n" }));
            }
        }

        let (init_files, init_dirs, _) = snapshot_tree_and_dirs(root);

        let args = json!({ "edits": edits });
        let batch = prepare_batch_entries(&args, root, default_cfg()).expect("prepare model batch");
        let (plans, errors) =
            plan_batch_entries(&batch.all_entries, Default::default(), &Default::default());
        proptest::prop_assert!(errors.is_empty(), "plan errors: {:?}", errors);
        proptest::prop_assert_eq!(plans.len(), edits.len());
        proptest::prop_assert!(plans.iter().all(|plan| !plan.is_no_op));

        let total_hook_steps: usize = plans
            .iter()
            .map(|p| match p.op {
                PlanOp::Delete | PlanOp::Write { .. } | PlanOp::CaseOnlyRename { .. } => 1,
                PlanOp::MoveRename(_) => 2,
            })
            .sum();
        proptest::prop_assert!(total_hook_steps > 0);
        let inject_at = fail_step_seed % total_hook_steps;
        let mut step_counter = 0usize;

        let commit_err = commit_planned_writes_with_hook(&plans, |_path| {
            let cur = step_counter;
            step_counter += 1;
            if cur == inject_at {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("injected model fault at step {cur}"),
                ))
            } else {
                Ok(())
            }
        })
        .expect_err("fault injection hook must abort commit");

        proptest::prop_assert_eq!(step_counter, inject_at + 1);
        proptest::prop_assert_eq!(commit_err.primary_message, format!("injected model fault at step {inject_at}"));
        proptest::prop_assert!(
            commit_err.rollback_failures.is_empty(),
            "unexpected rollback failures: {:?}",
            commit_err.rollback_failures
        );

        let (after_files, after_dirs, stray) = snapshot_tree_and_dirs(root);
        proptest::prop_assert!(stray.is_empty(), "leftover temp/backup files: {:?}", stray);
        proptest::prop_assert_eq!(after_files, init_files, "disk file tree diverged after rollback");
        proptest::prop_assert_eq!(after_dirs, init_dirs, "disk directory set diverged after rollback");
    }
}
