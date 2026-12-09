use super::{TestDir, default_cfg};
use crate::commit::cas::verify_plans_unchanged_on_disk;
use crate::commit::transaction::commit_planned_writes_with_hook;
use crate::parse::validation::{
    parse_outside_cwd_env_value, prepare_batch_entries, prepare_batch_entries_with_outside_cwd,
};
use crate::plan::planner::plan_batch_entries;
use crate::{
    ApplyEditsRequest, EDIT_ENTRY_KEYS, EditHunk, FileEditInput, HUNK_KEYS, TOP_LEVEL_KEYS,
    VERIFY_SPEC_KEYS, VerifySpec, run_apply_edits, run_apply_edits_request,
    run_apply_edits_with_outside_cwd, run_apply_edits_with_provider,
};
use agyrs_core::AstAnalyzer;
use agyrs_core::process::find_windows_git_bash;
use agyrs_outline::TreeSitterAstAnalyzer;
use serde_json::json;
use std::fs;
use std::io;
use std::sync::Arc;

#[cfg(windows)]
#[tokio::test]
async fn windows_drive_relative_paths_rejected_while_msys_paths_allowed() {
    let dir = TestDir::new("drive-relative");
    let existing = dir.path().join("ok.txt");
    fs::write(&existing, "hello = 1\n").expect("seed ok.txt");

    // 1. Drive-relative `path` variants rejected without side effects.
    for bad_path in ["/src/index.ts", r"\src\index.ts", "D:foo.txt"] {
        let out = run_apply_edits(
            json!({
                "edits": [{ "path": bad_path, "create": "nope\n" }]
            }),
            dir.path(),
            default_cfg(),
        )
        .await;
        assert!(
            out.is_error && out.text.contains("Windows drive-relative path"),
            "expected drive-relative error for path {bad_path:?}, got: {}",
            out.text
        );
    }

    // 2. Drive-relative `rename_to` variants rejected without moving source.
    for bad_ren in ["/dst/index.ts", r"\dst\index.ts", "D:renamed.txt"] {
        let out = run_apply_edits(
            json!({
                "edits": [{ "path": "ok.txt", "rename_to": bad_ren }]
            }),
            dir.path(),
            default_cfg(),
        )
        .await;
        assert!(
            out.is_error && out.text.contains("Windows drive-relative path"),
            "expected drive-relative error for rename_to {bad_ren:?}, got: {}",
            out.text
        );
        assert!(
            existing.exists(),
            "source must remain after rejected rename"
        );
    }

    // 3. Drive-relative `verify.cwd` rejected without writing edits.
    let bad_verify_cwd = run_apply_edits(
        json!({
            "edits": [{ "path": "ok.txt", "hunks": [{ "target": "hello = 1", "replacement": "hello = 2" }] }],
            "verify": { "command": "echo hi", "cwd": "/src" }
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        bad_verify_cwd.is_error && bad_verify_cwd.text.contains("Windows drive-relative path"),
        "expected drive-relative error for verify.cwd, got: {}",
        bad_verify_cwd.text
    );
    assert_eq!(fs::read_to_string(&existing).expect("read"), "hello = 1\n");

    // 4. MSYS `/<drive>/...` absolute path continues to work after normalization.
    let abs_str = existing.to_string_lossy().replace('\\', "/");
    let bytes = abs_str.as_bytes();
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'/' {
        let drive = (bytes[0] as char).to_ascii_lowercase();
        let msys_path = format!("/{drive}{}", &abs_str[2..]);
        let msys_out = run_apply_edits(
            json!({
                "edits": [{
                    "path": msys_path,
                    "hunks": [{ "target": "hello = 1", "replacement": "hello = 2" }]
                }]
            }),
            dir.path(),
            default_cfg(),
        )
        .await;
        assert!(
            !msys_out.is_error,
            "MSYS path must succeed: {}",
            msys_out.text
        );
        assert_eq!(fs::read_to_string(&existing).expect("read"), "hello = 2\n");
    }
}

#[cfg(windows)]
#[tokio::test]
async fn external_unc_paths_rejected_lexically_without_smb_stat() {
    let dir = TestDir::new("unc-lexical-guard");
    let local = dir.path().join("ok.txt");
    fs::write(&local, "v = 1\n").expect("seed ok.txt");

    // RFC 5737 TEST-NET-1 blackhole IP: any real SMB stat/canonicalize would stall for many seconds.
    let blackhole_file = r"\\192.0.2.1\share\secret.txt";
    let blackhole_dir = r"\\192.0.2.1\share\dir";
    let start = std::time::Instant::now();

    let edit_out = run_apply_edits_with_outside_cwd(
        json!({
            "edits": [{ "path": blackhole_file, "create": "nope\n" }]
        }),
        dir.path(),
        default_cfg(),
        false,
    )
    .await;
    assert!(
        edit_out.is_error
            && edit_out.text.contains("outside workspace cwd")
            && edit_out.text.contains("[effects: none]"),
        "expected lexical UNC rejection for path, got: {}",
        edit_out.text
    );

    let rename_out = run_apply_edits_with_outside_cwd(
        json!({
            "edits": [{ "path": "ok.txt", "rename_to": blackhole_file }]
        }),
        dir.path(),
        default_cfg(),
        false,
    )
    .await;
    assert!(
        rename_out.is_error && rename_out.text.contains("outside workspace cwd"),
        "expected lexical UNC rejection for rename_to, got: {}",
        rename_out.text
    );

    let verify_out = run_apply_edits_with_outside_cwd(
        json!({
            "edits": [{ "path": "ok.txt", "hunks": [{ "target": "v = 1", "replacement": "v = 2" }] }],
            "verify": { "command": "echo hi", "cwd": blackhole_dir }
        }),
        dir.path(),
        default_cfg(),
        false,
    )
    .await;
    assert!(
        verify_out.is_error
            && verify_out
                .text
                .contains("'verify_cwd' cannot escape workspace cwd"),
        "expected lexical UNC rejection for verify_cwd, got: {}",
        verify_out.text
    );

    assert!(
        start.elapsed() < std::time::Duration::from_secs(2),
        "external UNC rejection must stay lexical without SMB stat stalls (elapsed {:?})",
        start.elapsed()
    );
    assert_eq!(fs::read_to_string(&local).expect("read"), "v = 1\n");
}

#[tokio::test]
async fn workspace_cwd_write_boundary_rejects_escapes_by_default() {
    assert!(parse_outside_cwd_env_value("1"));
    assert!(parse_outside_cwd_env_value(" true "));
    assert!(parse_outside_cwd_env_value("YES"));
    assert!(parse_outside_cwd_env_value("On"));
    assert!(!parse_outside_cwd_env_value(""));
    assert!(!parse_outside_cwd_env_value("0"));
    assert!(!parse_outside_cwd_env_value("false"));

    let root = TestDir::new("cwd-boundary");
    let workspace = root.path().join("workspace");
    let outside = root.path().join("outside");
    fs::create_dir_all(&workspace).expect("mkdir workspace");
    fs::create_dir_all(&outside).expect("mkdir outside");

    let in_file = workspace.join("ok.txt");
    let out_file = outside.join("secret.txt");
    fs::write(&in_file, "in = 1\n").expect("seed ok.txt");
    fs::write(&out_file, "secret = 1\n").expect("seed secret.txt");

    // 1. Relative `../` escape rejected atomically with 0 files modified.
    let rel_escape = run_apply_edits_with_outside_cwd(
        json!({
            "edits": [
                { "path": "ok.txt", "hunks": [{ "target": "in = 1", "replacement": "in = 2" }] },
                { "path": "../outside/secret.txt", "hunks": [{ "target": "secret = 1", "replacement": "secret = 2" }] }
            ]
        }),
        &workspace,
        default_cfg(),
        false,
    )
    .await;
    assert!(
        rel_escape.is_error
            && rel_escape.text.contains("outside workspace cwd")
            && rel_escape.text.contains("AGYRS_ALLOW_OUTSIDE_CWD=1")
            && rel_escape.text.contains("[effects: none]"),
        "expected outside-cwd rejection, got: {}",
        rel_escape.text
    );
    assert_eq!(fs::read_to_string(&in_file).expect("read in"), "in = 1\n");
    assert_eq!(
        fs::read_to_string(&out_file).expect("read out"),
        "secret = 1\n"
    );

    // 2. Absolute out-of-workspace path rejected.
    let abs_escape = run_apply_edits_with_outside_cwd(
        json!({
            "edits": [{ "path": out_file.to_string_lossy(), "create": "pwn\n", "overwrite": true }]
        }),
        &workspace,
        default_cfg(),
        false,
    )
    .await;
    assert!(
        abs_escape.is_error && abs_escape.text.contains("outside workspace cwd"),
        "expected abs outside-cwd rejection, got: {}",
        abs_escape.text
    );
    assert_eq!(
        fs::read_to_string(&out_file).expect("read out"),
        "secret = 1\n"
    );

    // 3. `rename_to` escaping cwd rejected.
    let rename_escape = run_apply_edits_with_outside_cwd(
        json!({
            "edits": [{ "path": "ok.txt", "rename_to": "../outside/moved.txt" }]
        }),
        &workspace,
        default_cfg(),
        false,
    )
    .await;
    assert!(
        rename_escape.is_error && rename_escape.text.contains("outside workspace cwd"),
        "expected rename_to outside-cwd rejection, got: {}",
        rename_escape.text
    );
    assert!(in_file.exists());
    assert!(!outside.join("moved.txt").exists());

    // 4. `verify.cwd` escaping cwd rejected before writing any files.
    let verify_escape = run_apply_edits_with_outside_cwd(
        json!({
            "edits": [{ "path": "ok.txt", "hunks": [{ "target": "in = 1", "replacement": "in = 2" }] }],
            "verify": { "command": "echo hi", "cwd": "../outside" }
        }),
        &workspace,
        default_cfg(),
        false,
    )
    .await;
    assert!(
        verify_escape.is_error
            && verify_escape
                .text
                .contains("'verify_cwd' cannot escape workspace cwd")
            && verify_escape.text.contains("[effects: none]"),
        "expected verify_cwd escape rejection, got: {}",
        verify_escape.text
    );
    assert_eq!(fs::read_to_string(&in_file).expect("read in"), "in = 1\n");

    // 5. In-workspace `..hidden` filename is allowed (must not be confused with `../`).
    let hidden_ok = run_apply_edits_with_outside_cwd(
        json!({
            "edits": [{ "path": "..hidden", "create": "visible = true\n" }]
        }),
        &workspace,
        default_cfg(),
        false,
    )
    .await;
    assert!(
        !hidden_ok.is_error,
        "..hidden inside workspace must be allowed: {}",
        hidden_ok.text
    );
    assert_eq!(
        fs::read_to_string(workspace.join("..hidden")).expect("read ..hidden"),
        "visible = true\n"
    );

    // 6. Symlink & directory-alias checks.
    let mk_file_link = |orig: &std::path::Path, link: &std::path::Path| {
        std::os::windows::fs::symlink_file(orig, link)
    };

    let in_link = workspace.join("in_link.txt");
    match mk_file_link(&in_file, &in_link) {
        Ok(()) => {
            let in_sym_ok = run_apply_edits_with_outside_cwd(
                json!({
                    "edits": [{ "path": "in_link.txt", "hunks": [{ "target": "in = 1", "replacement": "in = 2" }] }]
                }),
                &workspace,
                default_cfg(),
                false,
            )
            .await;
            assert!(
                !in_sym_ok.is_error,
                "in-workspace symlink must be allowed: {}",
                in_sym_ok.text
            );
        }
        Err(err) => {
            let _ = super::require_symlink_or_skip(
                "workspace_cwd_write_boundary_rejects_escapes_by_default/in_link",
                &err,
            );
        }
    }

    let out_link = workspace.join("out_link.txt");
    match mk_file_link(&out_file, &out_link) {
        Ok(()) => {
            let sym_escape = run_apply_edits_with_outside_cwd(
                json!({
                    "edits": [{ "path": "out_link.txt", "hunks": [{ "target": "secret = 1", "replacement": "secret = 2" }] }]
                }),
                &workspace,
                default_cfg(),
                false,
            )
            .await;
            assert!(
                sym_escape.is_error && sym_escape.text.contains("via symlink"),
                "file symlink escape must be rejected: {}",
                sym_escape.text
            );
            assert_eq!(
                fs::read_to_string(&out_file).expect("unchanged out"),
                "secret = 1\n"
            );
        }
        Err(err) => {
            let _ = super::require_symlink_or_skip(
                "workspace_cwd_write_boundary_rejects_escapes_by_default/out_link",
                &err,
            );
        }
    }

    let dir_link = workspace.join("out_dir_link");
    crate::commit::fs_ops::create_dir_alias(&outside, &dir_link);
    let dir_escape = run_apply_edits_with_outside_cwd(
        json!({
            "edits": [{ "path": "out_dir_link/created.txt", "create": "bad\n" }]
        }),
        &workspace,
        default_cfg(),
        false,
    )
    .await;
    crate::commit::fs_ops::remove_dir_alias(&dir_link);
    assert!(
        dir_escape.is_error && dir_escape.text.contains("via symlink"),
        "dir symlink escape must be rejected: {}",
        dir_escape.text
    );
    assert!(!outside.join("created.txt").exists());

    // 7. Relative `base_cwd` (".") fails closed instead of matching `strip_prefix("")`.
    let dot_escape = run_apply_edits_with_outside_cwd(
        json!({
            "edits": [{ "path": "../definitely_outside_dot.txt", "create": "nope\n" }]
        }),
        std::path::Path::new("."),
        default_cfg(),
        false,
    )
    .await;
    assert!(
        dot_escape.is_error && dot_escape.text.contains("outside workspace cwd"),
        "relative '.' base_cwd must still reject '../' escapes: {}",
        dot_escape.text
    );

    // 8. Windows verbatim `\\?\` base_cwd must NOT falsely reject in-workspace absolute paths.
    #[cfg(windows)]
    {
        if let Ok(verbatim_ws) = fs::canonicalize(&workspace) {
            let verbatim_ok = run_apply_edits_with_outside_cwd(
                json!({
                    "edits": [{
                        "path": in_file.to_string_lossy(),
                        "hunks": [{ "target": "in = ", "replacement": "in_v = " }]
                    }]
                }),
                &verbatim_ws,
                default_cfg(),
                false,
            )
            .await;
            assert!(
                !verbatim_ok.is_error,
                "verbatim base_cwd must accept in-workspace absolute path: {}",
                verbatim_ok.text
            );
        }
    }
}

#[tokio::test]
async fn sibling_external_paths_keep_unique_display_identities_across_diff_best_effort_and_cas() {
    let root = TestDir::new("sibling-external");
    let workspace = root.path().join("workspace");
    let pkg_a = root.path().join("pkg-a");
    let pkg_b = root.path().join("pkg-b");
    fs::create_dir_all(workspace.join("src")).expect("mkdir workspace/src");
    fs::create_dir_all(&pkg_a).expect("mkdir pkg-a");
    fs::create_dir_all(&pkg_b).expect("mkdir pkg-b");

    let file_in = workspace.join("src").join("index.ts");
    let file_a = pkg_a.join("index.ts");
    let file_b = pkg_b.join("index.ts");
    fs::write(&file_in, "export const w = 1;\n").expect("seed workspace");
    fs::write(&file_a, "export const a = 1;\n").expect("seed pkg-a");
    fs::write(&file_b, "export const b = 1;\n").expect("seed pkg-b");

    // 1. Editing sibling external files + in-workspace file preserves distinct display & diff headers (when opted out).
    let out = run_apply_edits_with_outside_cwd(
        json!({
            "show_diff": true,
            "edits": [
                { "path": "src/index.ts", "hunks": [{ "target": "w = 1", "replacement": "w = 2" }] },
                { "path": "../pkg-a/index.ts", "hunks": [{ "target": "a = 1", "replacement": "a = 2" }] },
                { "path": "../pkg-b/index.ts", "hunks": [{ "target": "b = 1", "replacement": "b = 2" }] }
            ]
        }),
        &workspace,
        default_cfg(),
        true,
    )
    .await;
    assert!(!out.is_error, "sibling edit failed: {}", out.text);
    assert!(
        out.text.contains("- src/index.ts:"),
        "workspace path drifted: {}",
        out.text
    );
    assert!(
        out.text.contains("- ../pkg-a/index.ts:"),
        "pkg-a display collided: {}",
        out.text
    );
    assert!(
        out.text.contains("- ../pkg-b/index.ts:"),
        "pkg-b display collided: {}",
        out.text
    );
    assert!(
        out.text.contains("a/../pkg-a/index.ts"),
        "pkg-a diff header missing: {}",
        out.text
    );
    assert!(
        out.text.contains("a/../pkg-b/index.ts"),
        "pkg-b diff header missing: {}",
        out.text
    );

    // 2. best_effort distinguishes failed external sibling from applied external sibling.
    let partial = run_apply_edits_with_outside_cwd(
        json!({
            "best_effort": true,
            "edits": [
                { "path": "../pkg-a/index.ts", "hunks": [{ "target": "a = 2", "replacement": "a = 3" }] },
                { "path": "../pkg-b/index.ts", "hunks": [{ "target": "missing_target", "replacement": "x" }] }
            ]
        }),
        &workspace,
        default_cfg(),
        true,
    )
    .await;
    assert!(partial.is_error);
    assert!(partial.text.contains("../pkg-a/index.ts"));
    assert!(partial.text.contains("../pkg-b/index.ts"));
    assert_eq!(
        fs::read_to_string(&file_a).expect("read a"),
        "export const a = 3;\n"
    );
    assert_eq!(
        fs::read_to_string(&file_b).expect("read b"),
        "export const b = 2;\n"
    );

    // 3. CAS conflicts on both sibling external files report BOTH distinct paths (not deduped to `index.ts`).
    let args = json!({
        "edits": [
            { "path": "../pkg-a/index.ts", "hunks": [{ "target": "a = 3", "replacement": "a = 4" }] },
            { "path": "../pkg-b/index.ts", "hunks": [{ "target": "b = 2", "replacement": "b = 3" }] }
        ]
    });
    let batch = prepare_batch_entries_with_outside_cwd(&args, &workspace, default_cfg(), true)
        .expect("prepare");
    let (plans, errs) =
        plan_batch_entries(&batch.all_entries, Default::default(), &Default::default());
    assert!(errs.is_empty(), "plan errs: {errs:?}");
    fs::write(&file_a, "export const a = 99;\n").expect("mutate a");
    fs::write(&file_b, "export const b = 99;\n").expect("mutate b");

    let cas = verify_plans_unchanged_on_disk(plans, &Default::default());
    assert_eq!(cas.stale_count, 2);
    assert_eq!(
        cas.errors.len(),
        2,
        "both sibling CAS conflicts must be kept: {:?}",
        cas.errors
    );
    assert!(cas.errors.iter().any(|e| e.contains("../pkg-a/index.ts")));
    assert!(cas.errors.iter().any(|e| e.contains("../pkg-b/index.ts")));
}

#[tokio::test]
async fn rollback_removes_created_dirs_in_lifo_order_before_restoring_deleted_file() {
    let dir = TestDir::new("lifo-dir-rollback");
    let config_path = dir.path().join("config");
    let fail_path = dir.path().join("zzz_fail.txt");
    fs::write(&config_path, "original-config-file\n").expect("seed config");
    fs::write(&fail_path, "orig-fail\n").expect("seed zzz_fail.txt");

    // 1. Phase 2 commit failure after `delete config` + `create config/default.toml`.
    let args = json!({
        "edits": [
            { "path": "config", "delete": true },
            { "path": "config/default.toml", "create": "mode = 'strict'\n" },
            { "path": "zzz_fail.txt", "hunks": [{ "target": "orig-fail", "replacement": "new-fail" }] }
        ]
    });
    let batch = prepare_batch_entries(&args, dir.path(), default_cfg()).expect("prepare");
    let (plans, errs) =
        plan_batch_entries(&batch.all_entries, Default::default(), &Default::default());
    assert!(errs.is_empty(), "plan errors: {errs:?}");

    let err = commit_planned_writes_with_hook(&plans, |target| {
        if target
            .file_name()
            .is_some_and(|n| n.to_string_lossy() == "zzz_fail.txt")
        {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "injected commit failure",
            ))
        } else {
            Ok(())
        }
    })
    .expect_err("expected injected failure");
    assert!(err.rollback_failures.is_empty(), "rollback failed: {err}");
    assert!(
        config_path.is_file(),
        "original config must be restored as regular file"
    );
    assert_eq!(
        fs::read_to_string(&config_path).expect("read restored config"),
        "original-config-file\n"
    );
    assert_eq!(
        fs::read_to_string(&fail_path).expect("read fail"),
        "orig-fail\n"
    );

    // 2. End-to-end `rollback_on_verify_fail: true` also removes `config/` dir before restoring `config` file.
    let fail_cmd = if cfg!(windows) && find_windows_git_bash().is_none() {
        "echo verify-boom 1>&2 & exit /b 1"
    } else {
        "echo verify-boom >&2; exit 1"
    };
    let rb_out = run_apply_edits(
        json!({
            "edits": [
                { "path": "config", "delete": true },
                { "path": "config/default.toml", "create": "mode = 'strict'\n" }
            ],
            "verify": fail_cmd,
            "rollback_on_verify_fail": true
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        rb_out.is_error,
        "expected verify rollback error: {}",
        rb_out.text
    );
    assert!(
        rb_out
            .text
            .contains("rolled back 2 file(s) to pre-edit state. [effects: none]"),
        "expected clean rollback summary: {}",
        rb_out.text
    );
    assert!(
        config_path.is_file(),
        "config file must be restored after verify rollback"
    );
    assert_eq!(
        fs::read_to_string(&config_path).expect("read restored config after verify"),
        "original-config-file\n"
    );
}

#[tokio::test]
async fn regex_replacement_preserves_windows_paths_and_unc_ips() {
    let dir = TestDir::new("regex-win-paths");
    let file = dir.path().join("paths.ts");
    fs::write(
        &file,
        "let dataDir = OLD;\nlet share = OLD_UNC;\nlet year = OLD_RAW;\nlet pair = (alpha, beta);\n",
    )
    .expect("seed paths.ts");

    let out = run_apply_edits(
        json!({
            "edits": [{
                "path": "paths.ts",
                "hunks": [
                    {
                        "target": r"let (\w+) = OLD;",
                        "replacement": r#"const $1 = "C:\\2026\\data";"#,
                        "regex": true
                    },
                    {
                        "target": r"let (\w+) = OLD_UNC;",
                        "replacement": r#"const $1 = "\\\\10.0.0.1\\share\\1";"#,
                        "regex": true
                    },
                    {
                        "target": r"let (\w+) = OLD_RAW;",
                        "replacement": r#"const \1 = "D:\2026\data" + "\\\\10.0.0.1\\share";"#,
                        "regex": true
                    },
                    {
                        "target": r"let pair = \((\w+), (\w+)\);",
                        "replacement": r"let \\1 = \1 + \2 + \\3;",
                        "regex": true
                    }
                ]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        !out.is_error,
        "regex path preservation failed: {}",
        out.text
    );
    assert_eq!(
        fs::read_to_string(&file).expect("read paths.ts"),
        "const dataDir = \"C:\\\\2026\\\\data\";\n\
         const share = \"\\\\\\\\10.0.0.1\\\\share\\\\1\";\n\
         const year = \"D:\\2026\\data\" + \"\\\\\\\\10.0.0.1\\\\share\";\n\
         let \\1 = alpha + beta + \\\\3;\n"
    );
}

#[tokio::test]
async fn end_target_reindents_space_step_scales_and_eof_insert_after_preserves_blank_line() {
    let dir = TestDir::new("anchored-reindent-eof");

    // 1. `end_target` + `ignore_indentation: true` reindents indented Python block (search & locked modes).
    let py = dir.path().join("worker.py");
    fs::write(
        &py,
        "class Worker:\n    def run(self, flag):\n        if flag:\n            old_a()\n            old_b()\n        return True\n",
    )
    .expect("seed worker.py");

    let py_out = run_apply_edits(
        json!({
            "edits": [{
                "path": "worker.py",
                "hunks": [{
                    "target": "if flag:",
                    "end_target": "old_b()",
                    "ignore_indentation": true,
                    "replacement": "if flag:\n  new_a()\n  if nested:\n    new_b()"
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!py_out.is_error, "end_target reindent err: {}", py_out.text);
    assert!(
        py_out.text.contains("indent-adjusted"),
        "missing note: {}",
        py_out.text
    );
    assert_eq!(
        fs::read_to_string(&py).expect("read worker.py"),
        "class Worker:\n    def run(self, flag):\n        if flag:\n            new_a()\n            if nested:\n                new_b()\n        return True\n"
    );

    // 2. Space-step scaling for single-target `ignore_indentation: true` (4->2 spaces and JSDoc safety).
    let ts = dir.path().join("two_space.ts");
    fs::write(
        &ts,
        "/**\n * doc line\n */\nexport function demo(ok: boolean) {\n  if (ok) {\n    runOld();\n  }\n}\n",
    )
    .expect("seed two_space.ts");

    let ts_out = run_apply_edits(
        json!({
            "edits": [{
                "path": "two_space.ts",
                "hunks": [{
                    "target": "if (ok) {\n    runOld();\n}",
                    "replacement": "if (ok) {\n    runNew();\n    if (deep) {\n        runDeep();\n    }\n}",
                    "ignore_indentation": true
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!ts_out.is_error, "space-step scaling err: {}", ts_out.text);
    assert_eq!(
        fs::read_to_string(&ts).expect("read two_space.ts"),
        "/**\n * doc line\n */\nexport function demo(ok: boolean) {\n  if (ok) {\n    runNew();\n    if (deep) {\n      runDeep();\n    }\n  }\n}\n"
    );

    // 3. `insert: "after"` on EOF without trailing newline preserves intentional leading blank line.
    let eof_file = dir.path().join("no_eof_nl.rs");
    fs::write(&eof_file, "fn foo() {}").expect("seed no_eof_nl.rs");

    let eof_out = run_apply_edits(
        json!({
            "edits": [{
                "path": "no_eof_nl.rs",
                "hunks": [{
                    "target": "fn foo() {}",
                    "replacement": "\nfn bar() {}",
                    "insert": "after"
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!eof_out.is_error, "eof insert after err: {}", eof_out.text);
    assert_eq!(
        fs::read_to_string(&eof_file).expect("read no_eof_nl.rs"),
        "fn foo() {}\n\nfn bar() {}"
    );
}

#[cfg(windows)]
#[tokio::test]
async fn windows_case_only_rename_without_hunks_rejects_readonly_file() {
    use std::path::Path;

    fn set_readonly(path: &Path, readonly: bool) {
        let mut perms = fs::metadata(path).expect("meta").permissions();
        perms.set_readonly(readonly);
        fs::set_permissions(path, perms).expect("set_permissions");
    }

    let dir = TestDir::new("readonly-case-rename");
    let orig = dir.path().join("ReadOnly.txt");
    fs::write(&orig, "locked\r\n").expect("seed ReadOnly.txt");
    set_readonly(&orig, true);

    let out = run_apply_edits(
        json!({
            "edits": [{ "path": "ReadOnly.txt", "rename_to": "readonly.txt" }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;

    let still_ro = fs::metadata(&orig).expect("meta").permissions().readonly();
    set_readonly(&orig, false);

    assert!(out.is_error, "case-only rename of read-only file must fail");
    assert!(still_ro, "read-only attribute must remain intact");
    assert!(
        out.text.contains("[effects: none]"),
        "unexpected err: {}",
        out.text
    );
    for entry in fs::read_dir(dir.path()).expect("read_dir").flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        assert!(
            !name.contains(".agy-bak") && !name.contains(".agy-tmp"),
            "must not leak temp/backup file: {name}"
        );
    }
}

#[tokio::test]
async fn strict_validation_rejects_invalid_timeout_regex_flags_and_whitespace_verify() {
    let dir = TestDir::new("strict-params");
    let file = dir.path().join("app.txt");
    fs::write(&file, "hello = 1\n").expect("seed app.txt");

    // 1. Invalid verify_timeout_ms and verify.timeout_ms rejected without modifying disk.
    for bad_timeout in [
        json!(0),
        json!(999),
        json!(150_001),
        json!(-5),
        json!(1.5),
        json!("30000"),
        json!(true),
    ] {
        let top = run_apply_edits(
            json!({
                "verify_timeout_ms": bad_timeout,
                "edits": [{ "path": "app.txt", "hunks": [{ "target": "hello = 1", "replacement": "hello = 2" }] }]
            }),
            dir.path(),
            default_cfg(),
        )
        .await;
        assert!(
            top.is_error
                && top.text.contains("verify_timeout_ms")
                && top.text.contains("[effects: none]"),
            "expected invalid verify_timeout_ms for {bad_timeout}: {}",
            top.text
        );

        let nested = run_apply_edits(
            json!({
                "verify": { "command": "echo ok", "timeout_ms": bad_timeout },
                "edits": [{ "path": "app.txt", "hunks": [{ "target": "hello = 1", "replacement": "hello = 2" }] }]
            }),
            dir.path(),
            default_cfg(),
        )
        .await;
        assert!(
            nested.is_error
                && nested.text.contains("verify.timeout_ms")
                && nested.text.contains("[effects: none]"),
            "expected invalid verify.timeout_ms for {bad_timeout}: {}",
            nested.text
        );
    }

    // 2. Typed request also rejects verify_timeout_ms = Some(0).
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
            verify_timeout_ms: Some(0),
            ..Default::default()
        },
        dir.path(),
        default_cfg(),
        None,
    )
    .await;
    assert!(typed_zero.is_error && typed_zero.text.contains("verify_timeout_ms"));

    // 3. `regex_flags` without `regex: true` rejected in both JSON and typed paths.
    let bad_flags_json = run_apply_edits(
        json!({
            "edits": [{
                "path": "app.txt",
                "hunks": [{ "target": "hello = 1", "replacement": "hello = 2", "regex_flags": "i" }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        bad_flags_json.is_error
            && bad_flags_json
                .text
                .contains("'regex_flags' requires 'regex: true'"),
        "unexpected regex_flags error: {}",
        bad_flags_json.text
    );

    let bad_flags_typed = run_apply_edits_request(
        ApplyEditsRequest {
            edits: vec![FileEditInput {
                path: "app.txt".to_string(),
                hunks: vec![EditHunk {
                    target: "hello = 1".to_string(),
                    replacement: "hello = 2".to_string(),
                    regex: false,
                    regex_flags: Some("i".to_string()),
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
        bad_flags_typed.is_error
            && bad_flags_typed
                .text
                .contains("'regex_flags' requires 'regex: true'"),
        "unexpected typed regex_flags error: {}",
        bad_flags_typed.text
    );

    // 4. Empty or whitespace-only `verify` string rejected; `verify: null` allowed.
    for blank_verify in ["", "   \t "] {
        let blank = run_apply_edits(
            json!({
                "verify": blank_verify,
                "edits": [{ "path": "app.txt", "hunks": [{ "target": "hello = 1", "replacement": "hello = 2" }] }]
            }),
            dir.path(),
            default_cfg(),
        )
        .await;
        assert!(
            blank.is_error
                && blank.text.contains("'verify'")
                && blank.text.contains("[effects: none]"),
            "expected blank verify rejection for {blank_verify:?}: {}",
            blank.text
        );
    }
    assert_eq!(fs::read_to_string(&file).expect("unchanged"), "hello = 1\n");

    let null_verify = run_apply_edits(
        json!({
            "verify": null,
            "edits": [{
                "path": "app.txt",
                "hunks": [{ "target": "hello = 1", "replacement": "hello = 2", "regex_flags": null }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        !null_verify.is_error,
        "null verify/regex_flags must succeed: {}",
        null_verify.text
    );
    assert_eq!(fs::read_to_string(&file).expect("updated"), "hello = 2\n");
}

#[tokio::test]
async fn real_tree_sitter_syntax_check_and_exported_schema_key_constants() {
    assert!(TOP_LEVEL_KEYS.contains(&"verify_timeout_ms"));
    assert!(TOP_LEVEL_KEYS.contains(&"strict_rev"));
    assert!(EDIT_ENTRY_KEYS.contains(&"rename_to"));
    assert!(HUNK_KEYS.contains(&"end_target"));
    assert!(VERIFY_SPEC_KEYS.contains(&"timeout_ms"));

    let dir = TestDir::new("real-ts-syntax");
    let rs_file = dir.path().join("lib.rs");
    let ts_file = dir.path().join("mod.ts");
    let orig_rs = "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n";
    let orig_ts = "export function greet(name: string): string {\n  return name;\n}\n";
    fs::write(&rs_file, orig_rs).expect("seed lib.rs");
    fs::write(&ts_file, orig_ts).expect("seed mod.ts");

    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);

    // 1. Valid edit passes real Tree-sitter strict check cleanly.
    let ok = run_apply_edits_with_provider(
        json!({
            "syntax_check": "strict",
            "edits": [{
                "path": "lib.rs",
                "hunks": [{ "target": "a + b", "replacement": "a.saturating_add(b)" }]
            }]
        }),
        dir.path(),
        default_cfg(),
        Some(Arc::clone(&analyzer)),
    )
    .await;
    assert!(
        !ok.is_error,
        "valid rust edit failed strict check: {}",
        ok.text
    );
    assert!(!ok.text.contains("Syntax warnings"));

    // 2. Broken TypeScript edit is blocked under `strict` without touching disk.
    let strict_err = run_apply_edits_with_provider(
        json!({
            "syntax_check": "strict",
            "edits": [{
                "path": "mod.ts",
                "hunks": [{ "target": "  return name;\n}", "replacement": "  return name + ;" }]
            }]
        }),
        dir.path(),
        default_cfg(),
        Some(Arc::clone(&analyzer)),
    )
    .await;
    assert!(strict_err.is_error, "broken TS must fail strict mode");
    assert!(
        strict_err
            .text
            .contains("Syntax check failed (strict) [effects: none]:")
            && strict_err.text.contains("mod.ts:"),
        "unexpected strict Tree-sitter output: {}",
        strict_err.text
    );
    assert_eq!(fs::read_to_string(&ts_file).expect("unchanged ts"), orig_ts);

    // 3. Broken Rust edit under `warn` writes to disk and emits real Tree-sitter warnings.
    let warn_out = run_apply_edits_with_provider(
        json!({
            "syntax_check": "warn",
            "edits": [{
                "path": "lib.rs",
                "hunks": [{ "target": "    a.saturating_add(b)\n}", "replacement": "    let x = ;\n}" }]
            }]
        }),
        dir.path(),
        default_cfg(),
        Some(Arc::clone(&analyzer)),
    )
    .await;
    assert!(
        !warn_out.is_error,
        "warn mode must still apply: {}",
        warn_out.text
    );
    assert!(
        warn_out.text.contains("Syntax warnings (") && warn_out.text.contains("lib.rs:"),
        "expected real Tree-sitter warning: {}",
        warn_out.text
    );

    // 4. Delta filtering with real Tree-sitter ignores pre-existing syntax error on unrelated edit.
    let legacy = dir.path().join("legacy.rs");
    fs::write(
        &legacy,
        "pub fn ok() -> i32 { 1 }\npub fn broken() { let y = ; }\n",
    )
    .expect("seed legacy.rs");
    let delta_ok = run_apply_edits_with_provider(
        json!({
            "syntax_check": "strict",
            "edits": [{
                "path": "legacy.rs",
                "hunks": [{ "target": "pub fn ok() -> i32 { 1 }", "replacement": "pub fn ok() -> i32 { 2 }" }]
            }]
        }),
        dir.path(),
        default_cfg(),
        Some(analyzer),
    )
    .await;
    assert!(
        !delta_ok.is_error,
        "pre-existing real Tree-sitter error must not fail clean delta edit: {}",
        delta_ok.text
    );
}

#[tokio::test]
async fn strict_validation_rejects_regex_with_ignore_indentation_and_blank_verify_cwd() {
    let dir = TestDir::new("strict-mutex-and-verify-cwd");
    let file = dir.path().join("app.txt");
    let orig = "hello = 1\n";
    fs::write(&file, orig).expect("seed app.txt");

    // 1. `regex: true` + `ignore_indentation: true` rejected in JSON path with zero side effects.
    let mutex_json = run_apply_edits(
        json!({
            "edits": [{
                "path": "app.txt",
                "hunks": [{
                    "target": "hello = (\\d+)",
                    "replacement": "hello = 2",
                    "regex": true,
                    "ignore_indentation": true
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        mutex_json.is_error
            && mutex_json.text.contains("[effects: none]")
            && mutex_json.text.contains("regex: true")
            && mutex_json.text.contains("ignore_indentation: true"),
        "expected regex+ignore_indentation rejection, got: {}",
        mutex_json.text
    );
    assert_eq!(fs::read_to_string(&file).expect("unchanged"), orig);

    // 2. `regex: true` + `ignore_indentation: true` rejected in typed request path too.
    let mutex_typed = run_apply_edits_request(
        ApplyEditsRequest {
            edits: vec![FileEditInput {
                path: "app.txt".to_string(),
                hunks: vec![EditHunk {
                    target: r"hello = (\d+)".to_string(),
                    replacement: "hello = 2".to_string(),
                    regex: true,
                    ignore_indentation: true,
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
        mutex_typed.is_error
            && mutex_typed.text.contains("[effects: none]")
            && mutex_typed.text.contains("regex: true")
            && mutex_typed.text.contains("ignore_indentation: true"),
        "expected typed regex+ignore_indentation rejection, got: {}",
        mutex_typed.text
    );
    assert_eq!(fs::read_to_string(&file).expect("unchanged"), orig);

    // 3. Whitespace-only `verify.cwd` rejected in JSON (both live and dry_run) and typed paths.
    for blank_cwd in ["", "   \t "] {
        for dry_run in [false, true] {
            let blank_json = run_apply_edits(
                json!({
                    "dry_run": dry_run,
                    "verify": { "command": "echo hi", "cwd": blank_cwd },
                    "edits": [{
                        "path": "app.txt",
                        "hunks": [{ "target": "hello = 1", "replacement": "hello = 2" }]
                    }]
                }),
                dir.path(),
                default_cfg(),
            )
            .await;
            assert!(
                blank_json.is_error
                    && blank_json.text.contains("verify.cwd")
                    && blank_json.text.contains("[effects: none]"),
                "expected blank verify.cwd error (dry_run={dry_run}, cwd={blank_cwd:?}): {}",
                blank_json.text
            );
        }
    }

    let blank_typed = run_apply_edits_request(
        ApplyEditsRequest {
            dry_run: true,
            verify: Some(VerifySpec {
                shell: None,
                foreground_wait_ms: None,
                command: "echo hi".to_string(),
                cwd: Some("  \n ".to_string()),
                timeout_ms: None,
            }),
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
        },
        dir.path(),
        default_cfg(),
        None,
    )
    .await;
    assert!(
        blank_typed.is_error
            && blank_typed.text.contains("verify_cwd")
            && blank_typed.text.contains("[effects: none]"),
        "expected typed blank verify_cwd rejection, got: {}",
        blank_typed.text
    );
    assert_eq!(fs::read_to_string(&file).expect("unchanged"), orig);

    // 4. `verify.cwd: null` remains accepted as omitted.
    let null_cwd = run_apply_edits(
        json!({
            "dry_run": true,
            "verify": { "command": "echo hi", "cwd": null },
            "edits": [{
                "path": "app.txt",
                "hunks": [{ "target": "hello = 1", "replacement": "hello = 2" }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        !null_cwd.is_error,
        "verify.cwd: null must remain allowed: {}",
        null_cwd.text
    );
}

#[tokio::test]
async fn read_only_dir_blocks_writes_deletes_creates_renames_and_lock_toctou_guard_holds() {
    use crate::commit::cas::{LockBoundaryPolicy, verify_plans_boundaries_under_lock};
    use crate::commit::fs_ops::anchor_workspace_boundary;
    use crate::{parse_apply_edits_from_json, run_apply_edits_request_with_read_only_dirs};
    use std::path::PathBuf;

    let dir = TestDir::new("ro-dir-toctou");
    let locked_dir = dir.path().join("locked");
    let writable_dir = dir.path().join("writable");
    fs::create_dir_all(&locked_dir).expect("mkdir locked");
    fs::create_dir_all(&writable_dir).expect("mkdir writable");

    let locked_file = locked_dir.join("policy.toml");
    let writable_file = writable_dir.join("app.rs");
    fs::write(&locked_file, "version = 1\n").expect("seed policy.toml");
    fs::write(&writable_file, "fn main() {}\n").expect("seed app.rs");

    let ro_dirs = vec![PathBuf::from("locked")];

    // 1. Direct edit, delete, create, rename source, and rename destination under read-only dir are blocked at Phase 0.
    let blocked_cases = [
        json!({ "edits": [{ "path": "locked/policy.toml", "hunks": [{ "target": "version = 1", "replacement": "version = 2" }] }] }),
        json!({ "edits": [{ "path": "locked/policy.toml", "delete": true }] }),
        json!({ "edits": [{ "path": "locked/new.toml", "create": "x = 1\n" }] }),
        json!({ "edits": [{ "path": "locked/policy.toml", "rename_to": "writable/moved.toml" }] }),
        json!({ "edits": [{ "path": "writable/app.rs", "rename_to": "locked/stolen.rs" }] }),
    ];
    for payload in blocked_cases {
        let req = parse_apply_edits_from_json(&payload, default_cfg().inline_max_bytes)
            .expect("valid request");
        let out = run_apply_edits_request_with_read_only_dirs(
            req,
            dir.path(),
            default_cfg(),
            None,
            &ro_dirs,
        )
        .await;
        assert!(
            out.is_error
                && out.text.contains("read-only directory")
                && out.text.contains("[effects: none]"),
            "expected read-only directory rejection for {payload}, got: {}",
            out.text
        );
    }
    assert_eq!(
        fs::read_to_string(&locked_file).expect("read"),
        "version = 1\n"
    );
    assert!(!locked_dir.join("new.toml").exists());

    // 2. Writes to sibling writable directory still succeed.
    let ok_req = parse_apply_edits_from_json(
        &json!({ "edits": [{ "path": "writable/app.rs", "hunks": [{ "target": "fn main() {}", "replacement": "fn main() { /* ok */ }" }] }] }),
        default_cfg().inline_max_bytes,
    )
    .expect("valid writable req");
    let ok_out = run_apply_edits_request_with_read_only_dirs(
        ok_req,
        dir.path(),
        default_cfg(),
        None,
        &ro_dirs,
    )
    .await;
    assert!(!ok_out.is_error, "writable edit failed: {}", ok_out.text);
    assert_eq!(
        fs::read_to_string(&writable_file).expect("read writable"),
        "fn main() { /* ok */ }\n"
    );

    // 3. Lock-held TOCTOU boundary re-verification catches post-plan boundary/read-only violations.
    let args = json!({
        "edits": [{
            "path": "writable/app.rs",
            "hunks": [{ "target": "/* ok */", "replacement": "/* toctou */" }]
        }]
    });
    let batch = prepare_batch_entries(&args, dir.path(), default_cfg()).expect("prepare");
    let (plans, errs) =
        plan_batch_entries(&batch.all_entries, Default::default(), &Default::default());
    assert!(errs.is_empty(), "plan errs: {errs:?}");

    let (norm_ws, canon_ws) = anchor_workspace_boundary(dir.path());
    let (norm_ro_writable, canon_ro_writable) = anchor_workspace_boundary(&writable_dir);

    // Simulate writable_dir being protected or plan escaping a tighter boundary under lock.
    let ro_hit = verify_plans_boundaries_under_lock(
        plans.clone(),
        &LockBoundaryPolicy {
            writable_roots: Some(&[(norm_ws.clone(), canon_ws.clone())]),
            read_only_dirs: &[(norm_ro_writable, canon_ro_writable)],
        },
    );
    assert_eq!(ro_hit.stale_count, 1);
    assert!(
        ro_hit.errors[0].contains("read-only directory")
            && ro_hit.errors[0].contains("TOCTOU guard"),
        "unexpected ro TOCTOU error: {:?}",
        ro_hit.errors
    );

    let (norm_locked, canon_locked) = anchor_workspace_boundary(&locked_dir);
    let cwd_escape = verify_plans_boundaries_under_lock(
        plans,
        &LockBoundaryPolicy {
            writable_roots: Some(&[(norm_locked, canon_locked)]),
            read_only_dirs: &[],
        },
    );
    assert_eq!(cwd_escape.stale_count, 1);
    assert!(
        cwd_escape.errors[0].contains("escaped workspace cwd")
            && cwd_escape.errors[0].contains("TOCTOU boundary guard"),
        "unexpected cwd TOCTOU error: {:?}",
        cwd_escape.errors
    );
}

#[tokio::test]
async fn create_overwrite_over_out_of_workspace_symlink_matches_dry_run_and_commit() {
    use crate::commit::cas::{LockBoundaryPolicy, verify_plans_boundaries_under_lock};
    use crate::commit::fs_ops::anchor_workspace_boundary;

    let root = TestDir::new("create-overwrite-symlink-parity");
    let workspace = root.path().join("workspace");
    let outside = root.path().join("outside");
    fs::create_dir_all(&workspace).expect("mkdir workspace");
    fs::create_dir_all(&outside).expect("mkdir outside");

    let out_file = outside.join("secret.txt");
    fs::write(&out_file, "secret = 1\n").expect("seed outside");

    let mk_file_link = |orig: &std::path::Path, link: &std::path::Path| {
        std::os::windows::fs::symlink_file(orig, link)
    };

    let replace_link = workspace.join("replace_link.txt");
    match mk_file_link(&out_file, &replace_link) {
        Ok(()) => {
            let mut create_plan = crate::types::PlannedWrite::new(
                crate::types::PlanKind::Write,
                replace_link.clone(),
                "replace_link.txt".to_string(),
            );
            create_plan.hunk_count = 1;
            create_plan.replace_symlink_entry = true;
            let (norm_ws, canon_ws) = anchor_workspace_boundary(&workspace);
            assert_eq!(
                verify_plans_boundaries_under_lock(
                    vec![create_plan],
                    &LockBoundaryPolicy {
                        writable_roots: Some(&[(norm_ws.clone(), canon_ws.clone())]),
                        read_only_dirs: &[],
                    },
                )
                .stale_count,
                0
            );
            let dry = run_apply_edits_with_outside_cwd(
                json!({
                    "dry_run": true,
                    "edits": [{
                        "path": "replace_link.txt",
                        "create": "replaced = true\n",
                        "overwrite": true
                    }]
                }),
                &workspace,
                default_cfg(),
                false,
            )
            .await;
            assert!(
                !dry.is_error,
                "dry_run create+overwrite over symlink must succeed: {}",
                dry.text
            );

            let real = run_apply_edits_with_outside_cwd(
                json!({
                    "edits": [{
                        "path": "replace_link.txt",
                        "create": "replaced = true\n",
                        "overwrite": true
                    }]
                }),
                &workspace,
                default_cfg(),
                false,
            )
            .await;
            assert!(
                !real.is_error,
                "real commit create+overwrite over symlink must match dry_run: {}",
                real.text
            );
            let meta = fs::symlink_metadata(&replace_link).expect("meta after replace");
            assert!(
                !meta.file_type().is_symlink(),
                "symlink entry must be replaced with a regular file"
            );
            assert_eq!(
                fs::read_to_string(&replace_link).expect("read replaced"),
                "replaced = true\n"
            );
            assert_eq!(
                fs::read_to_string(&out_file).expect("outside target untouched"),
                "secret = 1\n"
            );
        }
        Err(err) => {
            if !super::require_symlink_or_skip(
                "create_overwrite_over_out_of_workspace_symlink_matches_dry_run_and_commit/replace_link",
                &err,
            ) {
                return;
            }
        }
    }

    let edit_link = workspace.join("edit_link.txt");
    match mk_file_link(&out_file, &edit_link) {
        Ok(()) => {
            let dry_edit = run_apply_edits_with_outside_cwd(
                json!({
                    "dry_run": true,
                    "edits": [{
                        "path": "edit_link.txt",
                        "hunks": [{ "target": "secret = 1", "replacement": "pwn = 1" }]
                    }]
                }),
                &workspace,
                default_cfg(),
                false,
            )
            .await;
            let real_edit = run_apply_edits_with_outside_cwd(
                json!({
                    "edits": [{
                        "path": "edit_link.txt",
                        "hunks": [{ "target": "secret = 1", "replacement": "pwn = 1" }]
                    }]
                }),
                &workspace,
                default_cfg(),
                false,
            )
            .await;
            assert!(dry_edit.is_error && real_edit.is_error);
            assert_eq!(
                fs::read_to_string(&out_file).expect("outside target untouched"),
                "secret = 1\n"
            );
        }
        Err(err) => {
            let _ = super::require_symlink_or_skip(
                "create_overwrite_over_out_of_workspace_symlink_matches_dry_run_and_commit/edit_link",
                &err,
            );
        }
    }
}

#[test]
fn case_only_rename_restores_permissions_and_symlink_on_rollback() {
    use crate::commit::fs_ops::create_file_symlink;
    #[cfg(windows)]
    use crate::commit::fs_ops::resolve_actual_disk_path;
    use crate::commit::transaction::{commit_planned_writes, rollback_committed_receipt};
    use crate::plan::planner::cas_meta_from_fs;
    use crate::types::{PlanKind, PlannedWrite};
    use std::path::Path;

    fn set_readonly(path: &Path, readonly: bool) {
        let Ok(meta) = fs::metadata(path) else {
            return;
        };
        let mut perms = meta.permissions();
        perms.set_readonly(readonly);
        let _ = fs::set_permissions(path, perms);
    }

    struct ClearReadonly(Vec<std::path::PathBuf>);
    impl Drop for ClearReadonly {
        fn drop(&mut self) {
            for p in &self.0 {
                set_readonly(p, false);
            }
        }
    }

    let dir = TestDir::new("case-rename-restore-perms-symlink");
    let src_path = dir.path().join("renamed.txt");
    let dest_path = dir.path().join("Original.txt");
    let _cleanup = ClearReadonly(vec![src_path.clone(), dest_path.clone()]);

    // 1. Permission restoration (unconditional on all platforms, including Windows readonly).
    fs::write(&src_path, "new-content\n").expect("seed src");
    let mut readonly_perms = fs::metadata(&src_path).expect("meta").permissions();
    readonly_perms.set_readonly(true);

    let mut perm_plan = PlannedWrite::new(
        PlanKind::Rename,
        src_path.clone(),
        "renamed.txt".to_string(),
    );
    perm_plan.rename_target_path = Some(dest_path.clone());
    perm_plan.rename_rel_path = Some("Original.txt".to_string());
    perm_plan.is_case_only_rename = true;
    perm_plan.existed = true;
    perm_plan.original_bytes = Some(b"new-content\n".to_vec());
    perm_plan.original_meta = Some(cas_meta_from_fs(
        &fs::metadata(&src_path).expect("orig meta"),
    ));
    perm_plan.new_bytes = b"restored-content\n".to_vec();
    perm_plan.restore_permissions = Some(readonly_perms);

    let receipt = commit_planned_writes(std::slice::from_ref(&perm_plan), &Default::default())
        .expect("case-only rename with restore_permissions must succeed");
    let dest_meta = fs::metadata(&dest_path).expect("dest meta");
    assert!(
        dest_meta.permissions().readonly(),
        "case-only rename rollback must restore readonly permission"
    );
    assert_eq!(
        fs::read(&dest_path).expect("read dest"),
        b"restored-content\n"
    );
    #[cfg(windows)]
    assert_eq!(
        resolve_actual_disk_path(&dest_path),
        Some(dest_path.clone())
    );

    let rb_failures = rollback_committed_receipt(&receipt, &[perm_plan], &Default::default());
    assert!(rb_failures.is_empty(), "rollback failed: {rb_failures:?}");
    assert_eq!(
        fs::read(&src_path).expect("read src after receipt rollback"),
        b"new-content\n"
    );
    assert!(
        !fs::metadata(&src_path)
            .expect("src meta after receipt rollback")
            .permissions()
            .readonly(),
        "receipt rollback must restore writable pre-edit permissions"
    );
    #[cfg(windows)]
    assert_eq!(resolve_actual_disk_path(&src_path), Some(src_path.clone()));

    // 2. Symlink restoration on case-only rename rollback + receipt rollback.
    let target_file = dir.path().join("target.txt");
    fs::write(&target_file, "link-target\n").expect("seed target");
    let probe_link = dir.path().join("probe_link.txt");
    if let Err(err) = create_file_symlink(&target_file, &probe_link) {
        let _ = super::require_symlink_or_skip(
            "case_only_rename_restores_permissions_and_symlink_on_rollback",
            &err,
        );
        return;
    }
    let _ = fs::remove_file(&probe_link);

    let sym_src = dir.path().join("casedlink.txt");
    let sym_dest = dir.path().join("CasedLink.txt");
    fs::write(&sym_src, "replaced-regular\n").expect("seed sym_src");

    let mut sym_plan = PlannedWrite::new(
        PlanKind::Rename,
        sym_src.clone(),
        "casedlink.txt".to_string(),
    );
    sym_plan.rename_target_path = Some(sym_dest.clone());
    sym_plan.rename_rel_path = Some("CasedLink.txt".to_string());
    sym_plan.is_case_only_rename = true;
    sym_plan.existed = true;
    sym_plan.original_bytes = Some(b"replaced-regular\n".to_vec());
    sym_plan.original_meta = Some(cas_meta_from_fs(
        &fs::metadata(&sym_src).expect("sym_src meta"),
    ));
    sym_plan.restore_link = Some(target_file.clone());

    let sym_receipt = commit_planned_writes(std::slice::from_ref(&sym_plan), &Default::default())
        .expect("case-only rename with restore_link must succeed");
    let sym_meta = fs::symlink_metadata(&sym_dest).expect("sym_dest meta");
    assert!(
        sym_meta.file_type().is_symlink(),
        "case-only rename must restore symlink entry"
    );
    assert_eq!(fs::read_link(&sym_dest).expect("read_link"), target_file);
    #[cfg(windows)]
    assert_eq!(resolve_actual_disk_path(&sym_dest), Some(sym_dest.clone()));

    let sym_rb_failures =
        rollback_committed_receipt(&sym_receipt, &[sym_plan], &Default::default());
    assert!(
        sym_rb_failures.is_empty(),
        "symlink receipt rollback failed: {sym_rb_failures:?}"
    );
    let restored_meta = fs::symlink_metadata(&sym_src).expect("restored meta");
    assert!(
        !restored_meta.file_type().is_symlink(),
        "receipt rollback must restore regular file instead of keeping symlink"
    );
    assert_eq!(
        fs::read(&sym_src).expect("read restored regular"),
        b"replaced-regular\n"
    );
    #[cfg(windows)]
    assert_eq!(resolve_actual_disk_path(&sym_src), Some(sym_src.clone()));
}

#[test]
fn rollback_case_rename_with_edits_atomic_backup_restore_and_recovery_preservation() {
    use crate::commit::CommitWriteError;
    use crate::commit::fs_ops::resolve_actual_disk_path;
    use crate::commit::transaction::{commit_planned_writes, rollback_committed_receipt};
    use crate::plan::planner::cas_meta_from_fs;
    use crate::types::{PlanKind, PlannedWrite};
    use std::path::PathBuf;

    let dir = TestDir::new("rollback-mutants-hardening");

    // 1. Case-only rename WITH hunk_count > 0 must restore BOTH original casing and original bytes
    //    (guards `plan.hunk_count == 0` in `rollback.rs` CaseRenamed branch).
    let case_src = dir.path().join("foo.rs");
    let case_dest = dir.path().join("Foo.rs");
    let orig_bytes = b"orig\n";
    let edited_bytes = b"edited\n";
    fs::write(&case_src, orig_bytes).expect("seed foo.rs");

    let mut case_plan = PlannedWrite::new(PlanKind::Rename, case_src.clone(), "foo.rs".to_string());
    case_plan.rename_target_path = Some(case_dest.clone());
    case_plan.rename_rel_path = Some("Foo.rs".to_string());
    case_plan.is_case_only_rename = true;
    case_plan.existed = true;
    case_plan.original_bytes = Some(orig_bytes.to_vec());
    case_plan.original_meta = Some(cas_meta_from_fs(&fs::metadata(&case_src).expect("meta")));
    case_plan.new_bytes = edited_bytes.to_vec();
    case_plan.hunk_count = 1;

    let receipt = commit_planned_writes(std::slice::from_ref(&case_plan), &Default::default())
        .expect("case rename + edit commit succeeds");
    assert_eq!(
        fs::read(&case_dest).expect("read edited dest"),
        edited_bytes
    );
    #[cfg(windows)]
    assert_eq!(
        resolve_actual_disk_path(&case_dest),
        Some(case_dest.clone())
    );

    let failures = rollback_committed_receipt(&receipt, &[case_plan], &Default::default());
    assert!(
        failures.is_empty(),
        "case rename + edit rollback failed: {failures:?}"
    );
    assert_eq!(
        fs::read(&case_src).expect("read restored src"),
        orig_bytes,
        "rollback must restore original_bytes instead of keeping edited backup"
    );
    #[cfg(windows)]
    assert_eq!(resolve_actual_disk_path(&case_src), Some(case_src.clone()));

    // 2. Mid-tx rollback via hook where CaseRenamed (hunk_count = 1) holds a `.agy-bak` hop path
    //    must exercise `try_restore_backup` cleanly with 0 rollback_failures.
    let mid_src = dir.path().join("mid.rs");
    let mid_dest = dir.path().join("Mid.rs");
    let fail_target = dir.path().join("fail_step.rs");
    fs::write(&mid_src, orig_bytes).expect("seed mid.rs");

    let mut mid_case = PlannedWrite::new(PlanKind::Rename, mid_src.clone(), "mid.rs".to_string());
    mid_case.rename_target_path = Some(mid_dest.clone());
    mid_case.rename_rel_path = Some("Mid.rs".to_string());
    mid_case.is_case_only_rename = true;
    mid_case.existed = true;
    mid_case.original_bytes = Some(orig_bytes.to_vec());
    mid_case.original_meta = Some(cas_meta_from_fs(&fs::metadata(&mid_src).expect("meta")));
    mid_case.new_bytes = edited_bytes.to_vec();
    mid_case.hunk_count = 1;

    let mut fail_write = PlannedWrite::new(
        PlanKind::Write,
        fail_target.clone(),
        "fail_step.rs".to_string(),
    );
    fail_write.existed = false;
    fail_write.created = true;
    fail_write.new_bytes = b"never\n".to_vec();

    let err = commit_planned_writes_with_hook(&[mid_case, fail_write], |path| {
        if path == fail_target {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "injected fail",
            ))
        } else {
            Ok(())
        }
    })
    .expect_err("second step hook failure must abort tx");
    let CommitWriteError {
        rollback_failures, ..
    } = err;
    assert!(
        rollback_failures.is_empty(),
        "mid-tx CaseRenamed backup restore must succeed cleanly: {rollback_failures:?}"
    );
    assert_eq!(fs::read(&mid_src).expect("restored mid.rs"), orig_bytes);
    #[cfg(windows)]
    assert_eq!(resolve_actual_disk_path(&mid_src), Some(mid_src.clone()));
    assert!(!fail_target.exists());

    let count_bak_files = |root: &std::path::Path| -> Vec<PathBuf> {
        fs::read_dir(root)
            .expect("read_dir")
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.to_string_lossy().contains(".agy-bak-"))
            .collect()
    };
    assert!(
        count_bak_files(dir.path()).is_empty(),
        "unexpected leftover backup files after clean rollbacks"
    );

    // 3A. Failed rollback of existing `Written` and overwritten `RenameWritten` must preserve `.agy-bak`.
    let w_dir = dir.path().join("preserve_ok");
    fs::create_dir_all(&w_dir).expect("mkdir preserve_ok");
    let w_file = w_dir.join("w.txt");
    fs::write(&w_file, b"orig_w\n").expect("seed w.txt");
    let mut w_plan = PlannedWrite::new(PlanKind::Write, w_file.clone(), "w.txt".to_string());
    w_plan.existed = true;
    w_plan.original_bytes = Some(b"orig_w\n".to_vec());
    w_plan.original_meta = Some(cas_meta_from_fs(&fs::metadata(&w_file).expect("meta")));
    w_plan.new_bytes = b"new_w\n".to_vec();
    let w_receipt = commit_planned_writes(std::slice::from_ref(&w_plan), &Default::default())
        .expect("commit w_plan");
    fs::remove_file(&w_file).expect("remove w.txt");
    fs::create_dir_all(w_file.join("blocker")).expect("replace w.txt with non-empty dir");
    let w_failures = rollback_committed_receipt(&w_receipt, &[w_plan], &Default::default());
    assert_eq!(w_failures.len(), 1);
    assert!(
        w_failures[0].reason.contains("(backup preserved at "),
        "expected preserved backup hint: {:?}",
        w_failures
    );
    let w_baks = count_bak_files(&w_dir);
    assert_eq!(
        w_baks.len(),
        1,
        "expected 1 preserved Written backup: {w_baks:?}"
    );
    assert_eq!(fs::read(&w_baks[0]).expect("read w bak"), b"orig_w\n");

    let rw_dir = dir.path().join("preserve_rw");
    fs::create_dir_all(&rw_dir).expect("mkdir preserve_rw");
    let rw_src = rw_dir.join("src.txt");
    let rw_dst = rw_dir.join("dst.txt");
    fs::write(&rw_src, b"orig_src\n").expect("seed src");
    fs::write(&rw_dst, b"orig_dst\n").expect("seed dst");
    let mut rw_plan = PlannedWrite::new(PlanKind::Rename, rw_src.clone(), "src.txt".to_string());
    rw_plan.rename_target_path = Some(rw_dst.clone());
    rw_plan.rename_rel_path = Some("dst.txt".to_string());
    rw_plan.existed = true;
    rw_plan.original_bytes = Some(b"orig_src\n".to_vec());
    rw_plan.original_meta = Some(cas_meta_from_fs(&fs::metadata(&rw_src).expect("src meta")));
    rw_plan.dest_existed = true;
    rw_plan.dest_original_bytes = Some(b"orig_dst\n".to_vec());
    rw_plan.dest_original_meta = Some(cas_meta_from_fs(&fs::metadata(&rw_dst).expect("dst meta")));
    rw_plan.new_bytes = b"orig_src\n".to_vec();
    let rw_receipt = commit_planned_writes(std::slice::from_ref(&rw_plan), &Default::default())
        .expect("commit rw_plan");
    fs::remove_file(&rw_dst).expect("remove dst");
    fs::create_dir_all(rw_dst.join("blocker")).expect("replace dst with non-empty dir");
    let rw_failures = rollback_committed_receipt(&rw_receipt, &[rw_plan], &Default::default());
    assert_eq!(rw_failures.len(), 1);
    assert!(
        rw_failures[0].reason.contains("(backup preserved at "),
        "expected preserved backup hint on RenameWritten: {:?}",
        rw_failures
    );
    let rw_baks = count_bak_files(&rw_dir);
    assert_eq!(
        rw_baks.len(),
        1,
        "expected 1 preserved RenameWritten backup: {rw_baks:?}"
    );
    assert_eq!(fs::read(&rw_baks[0]).expect("read rw bak"), b"orig_dst\n");

    // 3B. Negative exclusion matrix: when `!existed`, `dest_was_vacated_in_batch`, or
    //     `original_symlink_target.is_some()` (for Written / RenameWritten), failed rollback must NOT
    //     write bogus `.agy-bak` recovery files even if original_bytes is populated.
    let no_bak_w_dir = dir.path().join("no_bak_w");
    fs::create_dir_all(&no_bak_w_dir).expect("mkdir no_bak_w");
    for (idx, (existed, vacated, sym)) in [
        (false, false, None),
        (true, true, None),
        (true, false, Some(PathBuf::from("dummy_target"))),
    ]
    .into_iter()
    .enumerate()
    {
        let p_path = no_bak_w_dir.join(format!("f_{idx}.txt"));
        if existed && !vacated {
            fs::write(&p_path, b"seed\n").expect("seed");
        }
        let mut plan = PlannedWrite::new(PlanKind::Write, p_path.clone(), format!("f_{idx}.txt"));
        plan.existed = existed;
        plan.dest_was_vacated_in_batch = vacated;
        plan.original_symlink_target = sym;
        plan.original_bytes = Some(b"bogus_orig\n".to_vec());
        plan.created = !existed;
        plan.replace_symlink_entry = plan.original_symlink_target.is_some();
        plan.new_bytes = b"written\n".to_vec();
        let rec = commit_planned_writes(std::slice::from_ref(&plan), &Default::default())
            .expect("commit no_bak_w plan");
        fs::remove_file(&p_path).expect("remove file");
        fs::create_dir_all(p_path.join("blocker")).expect("replace with non-empty dir");
        let errs = rollback_committed_receipt(&rec, &[plan], &Default::default());
        assert!(
            !errs.is_empty(),
            "case {idx} rollback must fail on blocker dir"
        );
        assert!(
            !errs[0].reason.contains("(backup preserved at "),
            "case {idx} must NOT preserve recovery backup: {:?}",
            errs
        );
        assert!(
            count_bak_files(&no_bak_w_dir).is_empty(),
            "case {idx} created unexpected .agy-bak"
        );
    }

    let no_bak_rw_dir = dir.path().join("no_bak_rw");
    fs::create_dir_all(&no_bak_rw_dir).expect("mkdir no_bak_rw");
    for (idx, (dest_existed, vacated, sym)) in [
        (false, false, None),
        (true, true, None),
        (true, false, Some(PathBuf::from("dummy_target"))),
    ]
    .into_iter()
    .enumerate()
    {
        let s_path = no_bak_rw_dir.join(format!("src_{idx}.txt"));
        let d_path = no_bak_rw_dir.join(format!("dst_{idx}.txt"));
        fs::write(&s_path, b"src_bytes\n").expect("seed s_path");
        if dest_existed && !vacated {
            fs::write(&d_path, b"seed_dst\n").expect("seed d_path");
        }
        let mut plan =
            PlannedWrite::new(PlanKind::Rename, s_path.clone(), format!("src_{idx}.txt"));
        plan.rename_target_path = Some(d_path.clone());
        plan.rename_rel_path = Some(format!("dst_{idx}.txt"));
        plan.existed = true;
        plan.original_bytes = Some(b"src_bytes\n".to_vec());
        plan.original_meta = Some(cas_meta_from_fs(&fs::metadata(&s_path).expect("src meta")));
        plan.dest_existed = dest_existed;
        plan.dest_was_vacated_in_batch = vacated;
        plan.dest_original_symlink_target = sym;
        plan.dest_original_bytes = Some(b"bogus_dst\n".to_vec());
        plan.new_bytes = b"src_bytes\n".to_vec();
        let rec = commit_planned_writes(std::slice::from_ref(&plan), &Default::default())
            .expect("commit no_bak_rw plan");
        fs::remove_file(&d_path).expect("remove d_path");
        fs::create_dir_all(d_path.join("blocker")).expect("replace d_path with non-empty dir");
        let errs = rollback_committed_receipt(&rec, &[plan], &Default::default());
        assert!(
            !errs.is_empty(),
            "rw case {idx} rollback must fail on blocker dir"
        );
        assert!(
            !errs
                .iter()
                .any(|e| e.reason.contains("(backup preserved at ")),
            "rw case {idx} must NOT preserve recovery backup: {:?}",
            errs
        );
        assert!(
            count_bak_files(&no_bak_rw_dir).is_empty(),
            "rw case {idx} created unexpected .agy-bak"
        );
    }
}

#[tokio::test]
async fn trailing_separator_directory_paths_rejected_before_disk_io() {
    let dir = TestDir::new("trailing-sep");
    let existing = dir.path().join("ok.txt");
    fs::write(&existing, "hello = 1\n").expect("seed ok.txt");

    for bad_path in ["dir/", r"dir\"] {
        let out = run_apply_edits(
            json!({
                "edits": [{ "path": bad_path, "create": "nope\n" }]
            }),
            dir.path(),
            default_cfg(),
        )
        .await;
        assert!(
            out.is_error
                && out
                    .text
                    .contains("'path' looks like a directory path (trailing separator)")
                && out.text.contains("[effects: none]"),
            "expected directory trailing separator rejection for path {bad_path:?}, got: {}",
            out.text
        );
        assert!(
            !dir.path().join("dir").exists(),
            "directory path {bad_path:?} must be rejected before creating anything on disk"
        );
    }

    for bad_ren in ["out/", r"out\"] {
        let out = run_apply_edits(
            json!({
                "edits": [{ "path": "ok.txt", "rename_to": bad_ren }]
            }),
            dir.path(),
            default_cfg(),
        )
        .await;
        assert!(
            out.is_error
                && out
                    .text
                    .contains("'rename_to' looks like a directory path (trailing separator)")
                && out.text.contains("[effects: none]"),
            "expected directory trailing separator rejection for rename_to {bad_ren:?}, got: {}",
            out.text
        );
        assert!(
            existing.exists(),
            "source must remain untouched after rejected rename_to {bad_ren:?}"
        );
        assert!(
            !dir.path().join("out").exists(),
            "destination directory {bad_ren:?} must not be created on disk"
        );
    }
    assert_eq!(fs::read_to_string(&existing).expect("read"), "hello = 1\n");
}
