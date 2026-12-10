//! Cross-process edit lock, effect-tag semantics, and Windows handle-lock regression tests.

use super::{TestDir, default_cfg};
use crate::commit::file_lock::acquire_for_paths_with_timeout;
use crate::commit::fs_ops::{CappedReadError, read_file_bytes_capped};
use crate::commit::rollback::clean_backup_files_collect_warnings;
use crate::commit::transaction::restore_regular_file_bytes;
use crate::commit::{CommitWriteError, RollbackFailure};
use crate::render::format::{format_cleanup_warnings_section, format_write_failure_text};
use crate::run_apply_edits;
use agyrs_core::process::find_windows_git_bash;
use serde_json::json;
use std::fs;
use std::time::Duration;

#[cfg(windows)]
use crate::commit::fs_ops::rename_with_retry;
#[cfg(windows)]
use std::fs::OpenOptions;
#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;
#[cfg(windows)]
use std::path::Path;

#[cfg(windows)]
fn set_readonly(path: &Path, readonly: bool) {
    let mut perms = fs::metadata(path).expect("meta").permissions();
    perms.set_readonly(readonly);
    fs::set_permissions(path, perms).expect("set_permissions");
}

#[cfg(windows)]
fn assert_no_temp_residue(dir: &Path) {
    for entry in fs::read_dir(dir).expect("read_dir").flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        assert!(
            !name.contains(".agy-tmp") && !name.contains(".agy-bak") && !name.contains(".agy-rb"),
            "unexpected temp/backup residue left behind: {name}"
        );
    }
}

#[cfg(windows)]
#[tokio::test]
async fn windows_readonly_file_rejected_with_zero_temp_residue() {
    let dir = TestDir::new("win-readonly-w1d");
    let target = dir.path().join("readonly.txt");
    let orig = b"immutable content\r\n";
    fs::write(&target, orig).expect("write readonly target");
    set_readonly(&target, true);

    let out = run_apply_edits(
        json!({
            "edits": [{
                "path": "readonly.txt",
                "hunks": [{ "target": "immutable", "replacement": "mutated" }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;

    let still_readonly = fs::metadata(&target)
        .expect("meta after")
        .permissions()
        .readonly();
    let bytes_after = fs::read(&target).expect("read after");
    set_readonly(&target, false);

    assert!(out.is_error, "editing read-only file must fail");
    assert!(
        out.text.contains("[effects: none]"),
        "expected [effects: none] on read-only rejection: {}",
        out.text
    );
    assert!(
        !out.text.contains("agyrs file-locks") && !out.text.contains("Windows file lock suspected"),
        "read-only rejection must not emit false Windows process-lock hint: {}",
        out.text
    );
    assert_eq!(bytes_after, orig, "read-only file bytes must remain intact");
    assert!(still_readonly, "read-only attribute must be preserved");
    assert_no_temp_residue(dir.path());
}

#[cfg(windows)]
#[tokio::test]
async fn windows_exclusive_handle_lock_rejected_cleanly() {
    let dir = TestDir::new("win-exclusive-w1e1");
    let target = dir.path().join("exclusive.txt");
    let orig = b"exclusive locked payload\r\n";
    fs::write(&target, orig).expect("write target");

    let locked_handle = OpenOptions::new()
        .read(true)
        .write(true)
        .truncate(false)
        .share_mode(0)
        .open(&target)
        .expect("open exclusive handle");

    let out = run_apply_edits(
        json!({
            "edits": [{
                "path": "exclusive.txt",
                "hunks": [{ "target": "exclusive", "replacement": "unlocked" }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;

    drop(locked_handle);

    assert!(out.is_error, "editing exclusively locked file must fail");
    assert!(
        out.text.contains("[effects: none]"),
        "expected [effects: none] on exclusive-lock rejection: {}",
        out.text
    );
    assert_eq!(
        fs::read(&target).expect("read after unlock"),
        orig,
        "original bytes must remain intact"
    );
    assert_no_temp_residue(dir.path());
}

#[cfg(windows)]
#[tokio::test]
async fn windows_read_share_without_delete_fails_rename_and_cleans_up() {
    let dir = TestDir::new("win-readshare-w1e2");
    let target = dir.path().join("read_shared.txt");
    let orig = b"read-share without delete\r\n";
    fs::write(&target, orig).expect("write target");

    // FILE_SHARE_READ = 1 (omits FILE_SHARE_DELETE = 4): allows Phase 1 read and Phase 2 CAS,
    // then forces Phase 2 atomic backup rename to fail deterministically.
    let read_handle = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&target)
        .expect("open FILE_SHARE_READ handle");

    let out = run_apply_edits(
        json!({
            "edits": [{
                "path": "read_shared.txt",
                "hunks": [{ "target": "without delete", "replacement": "mutated" }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;

    drop(read_handle);

    assert!(
        out.is_error,
        "atomic rename without FILE_SHARE_DELETE must fail"
    );
    assert!(
        out.text
            .contains("Write failed (changes rolled back) [effects: none]:"),
        "expected clean rollback write-failure header: {}",
        out.text
    );
    assert_eq!(
        fs::read(&target).expect("read after unlock"),
        orig,
        "original bytes must remain intact"
    );
    assert_no_temp_residue(dir.path());
}

#[cfg(windows)]
#[test]
fn windows_file_lock_does_not_block_concurrent_reads() {
    let dir = TestDir::new("win-lock-reads-w1h");
    let target = dir.path().join("shared.txt");
    let orig = b"readable while edit lock held\r\n";
    fs::write(&target, orig).expect("write target");

    let guard = acquire_for_paths_with_timeout(&[target.as_path()], Duration::from_secs(5))
        .expect("acquire initial file lock");

    let read_while_locked =
        fs::read(&target).expect("concurrent read must succeed while file lock is held");
    assert_eq!(read_while_locked, orig);

    let contended = acquire_for_paths_with_timeout(&[target.as_path()], Duration::from_millis(80));
    assert!(
        contended.is_err(),
        "second lock on same path must time out while first guard is held"
    );

    drop(guard);

    let _reacquired = acquire_for_paths_with_timeout(&[target.as_path()], Duration::from_secs(5))
        .expect("lock must succeed immediately after releasing first guard");
}

#[tokio::test]
async fn file_lock_contention_timeout_recovery_and_dry_run_bypass() {
    let dir = TestDir::new("lock-contention");
    let target_a = dir.path().join("alpha.txt");
    let target_b = dir.path().join("beta.txt");
    fs::write(&target_a, "alpha = 1\n").expect("write alpha");
    fs::write(&target_b, "beta = 1\n").expect("write beta");

    // Empty path list returns immediately without touching disk.
    let empty_guard = acquire_for_paths_with_timeout(&[], Duration::from_millis(10));
    assert!(empty_guard.is_ok());

    let guard = acquire_for_paths_with_timeout(
        &[target_a.as_path(), target_b.as_path()],
        Duration::from_secs(5),
    )
    .expect("acquire lock on alpha + beta");

    // Reversed path order still contends cleanly on the same sorted slot set and times out.
    let err = acquire_for_paths_with_timeout(
        &[target_b.as_path(), target_a.as_path()],
        Duration::from_millis(80),
    )
    .expect_err("contended lock acquisition must time out");
    assert!(
        err.contains("another process is currently editing target file(s)"),
        "unexpected lock timeout error: {err}"
    );

    // dry_run: true must never acquire write locks or modify disk.
    let dry = run_apply_edits(
        json!({
            "dry_run": true,
            "edits": [{
                "path": "alpha.txt",
                "hunks": [{ "target": "alpha = 1", "replacement": "alpha = 2" }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        !dry.is_error,
        "dry_run must not block on write lock: {}",
        dry.text
    );
    assert!(dry.text.contains("Dry run validated 1 file(s)"));
    assert_eq!(
        fs::read_to_string(&target_a).expect("read alpha"),
        "alpha = 1\n"
    );

    drop(guard);

    // Lock acquisition and live apply recover immediately after guard release.
    let reacquired = acquire_for_paths_with_timeout(&[target_a.as_path()], Duration::from_secs(5))
        .expect("reacquire after drop must succeed");
    drop(reacquired);

    let live = run_apply_edits(
        json!({
            "edits": [{
                "path": "alpha.txt",
                "hunks": [{ "target": "alpha = 1", "replacement": "alpha = 2" }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        !live.is_error,
        "live edit after unlock failed: {}",
        live.text
    );
    assert_eq!(
        fs::read_to_string(&target_a).expect("read alpha"),
        "alpha = 2\n"
    );
}

#[tokio::test]
async fn apply_edits_effects_tags_on_abort_rollback_and_forward_verify_failure() {
    let dir = TestDir::new("effects-tags");
    let file = dir.path().join("app.txt");
    fs::write(&file, "alpha = 1\n").expect("write app.txt");

    // 1. Atomic abort (best_effort = false)
    let atomic_abort = run_apply_edits(
        json!({
            "edits": [{
                "path": "app.txt",
                "hunks": [{ "target": "missing", "replacement": "x" }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(atomic_abort.is_error);
    assert_eq!(
        atomic_abort.structured_content.as_ref().unwrap()["effects"],
        "none"
    );
    assert!(
        atomic_abort
            .text
            .starts_with("Atomic edit aborted (0 files modified) [effects: none]:"),
        "unexpected atomic abort header: {}",
        atomic_abort.text
    );
    assert_eq!(fs::read_to_string(&file).expect("read"), "alpha = 1\n");

    // 2. Best-effort abort when all files fail
    let best_effort_abort = run_apply_edits(
        json!({
            "best_effort": true,
            "edits": [{
                "path": "app.txt",
                "hunks": [{ "target": "missing", "replacement": "x" }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(best_effort_abort.is_error);
    assert!(
        best_effort_abort
            .text
            .starts_with("Edit aborted (0 files modified) [effects: none]:"),
        "unexpected best-effort abort header: {}",
        best_effort_abort.text
    );
    assert_eq!(fs::read_to_string(&file).expect("read"), "alpha = 1\n");

    let fail_cmd = if cfg!(windows) && find_windows_git_bash().is_none() {
        "echo check-failed 1>&2 & exit /b 1"
    } else {
        "echo check-failed >&2; exit 1"
    };

    // 3. Inline verify failure with rollback_on_verify_fail = true
    let rolled_back = run_apply_edits(
        json!({
            "edits": [{
                "path": "app.txt",
                "hunks": [{ "target": "alpha = 1", "replacement": "alpha = 2" }]
            }],
            "verify": fail_cmd,
            "rollback_on_verify_fail": true
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(rolled_back.is_error);
    assert!(
        rolled_back
            .text
            .contains("Verify failed — rolled back 1 file(s) to pre-edit state. [effects: none]"),
        "missing clean rollback effects tag: {}",
        rolled_back.text
    );
    assert!(!rolled_back.text.contains("[effects: applied"));
    let data = rolled_back.structured_content.as_ref().unwrap();
    assert_eq!(data["effects"], "none");
    assert_eq!(data["verify_status"], "failed");
    assert_eq!(fs::read_to_string(&file).expect("read"), "alpha = 1\n");

    // 4. Inline verify failure with rollback_on_verify_fail = false keeps is_error == false
    let fix_forward = run_apply_edits(
        json!({
            "edits": [{
                "path": "app.txt",
                "hunks": [{ "target": "alpha = 1", "replacement": "alpha = 2" }]
            }],
            "verify": fail_cmd
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        !fix_forward.is_error,
        "committed edit with failed inline verify must keep is_error == false: {}",
        fix_forward.text
    );
    let data = fix_forward.structured_content.as_ref().unwrap();
    assert_eq!(data["effects"], "applied");
    assert_eq!(data["verify_status"], "failed");
    let first_line = fix_forward.text.lines().next().unwrap_or("");
    assert!(
        first_line.contains("[VERIFY FAIL") && first_line.contains("— fix before proceeding]"),
        "expected prominent line-1 VERIFY FAIL badge, got first line: {first_line:?}\nfull:\n{}",
        fix_forward.text
    );
    assert!(fix_forward.text.contains("Verify [FAIL"));
    assert!(
        fix_forward
            .text
            .contains("[effects: applied — edits committed; do NOT re-apply, fix forward]:"),
        "missing fix-forward effects tag: {}",
        fix_forward.text
    );
    assert_eq!(fs::read_to_string(&file).expect("read"), "alpha = 2\n");

    // 5. Passing inline verify keeps standard Verify header without fix-forward tag or fail badge
    let passed = run_apply_edits(
        json!({
            "edits": [{
                "path": "app.txt",
                "hunks": [{ "target": "alpha = 2", "replacement": "alpha = 3" }]
            }],
            "verify": "echo check-ok"
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!passed.is_error, "expected pass: {}", passed.text);
    assert!(passed.text.contains("Verify [PASS"));
    assert!(!passed.text.contains("[effects: applied"));
    assert!(!passed.text.contains("fix before proceeding"));
    assert_eq!(fs::read_to_string(&file).expect("read"), "alpha = 3\n");
}

#[test]
fn write_failure_effects_tags_clean_and_incomplete_rollback() {
    let clean = CommitWriteError {
        conflicting_path: None,
        primary_message: "disk full".to_string(),
        rollback_failures: Vec::new(),
        cleanup_warnings: Vec::new(),
    };
    let clean_text = format_write_failure_text(&clean, 9_800);
    assert_eq!(
        clean_text,
        "Write failed (changes rolled back) [effects: none]: disk full"
    );

    let with_cleanup = CommitWriteError {
        conflicting_path: None,
        primary_message: "disk full".to_string(),
        rollback_failures: Vec::new(),
        cleanup_warnings: vec!["leftover backup .a.agy-bak: access denied".to_string()],
    };
    let with_cleanup_text = format_write_failure_text(&with_cleanup, 9_800);
    assert!(
        with_cleanup_text.contains("Cleanup warnings: leftover backup .a.agy-bak"),
        "{with_cleanup_text}"
    );

    let incomplete = CommitWriteError {
        conflicting_path: None,
        primary_message: "a".repeat(200),
        rollback_failures: vec![
            RollbackFailure {
                path: "first.txt".to_string(),
                reason: "permission denied".to_string(),
            },
            RollbackFailure {
                path: "second.txt".to_string(),
                reason: "access denied".to_string(),
            },
        ],
        cleanup_warnings: Vec::new(),
    };
    let expected_prefix = "Write failed (incomplete rollback; 2 rollback failure(s); workspace may be partially modified) [effects: unknown — inspect disk state before retrying]: ";
    assert!(incomplete.to_string().starts_with(expected_prefix));
    assert!(format_write_failure_text(&incomplete, 9_800).starts_with(expected_prefix));

    let tight = format_write_failure_text(&incomplete, 320);
    assert!(tight.len() <= 320);
    assert!(
        tight.starts_with(expected_prefix),
        "truncated write-failure header drifted: {tight}"
    );
}

#[cfg(windows)]
#[tokio::test]
async fn windows_transient_read_share_lock_retries_and_commits_cleanly() {
    let dir = TestDir::new("win-transient-lock-retry");
    let target = dir.path().join("transient.txt");
    fs::write(&target, "before_retry\r\n").expect("seed target");

    // Hold FILE_SHARE_READ without FILE_SHARE_DELETE briefly (10ms) so initial rename hits
    // ERROR_SHARING_VIOLATION and succeeds inside the bounded 35ms retry window.
    let read_handle = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&target)
        .expect("open FILE_SHARE_READ handle");

    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let b2 = std::sync::Arc::clone(&barrier);
    let releaser = std::thread::spawn(move || {
        b2.wait();
        std::thread::sleep(Duration::from_millis(5));
        drop(read_handle);
    });
    barrier.wait();

    let src_dst = dir.path().join("transient_renamed.txt");
    rename_with_retry(&target, &src_dst).expect("transient sharing lock must recover within retry");
    releaser.join().expect("join releaser");
    assert_eq!(
        fs::read_to_string(&src_dst).expect("read renamed"),
        "before_retry\r\n"
    );
    assert_no_temp_residue(dir.path());

    // Verify Windows lock diagnostics surface reachable CLI `agyrs file-locks` hint when lock persists.
    let persistent = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&src_dst)
        .expect("open persistent handle");
    let out = run_apply_edits(
        json!({
            "edits": [{
                "path": "transient_renamed.txt",
                "hunks": [{ "target": "before_retry", "replacement": "after_retry" }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    drop(persistent);
    assert!(out.is_error);
    assert!(
        out.text.contains("agyrs file-locks"),
        "persistent Windows lock error should guide caller to reachable CLI `agyrs file-locks`: {}",
        out.text
    );
    assert_no_temp_residue(dir.path());
}

#[test]
fn cleanup_backup_failure_surfaces_warning_and_capped_read_enforces_limit() {
    let dir = TestDir::new("cleanup-warn-and-cap");

    // 1. A non-removable backup path (directory) must not be silently swallowed.
    let stubborn_bak = dir.path().join(".stubborn.agy-bak-1");
    fs::create_dir(&stubborn_bak).expect("create stubborn dir");
    let warnings = clean_backup_files_collect_warnings(std::slice::from_ref(&stubborn_bak));
    assert_eq!(
        warnings.len(),
        1,
        "expected 1 cleanup warning: {warnings:?}"
    );
    assert!(warnings[0].contains(".stubborn.agy-bak-1"), "{warnings:?}");
    let section = format_cleanup_warnings_section(&warnings, 1024);
    assert!(section.contains("Cleanup warnings (1 leftover backup file(s))"));
    fs::remove_dir(&stubborn_bak).expect("cleanup stubborn dir");

    // 2. Hard byte-capped read rejects oversized files and directories cleanly.
    let sample = dir.path().join("sample.txt");
    fs::write(&sample, "0123456789abcdef").expect("write sample");
    let (bytes, meta) = read_file_bytes_capped(&sample, 16).expect("exact cap should succeed");
    assert_eq!(bytes.len(), 16);
    assert_eq!(meta.len(), 16);
    assert!(matches!(
        read_file_bytes_capped(&sample, 8),
        Err(CappedReadError::TooLarge {
            actual: 16,
            limit: 8
        })
    ));
    assert!(matches!(
        read_file_bytes_capped(dir.path(), 64),
        Err(CappedReadError::IsDir)
    ));

    // 3. Atomic temp-file rollback swap restores exact original bytes with zero residue
    // and never truncates target on failure.
    let target = dir.path().join("atomic_rb.txt");
    fs::write(&target, "mutated-content-length-24").expect("seed mutated");
    restore_regular_file_bytes(&target, b"original-short")
        .expect("atomic rollback restore must succeed");
    assert_eq!(fs::read(&target).expect("read restored"), b"original-short");
    #[cfg(windows)]
    {
        // Hold FILE_SHARE_READ without FILE_SHARE_DELETE on target: atomic rollback rename fails,
        // and target must remain intact (never truncated in place) with zero temp residue.
        let lock = OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&target)
            .expect("lock target");
        let err = restore_regular_file_bytes(&target, b"different-bytes");
        drop(lock);
        assert!(err.is_err(), "locked target rollback must fail cleanly");
        assert_eq!(
            fs::read(&target).expect("target after failed rollback"),
            b"original-short",
            "failed atomic rollback must never truncate target"
        );
        assert_no_temp_residue(dir.path());

        // Under FILE_SHARE_READ | FILE_SHARE_DELETE (typical AV/indexer reader), rollback
        // must swap atomically via rename rather than deleting target into STATUS_DELETE_PENDING.
        let share_delete_reader = OpenOptions::new()
            .read(true)
            .share_mode(1 | 4) // FILE_SHARE_READ | FILE_SHARE_DELETE
            .open(&target)
            .expect("open share-delete reader");
        restore_regular_file_bytes(&target, b"swapped-under-reader")
            .expect("atomic rollback swap must succeed under FILE_SHARE_READ|DELETE");
        drop(share_delete_reader);
        assert_eq!(
            fs::read(&target).expect("read swapped"),
            b"swapped-under-reader"
        );
        assert_no_temp_residue(dir.path());
    }
}

#[cfg(windows)]
#[tokio::test]
async fn cas_reread_attributes_locks_acquired_after_planning_on_rename_source_or_destination() {
    use crate::{EditServices, LockDiagnostics, LockOwner, run_apply_edits_with_services};
    use agyrs_core::{AstAnalyzer, OutlineSymbol, SyntaxCheckReport};
    use std::future::Future;
    use std::path::PathBuf;
    use std::pin::Pin;
    use std::sync::{Arc, OnceLock};

    struct PostPlanLock {
        path: PathBuf,
        holder: OnceLock<fs::File>,
    }
    impl AstAnalyzer for PostPlanLock {
        fn is_supported_path(&self, _path: &Path) -> bool {
            true
        }
        fn extract_symbols(&self, _path: &Path, _lines: &[&str]) -> Vec<OutlineSymbol> {
            Vec::new()
        }
        fn check_syntax(&self, _path: &Path, _source: &str) -> SyntaxCheckReport {
            // The syntax pass is after plan snapshots and before CAS. Hold a real exclusive
            // handle through CAS, avoiding timing races and production-only test hooks.
            self.holder.get_or_init(|| {
                OpenOptions::new()
                    .read(true)
                    .share_mode(0)
                    .open(&self.path)
                    .expect("hold lock after planning")
            });
            SyntaxCheckReport::unsupported()
        }
    }
    impl LockDiagnostics for PostPlanLock {
        fn owners<'a>(
            &'a self,
            path: &'a Path,
        ) -> Pin<Box<dyn Future<Output = Vec<LockOwner>> + Send + 'a>> {
            assert_eq!(path, self.path);
            Box::pin(async {
                vec![LockOwner {
                    pid: std::process::id(),
                    process_name: "CAS reader".into(),
                    job_id: Some("held-after-plan".into()),
                }]
            })
        }
    }

    let dir = TestDir::new("cas-lock-owner");
    // Expand Windows 8.3 short temp paths (e.g. `RUNNER~1` on GitHub Actions) to match
    // the canonicalized paths reported by `LockDiagnostics::owners` and `file_locks`.
    let canon_dir = agyrs_core::paths::canonicalize_best_effort(dir.path());
    let src = canon_dir.join("before.rs");
    let dst = canon_dir.join("after.rs");
    fs::write(&src, "fn old_source() {}").expect("seed source");
    fs::write(&dst, "fn old_destination() {}").expect("seed destination");
    for path in [&src, &dst] {
        let lock = Arc::new(PostPlanLock {
            path: path.clone(),
            holder: OnceLock::new(),
        });
        let lock_analyzer = Arc::clone(&lock);
        let out = run_apply_edits_with_services(
            json!({"edits":[{"path":"before.rs","rename_to":"after.rs","overwrite":true}]}),
            dir.path(),
            default_cfg(),
            Some(lock_analyzer),
            EditServices {
                lock_diagnostics: Some(lock.as_ref()),
                ..Default::default()
            },
        )
        .await;
        assert!(lock.holder.get().is_some());
        assert!(out.is_error && out.text.contains("[effects: none]"));
        assert!(
            out.text.contains("CAS reader") && out.text.contains("held-after-plan"),
            "{}",
            out.text
        );
        let data = out.structured_content.expect("lock attribution");
        assert_eq!(data["file_locks"][0]["path"].as_str(), path.to_str());
        assert_eq!(data["file_locks"][0]["pid"], std::process::id());
        drop(lock);
        assert_eq!(
            fs::read_to_string(&src).expect("read source"),
            "fn old_source() {}"
        );
        assert_eq!(
            fs::read_to_string(&dst).expect("read destination"),
            "fn old_destination() {}"
        );
    }
}

#[test]
fn format_io_error_only_suggests_file_locks_on_windows_os_sharing_codes() {
    let synthetic = std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        "Target file is read-only: readonly.txt",
    );
    let synthetic_msg = crate::lock_diagnostics::format_io_error(&synthetic);
    assert!(
        !synthetic_msg.contains("agyrs file-locks")
            && !synthetic_msg.contains("Windows file lock suspected"),
        "synthetic PermissionDenied must not suggest process-lock diagnostics: {synthetic_msg}"
    );

    #[cfg(windows)]
    for code in [5, 32, 33] {
        let os_err = std::io::Error::from_raw_os_error(code);
        let os_msg = crate::lock_diagnostics::format_io_error(&os_err);
        assert!(
            os_msg.contains("agyrs file-locks"),
            "Windows OS sharing/access code {code} should include file-locks hint: {os_msg}"
        );
    }
}

#[cfg(windows)]
#[tokio::test]
async fn windows_readonly_delete_and_rename_do_not_emit_process_lock_hint() {
    let dir = TestDir::new("win-ro-no-lock-hint");
    let target = dir.path().join("readonly_del.txt");
    fs::write(&target, "locked\r\n").expect("write target");
    set_readonly(&target, true);

    let del_out = run_apply_edits(
        json!({ "edits": [{ "path": "readonly_del.txt", "delete": true }] }),
        dir.path(),
        default_cfg(),
    )
    .await;
    let ren_out = run_apply_edits(
        json!({ "edits": [{ "path": "readonly_del.txt", "rename_to": "moved.txt" }] }),
        dir.path(),
        default_cfg(),
    )
    .await;
    set_readonly(&target, false);

    for (label, out) in [("delete", del_out), ("rename", ren_out)] {
        assert!(out.is_error, "{label} on read-only file must fail");
        assert!(
            out.text.contains("Target file is read-only")
                && !out.text.contains("agyrs file-locks")
                && !out.text.contains("Windows file lock suspected"),
            "{label} read-only rejection must not emit false process-lock hint: {}",
            out.text
        );
    }
}

#[tokio::test]
async fn windows_8dot3_short_leaf_delete_and_long_create_stay_consistent_across_phases() {
    use crate::commit::cas::verify_plans_unchanged_on_disk;
    use crate::commit::fs_ops::{
        DirCaseCache, resolve_actual_disk_path, resolve_windows_short_alias_path,
    };
    use crate::lock_diagnostics::LockConflicts;
    use crate::plan::planner::cas_meta_from_fs;
    use crate::types::{PlanKind, PlannedWrite};

    fn query_short_leaf(dir: &Path, long_leaf: &str) -> Option<String> {
        let cmd = format!("for %I in ({long_leaf}) do @echo %~sI");
        let output = std::process::Command::new("cmd")
            .args(["/d", "/c", &cmd])
            .current_dir(dir)
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        // Extract only the ASCII leaf segment after the last path separator so non-ASCII
        // ancestor directory names never break UTF-8 decoding under non-UTF-8 OEM code pages.
        let line = output
            .stdout
            .split(|&b| b == b'\r' || b == b'\n')
            .find(|s| !s.is_empty())?;
        let leaf_bytes = line.rsplit(|&b| b == b'\\' || b == b'/').next()?;
        let short_leaf = std::str::from_utf8(leaf_bytes).ok()?.trim().to_owned();
        if !short_leaf.contains('~') || short_leaf.eq_ignore_ascii_case(long_leaf) {
            return None;
        }
        fs::symlink_metadata(dir.join(&short_leaf))
            .is_ok()
            .then_some(short_leaf)
    }

    let dir = TestDir::new("win-8dot3-vacate");
    let canon_dir = agyrs_core::paths::canonicalize_best_effort(dir.path());

    // 1. Literal '~' filenames are never misclassified as 8.3 aliases and keep case-only rename working.
    let tilde_upper = canon_dir.join("Backup~1.txt");
    let tilde_lower = canon_dir.join("backup~1.txt");
    fs::write(&tilde_upper, "tilde-v1\n").expect("seed literal tilde");
    let tilde_cache = DirCaseCache::default();
    assert_eq!(resolve_windows_short_alias_path(&tilde_upper), None);
    assert_eq!(resolve_windows_short_alias_path(&tilde_lower), None);
    assert_eq!(
        tilde_cache.resolve_windows_short_alias_path(&tilde_lower),
        None
    );
    let tilde_ren = run_apply_edits(
        json!({ "edits": [{ "path": "Backup~1.txt", "rename_to": "backup~1.txt" }] }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!tilde_ren.is_error, "{}", tilde_ren.text);
    assert_eq!(resolve_actual_disk_path(&tilde_upper), Some(tilde_lower));

    // 2. Real 8.3 short leaf alias matches its long filename across Phase 0/1/2 vacate paths.
    let long_leaf = "verylongfilename_for_8dot3_test.txt";
    let long_path = canon_dir.join(long_leaf);
    fs::write(&long_path, "seed-v1\n").expect("seed long file");
    let Some(short_leaf) = query_short_leaf(&canon_dir, long_leaf) else {
        eprintln!(
            "[SKIP] windows_8dot3_short_leaf_delete_and_long_create_stay_consistent_across_phases: volume has 8.3 short names disabled"
        );
        return;
    };
    let short_path = canon_dir.join(&short_leaf);

    assert_eq!(
        DirCaseCache::default().resolve_actual_disk_path(&short_path),
        Some(long_path.clone())
    );
    assert_eq!(
        resolve_actual_disk_path(&short_path),
        Some(long_path.clone())
    );
    assert_eq!(
        resolve_windows_short_alias_path(&short_path),
        Some(long_path.clone())
    );

    // Phase 2 CAS vacate matching works directly in both directions (short vacator -> long create, and reverse).
    let meta = cas_meta_from_fs(&fs::symlink_metadata(&short_path).expect("short meta"));
    let mut del_short = PlannedWrite::new(PlanKind::Delete, short_path.clone(), short_leaf.clone());
    del_short.original_bytes = Some(b"seed-v1\n".to_vec());
    del_short.original_meta = Some(meta.clone());
    let mut create_long =
        PlannedWrite::new(PlanKind::Write, long_path.clone(), long_leaf.to_string());
    create_long.existed = false;
    create_long.dest_was_vacated_in_batch = true;
    create_long.new_bytes = b"recreated\n".to_vec();
    create_long.created = true;
    let cas_forward =
        verify_plans_unchanged_on_disk(vec![del_short, create_long], &LockConflicts::default());
    assert_eq!(
        cas_forward.stale_count, 0,
        "errors={:?}",
        cas_forward.errors
    );

    let mut del_long =
        PlannedWrite::new(PlanKind::Delete, long_path.clone(), long_leaf.to_string());
    del_long.original_bytes = Some(b"seed-v1\n".to_vec());
    del_long.original_meta = Some(meta);
    let mut create_short =
        PlannedWrite::new(PlanKind::Write, short_path.clone(), short_leaf.clone());
    create_short.existed = false;
    create_short.dest_was_vacated_in_batch = true;
    create_short.new_bytes = b"recreated\n".to_vec();
    create_short.created = true;
    let cas_reverse =
        verify_plans_unchanged_on_disk(vec![del_long, create_short], &LockConflicts::default());
    assert_eq!(
        cas_reverse.stale_count, 0,
        "errors={:?}",
        cas_reverse.errors
    );

    // End-to-end: delete via 8.3 short leaf + create via long filename in one atomic batch.
    let out_forward = run_apply_edits(
        json!({
            "edits": [
                { "path": short_leaf, "delete": true },
                { "path": long_leaf, "create": "recreated-from-short-delete\n" }
            ]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!out_forward.is_error, "{}", out_forward.text);
    assert_eq!(
        fs::read_to_string(&long_path).expect("read recreated long"),
        "recreated-from-short-delete\n"
    );

    // End-to-end reverse: delete via long filename + create via 8.3 short leaf in one atomic batch.
    if let Some(short_leaf_2) = query_short_leaf(&canon_dir, long_leaf) {
        let out_reverse = run_apply_edits(
            json!({
                "edits": [
                    { "path": long_leaf, "delete": true },
                    { "path": short_leaf_2, "create": "recreated-from-long-delete\n" }
                ]
            }),
            dir.path(),
            default_cfg(),
        )
        .await;
        assert!(!out_reverse.is_error, "{}", out_reverse.text);
        assert_eq!(
            fs::read_to_string(&long_path).expect("read recreated long 2"),
            "recreated-from-long-delete\n"
        );
    }
}

#[cfg(windows)]
#[test]
fn windows_rename_with_retry_fast_fails_on_readonly_target() {
    let dir = TestDir::new("win-ro-rename-fastfail");
    let src = dir.path().join("src.txt");
    let readonly_dst = dir.path().join("readonly_dst.txt");
    fs::write(&src, b"new-payload\n").expect("write src");
    fs::write(&readonly_dst, b"immutable-payload\n").expect("write readonly_dst");
    set_readonly(&readonly_dst, true);

    let err = rename_with_retry(&src, &readonly_dst)
        .expect_err("rename over read-only destination must fail");
    let still_ro = fs::metadata(&readonly_dst)
        .expect("meta dst")
        .permissions()
        .readonly();
    let dst_bytes = fs::read(&readonly_dst).expect("read dst");
    let src_bytes = fs::read(&src).expect("read src");
    set_readonly(&readonly_dst, false);

    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
    assert!(still_ro);
    assert_eq!(dst_bytes, b"immutable-payload\n");
    assert_eq!(src_bytes, b"new-payload\n");
}
