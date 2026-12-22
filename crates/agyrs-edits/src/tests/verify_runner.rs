use super::{TestDir, default_cfg};
use crate::{
    EditServices, VerifyRequest, VerifyResult, VerifyRunner, run_apply_edits_with_services,
};
use agyrs_core::process::ExecOutput;
use agyrs_verify::prepare_executed_verify;
use serde_json::json;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};

struct FixtureRunner {
    calls: AtomicUsize,
    output: String,
    timed_out: bool,
    capture_truncated: bool,
}

impl VerifyRunner for FixtureRunner {
    fn run<'a>(
        &'a self,
        request: VerifyRequest<'a>,
    ) -> Pin<Box<dyn Future<Output = VerifyResult> + Send + 'a>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            let output = ExecOutput {
                stdout: self.output.clone(),
                stderr: "error: test root cause".to_owned(),
                exit_code: Some(9),
                error: None,
                timed_out: self.timed_out,
            };
            VerifyResult {
                executed: prepare_executed_verify(request.command, output, 17, request.max_bytes),
                job_id: None,
                log_id: Some("fixture-log".to_owned()),
                pending_log: None,
                capture_truncated: self.capture_truncated,
            }
        })
    }
}

#[tokio::test]
async fn injected_runner_obeys_rollback_and_exposes_only_reachable_clipped_logs() {
    let dir = TestDir::new("injected-verify");
    let path = dir.path().join("edited.txt");
    for (output, timed_out, captured_short, enabled, rollback, expect_id) in [
        ("small".to_owned(), false, false, true, false, false),
        ("small".to_owned(), false, true, true, false, true),
        ("small".to_owned(), true, false, true, true, true),
        ("error line\n".repeat(1000), false, false, true, false, true),
        ("error line\n".repeat(1000), false, false, true, true, true),
        (
            "error line\n".repeat(1000),
            false,
            false,
            false,
            true,
            false,
        ),
    ] {
        std::fs::write(&path, "before").expect("seed file");
        let runner = FixtureRunner {
            calls: AtomicUsize::new(0),
            output,
            timed_out,
            capture_truncated: captured_short,
        };
        let cfg = default_cfg();
        let limit = cfg.inline_max_bytes;
        let out = run_apply_edits_with_services(
            json!({"edits":[{"path":"edited.txt","hunks":[{"target":"before","replacement":"after"}]}],
                "verify":"dummy", "max_verify_chars":300, "rollback_on_verify_fail":rollback}),
            dir.path(), cfg, None,
            EditServices { verify_runner:Some(&runner), log_read_enabled:enabled, ..Default::default() },
        ).await;
        assert_eq!(runner.calls.load(Ordering::SeqCst), 1);
        assert_eq!(out.is_error, rollback);
        let receipt = out.structured_content.as_ref().expect("receipt");
        assert_eq!(
            receipt["verify"],
            if timed_out { "timed_out" } else { "failed" }
        );
        assert_eq!(receipt["tests"], "unknown");
        if rollback {
            assert_eq!(receipt["write"], "none");
            assert_eq!(receipt["rollback"], "completed");
            assert!(receipt.get("revisions").is_none());
        } else {
            assert_eq!(receipt["write"], "applied");
            assert_eq!(receipt["rollback"], "not_run");
            assert_eq!(
                receipt["revisions"]["edited.txt"],
                agyrs_core::rev::content_rev("after")
            );
        }
        assert!(out.text.len() <= limit);
        assert!(out.text.contains(if rollback {
            "[effects: none]"
        } else {
            "[effects: applied"
        }));
        assert_eq!(
            std::fs::read_to_string(&path).expect("read"),
            if rollback { "before" } else { "after" }
        );
        assert_eq!(out.text.contains("log_id: fixture-log"), expect_id);
        assert_eq!(
            out.structured_content
                .as_ref()
                .and_then(|v| v.get("log_id")),
            expect_id.then_some(&json!("fixture-log"))
        );
    }
}

#[tokio::test]
async fn inline_rollback_accepts_mixed_case_children_of_a_new_directory() {
    let dir = TestDir::new("inline-created-dir-case");
    let runner = FixtureRunner {
        calls: AtomicUsize::new(0),
        output: String::new(),
        timed_out: false,
        capture_truncated: false,
    };
    let out = run_apply_edits_with_services(
        json!({"edits":[
            {"path":"src/a.ts", "create":"a"},
            {"path":"SRC/b.ts", "create":"b"},
            {"path":"XΣ/a.ts", "create":"a"},
            {"path":"xσ/b.ts", "create":"b"},
            {"path":"İ/a.ts", "create":"a"},
            {"path":"i\u{307}/b.ts", "create":"b"}
        ], "verify":"fail", "rollback_on_verify_fail":true}),
        dir.path(),
        default_cfg(),
        None,
        EditServices {
            verify_runner: Some(&runner),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(runner.calls.load(Ordering::SeqCst), 1);
    let receipt = out.structured_content.as_ref().expect("receipt");
    assert_eq!(receipt["rollback"], "completed", "{}", out.text);
    assert_eq!(receipt["write"], "none");
    for name in ["src", "XΣ", "İ", "i\u{307}"] {
        assert!(!dir.path().join(name).exists(), "{name} must be removed");
    }
}

#[tokio::test]
async fn inline_rollback_never_claims_a_verifier_file_in_a_distinct_directory() {
    struct WriteDuringVerify(FixtureRunner);

    impl VerifyRunner for WriteDuringVerify {
        fn run<'a>(
            &'a self,
            request: VerifyRequest<'a>,
        ) -> Pin<Box<dyn Future<Output = VerifyResult> + Send + 'a>> {
            std::fs::write(request.cwd.join("K/a.ts"), "tool").unwrap();
            self.0.run(request)
        }
    }

    let dir = TestDir::new("inline-distinct-dir-case");
    let root = dir.path();
    // The Kelvin sign and Latin K are different NTFS names with identical Rust lowercase.
    std::fs::create_dir(root.join("K")).unwrap();
    let runner = WriteDuringVerify(FixtureRunner {
        calls: AtomicUsize::new(0),
        output: String::new(),
        timed_out: false,
        capture_truncated: false,
    });
    let out = run_apply_edits_with_services(
        json!({"edits":[
            {"path":"K/new.ts", "create":"new"},
            {"path":"K/a.ts", "create":"tool"}
        ], "verify":"fail", "rollback_on_verify_fail":true}),
        root,
        default_cfg(),
        None,
        EditServices {
            verify_runner: Some(&runner),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(runner.0.calls.load(Ordering::SeqCst), 1, "{}", out.text);
    assert_eq!(std::fs::read(root.join("K/a.ts")).unwrap(), b"tool");
    assert_eq!(std::fs::read(root.join("K/a.ts")).unwrap(), b"tool");
    assert_eq!(std::fs::read(root.join("K/new.ts")).unwrap(), b"new");
    let receipt = out.structured_content.as_ref().expect("receipt");
    assert_eq!(receipt["rollback"], "incomplete", "{}", out.text);
    assert_eq!(receipt["write"], "unknown");
}

#[tokio::test]
async fn inline_rollback_preserves_another_sessions_case_only_rename() {
    struct RenameDuringVerify;

    impl VerifyRunner for RenameDuringVerify {
        fn run<'a>(
            &'a self,
            request: VerifyRequest<'a>,
        ) -> Pin<Box<dyn Future<Output = VerifyResult> + Send + 'a>> {
            Box::pin(async move {
                let peer = crate::run_apply_edits(
                    json!({"session_id":"peer", "edits":[
                        {"path":"widget.ts","rename_to":"Widget.ts"},
                        {"path":"main.ts","create":"export * from './Widget';\n"}
                    ]}),
                    request.cwd,
                    default_cfg(),
                )
                .await;
                assert!(!peer.is_error, "{}", peer.text);
                FixtureRunner {
                    calls: AtomicUsize::new(0),
                    output: String::new(),
                    timed_out: false,
                    capture_truncated: false,
                }
                .run(request)
                .await
            })
        }
    }

    let dir = TestDir::new("inline-case-rename");
    let root = dir.path();
    let out = run_apply_edits_with_services(
        json!({"session_id":"writer","edits":[
            {"path":"widget.ts", "create":"export const value = 1;\n"},
            {"path":"other.txt", "create":"unchanged"}
        ],"verify":"fail","rollback_on_verify_fail":true}),
        root,
        default_cfg(),
        None,
        EditServices {
            verify_runner: Some(&RenameDuringVerify),
            ..Default::default()
        },
    )
    .await;
    assert!(out.is_error, "{}", out.text);
    assert_eq!(
        std::fs::read_to_string(root.join("Widget.ts")).expect("peer file"),
        "export const value = 1;\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("main.ts")).expect("peer reference"),
        "export * from './Widget';\n"
    );
    assert!(
        root.join("other.txt").exists(),
        "the entire rollback must abort"
    );
    let receipt = out.structured_content.as_ref().expect("receipt");
    assert_eq!(receipt["rollback"], "incomplete");
    assert_eq!(receipt["write"], "unknown");
}

#[tokio::test]
async fn expired_request_skips_local_spawn_and_rolls_back() {
    let dir = TestDir::new("expired-verify");
    let path = dir.path().join("edited.txt");
    std::fs::write(&path, "before").expect("seed");
    let output = run_apply_edits_with_services(
        json!({"edits":[{"path":"edited.txt","hunks":[{"target":"before","replacement":"after"}]}],
            "verify":"echo ran > marker.txt", "verify_timeout_ms":1000, "rollback_on_verify_fail":true}),
        dir.path(),
        default_cfg(),
        None,
        EditServices {
            entered_at: Some(std::time::Instant::now() - std::time::Duration::from_secs(2)),
            ..Default::default()
        },
    )
    .await;
    assert!(output.is_error);
    assert!(output.text.contains("TIMEOUT") && output.text.contains("[effects: none]"));
    assert!(!dir.path().join("marker.txt").exists());
    assert_eq!(std::fs::read_to_string(&path).expect("read"), "before");
}

#[tokio::test]
async fn disabled_execution_rejects_string_object_and_cwd_before_writing() {
    let dir = TestDir::new("verify-permission");
    let file = dir.path().join("sample.txt");
    std::fs::write(&file, "before").expect("seed");
    for (key, value) in [
        ("verify", json!("exit 0")),
        ("verify", json!({"command":"exit 0"})),
        ("verify_cwd", json!(".")),
    ] {
        let mut args = json!({"edits":[{"path":"sample.txt","hunks":[{"target":"before","replacement":"after"}]}]});
        args[key] = value;
        let services = EditServices {
            command_execution_allowed: false,
            ..Default::default()
        };
        let denied =
            run_apply_edits_with_services(args.clone(), dir.path(), default_cfg(), None, services)
                .await;
        assert!(
            denied.is_error
                && denied.text.contains("[effects: none]")
                && denied.text.contains("Command execution is disabled")
        );
        let state = denied.structured_content.expect("denied receipt");
        assert_eq!(state["write"], "none");
        assert_eq!(state["verify"], "skipped");
        if key == "verify" {
            args["dry_run"] = json!(true);
            let dry =
                run_apply_edits_with_services(args, dir.path(), default_cfg(), None, services)
                    .await;
            assert!(!dry.is_error, "{}", dry.text);
            let state = dry.structured_content.expect("dry receipt");
            assert_eq!(state["write"], "preview");
            assert_eq!(state["verify"], "skipped");
            assert!(state.get("revisions").is_none());
        }
        assert_eq!(std::fs::read_to_string(&file).expect("read"), "before");
    }
}

#[tokio::test]
async fn sharing_failures_identify_the_locked_file_in_planning_and_parallel_commit() {
    use crate::{LockDiagnostics, LockOwner};
    use std::os::windows::fs::OpenOptionsExt;
    use std::path::Path;
    struct Owners;
    impl LockDiagnostics for Owners {
        fn owners<'a>(
            &'a self,
            path: &'a Path,
        ) -> Pin<Box<dyn Future<Output = Vec<LockOwner>> + Send + 'a>> {
            assert_eq!(path.file_name().and_then(|s| s.to_str()), Some("held.txt"));
            Box::pin(async {
                vec![LockOwner {
                    pid: std::process::id(),
                    process_name: "reader".into(),
                    job_id: Some("my-job".into()),
                }]
            })
        }
    }
    let dir = TestDir::new("lock-owner");
    let held = dir.path().join("held.txt");
    let other = dir.path().join("other.txt");
    std::fs::write(&held, "a").expect("write");
    std::fs::write(&other, "a").expect("write");
    for share in [0, 1] {
        let _locked = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(share)
            .open(&held)
            .expect("lock");
        let result = run_apply_edits_with_services(
            json!({"edits":[
            {"path":"other.txt","hunks":[{"target":"a","replacement":"b"}]},
            {"path":"held.txt","hunks":[{"target":"a","replacement":"b"}]}]}),
            dir.path(),
            default_cfg(),
            None,
            EditServices {
                lock_diagnostics: Some(&Owners),
                ..Default::default()
            },
        )
        .await;
        assert!(
            result.is_error && result.text.contains("[effects: none]"),
            "{}",
            result.text
        );
        assert!(result.text.contains(&format!(
            "reader (PID {}, job_id: my-job)",
            std::process::id()
        )));
        let data = result.structured_content.expect("structured details");
        assert_eq!(data["file_locks"][0]["job_id"], "my-job");
        assert_eq!(data["file_locks"][0]["pid"], std::process::id());
        assert_eq!(std::fs::read_to_string(&other).expect("read"), "a");
    }
}

#[tokio::test]
async fn pending_log_is_retained_only_when_exposed_to_caller() {
    use crate::VerifyLogHandle;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    struct TrackingLog {
        retained: Arc<AtomicBool>,
        dropped: Arc<AtomicBool>,
    }
    impl VerifyLogHandle for TrackingLog {
        fn retain(self: Box<Self>) -> String {
            self.retained.store(true, Ordering::SeqCst);
            "lazy-log-1".to_owned()
        }
    }
    impl Drop for TrackingLog {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }
    struct LazyRunner {
        output: String,
        exit_code: i32,
        retained: Arc<AtomicBool>,
        dropped: Arc<AtomicBool>,
    }
    impl VerifyRunner for LazyRunner {
        fn run<'a>(
            &'a self,
            request: VerifyRequest<'a>,
        ) -> Pin<Box<dyn Future<Output = VerifyResult> + Send + 'a>> {
            let output = self.output.clone();
            let exit_code = self.exit_code;
            let retained = Arc::clone(&self.retained);
            let dropped = Arc::clone(&self.dropped);
            Box::pin(async move {
                let exec = ExecOutput {
                    stdout: output,
                    stderr: String::new(),
                    exit_code: Some(exit_code),
                    error: None,
                    timed_out: false,
                };
                VerifyResult {
                    executed: prepare_executed_verify(request.command, exec, 5, request.max_bytes),
                    job_id: None,
                    log_id: None,
                    pending_log: Some(Box::new(TrackingLog { retained, dropped })),
                    capture_truncated: false,
                }
            })
        }
    }

    let dir = TestDir::new("lazy-log-retain");
    let file = dir.path().join("ok.txt");
    for (stdout, exit_code, expect_retained) in [
        ("short ok".to_owned(), 0, false),
        ("error line\n".repeat(1000), 1, true),
    ] {
        std::fs::write(&file, "a").expect("seed");
        let retained = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicBool::new(false));
        let runner = LazyRunner {
            output: stdout,
            exit_code,
            retained: Arc::clone(&retained),
            dropped: Arc::clone(&dropped),
        };
        let out = run_apply_edits_with_services(
            json!({"edits":[{"path":"ok.txt","hunks":[{"target":"a","replacement":"b"}]}],
                "verify":"dummy", "max_verify_chars":200}),
            dir.path(),
            default_cfg(),
            None,
            EditServices {
                verify_runner: Some(&runner),
                log_read_enabled: true,
                ..Default::default()
            },
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert_eq!(retained.load(Ordering::SeqCst), expect_retained);
        assert!(dropped.load(Ordering::SeqCst));
        assert_eq!(out.text.contains("log_id: lazy-log-1"), expect_retained);
    }

    let retained = Arc::new(AtomicBool::new(false));
    let runner = LazyRunner {
        output: format!("{} verify-tail", "a".repeat(150)),
        exit_code: 0,
        retained: Arc::clone(&retained),
        dropped: Arc::new(AtomicBool::new(false)),
    };
    let edits: Vec<_> = (0..9)
        .map(|index| json!({"path": format!("fixture-{index}.txt"), "create":"one"}))
        .collect();
    let out = run_apply_edits_with_services(
        json!({"edits":edits,"verify":"dummy", "max_verify_chars":200}),
        dir.path(),
        agyrs_core::ToolRuntimeConfig::with_inline_max_bytes(1024),
        None,
        EditServices {
            verify_runner: Some(&runner),
            log_read_enabled: true,
            ..Default::default()
        },
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    let wire = agyrs_core::budget::clamp_tool_output_to_wire_bytes(out, 1024);
    assert!(!wire.text.contains("verify-tail"), "{}", wire.text);
    assert!(retained.load(Ordering::SeqCst), "{}", wire.text);
    assert!(wire.text.contains("log_id: lazy-log-1"), "{}", wire.text);
    let state = wire.structured_content.expect("wire receipt");
    assert_eq!(state["log_id"], "lazy-log-1");
    assert_eq!(state["verify"], "passed");
    assert_eq!(state["revisions"].as_object().expect("revisions").len(), 9);
}

#[tokio::test]
async fn call_timeout_secs_bounds_inline_verify_deadline() {
    use parking_lot::Mutex;
    use std::time::{Duration, Instant};

    struct DeadlineRecorder(Mutex<Option<Instant>>);
    impl VerifyRunner for DeadlineRecorder {
        fn run<'a>(
            &'a self,
            request: VerifyRequest<'a>,
        ) -> Pin<Box<dyn Future<Output = VerifyResult> + Send + 'a>> {
            *self.0.lock() = Some(request.deadline);
            Box::pin(async move {
                VerifyResult {
                    executed: prepare_executed_verify(
                        request.command,
                        ExecOutput {
                            exit_code: Some(0),
                            stdout: "ok".into(),
                            stderr: String::new(),
                            timed_out: false,
                            error: None,
                        },
                        1,
                        request.max_bytes,
                    ),
                    job_id: None,
                    log_id: None,
                    pending_log: None,
                    capture_truncated: false,
                }
            })
        }
    }

    let dir = TestDir::new("deadline-bound");
    let file = dir.path().join("x.txt");
    std::fs::write(&file, "before").expect("seed");
    let entered = Instant::now();
    let recorder = DeadlineRecorder(Mutex::new(None));
    let mut cfg = default_cfg();
    cfg.call_timeout_secs = 8;
    let out = run_apply_edits_with_services(
        json!({"edits":[{"path":"x.txt","hunks":[{"target":"before","replacement":"after"}]}],
            "verify":"dummy", "verify_timeout_ms":60000}),
        dir.path(),
        cfg,
        None,
        EditServices {
            verify_runner: Some(&recorder),
            entered_at: Some(entered),
            ..Default::default()
        },
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    let seen = recorder.0.lock().expect("recorded deadline");
    assert_eq!(
        seen.saturating_duration_since(entered),
        Duration::from_secs(3)
    );
}

#[tokio::test]
async fn parallel_multi_lock_and_verify_rollback_lock_report_all_locked_files() {
    use crate::{LockDiagnostics, LockOwner};
    use parking_lot::Mutex;
    use std::collections::BTreeSet;
    use std::os::windows::fs::OpenOptionsExt;
    use std::path::Path;
    use std::sync::Arc;

    struct MultiOwners(Arc<Mutex<BTreeSet<String>>>);
    impl LockDiagnostics for MultiOwners {
        fn owners<'a>(
            &'a self,
            path: &'a Path,
        ) -> Pin<Box<dyn Future<Output = Vec<LockOwner>> + Send + 'a>> {
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_owned();
            self.0.lock().insert(name);
            Box::pin(async {
                vec![LockOwner {
                    pid: std::process::id(),
                    process_name: "holder".into(),
                    job_id: Some("job-lock".into()),
                }]
            })
        }
    }

    // 1. Parallel commit where TWO files are simultaneously locked (share_mode(1) lets planning read
    //    succeed but blocks backup-rename during parallel swap).
    let dir = TestDir::new("multi-lock");
    let h1 = dir.path().join("held1.txt");
    let h2 = dir.path().join("held2.txt");
    std::fs::write(&h1, "a").expect("seed h1");
    std::fs::write(&h2, "a").expect("seed h2");
    let _l1 = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&h1)
        .expect("lock h1");
    let _l2 = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&h2)
        .expect("lock h2");
    let seen = Arc::new(Mutex::new(BTreeSet::new()));
    let owners = MultiOwners(Arc::clone(&seen));
    let out = run_apply_edits_with_services(
        json!({"edits":[
            {"path":"held1.txt","hunks":[{"target":"a","replacement":"b"}]},
            {"path":"held2.txt","hunks":[{"target":"a","replacement":"b"}]}
        ]}),
        dir.path(),
        default_cfg(),
        None,
        EditServices {
            lock_diagnostics: Some(&owners),
            ..Default::default()
        },
    )
    .await;
    assert!(out.is_error, "{}", out.text);
    let recorded = seen.lock().clone();
    assert!(
        recorded.contains("held1.txt") && recorded.contains("held2.txt"),
        "expected both parallel locked files to be diagnosed, saw: {recorded:?}"
    );
    let locks = out
        .structured_content
        .as_ref()
        .and_then(|v| v.get("file_locks"))
        .and_then(|v| v.as_array())
        .expect("structured file_locks");
    assert_eq!(locks.len(), 2);
    drop(_l1);
    drop(_l2);

    // 2. Verify fails with rollback_on_verify_fail: true while the edited file becomes locked before rollback.
    struct LockDuringVerify {
        target: std::path::PathBuf,
        guard: Mutex<Option<std::fs::File>>,
    }
    impl VerifyRunner for LockDuringVerify {
        fn run<'a>(
            &'a self,
            request: VerifyRequest<'a>,
        ) -> Pin<Box<dyn Future<Output = VerifyResult> + Send + 'a>> {
            let f = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(&self.target)
                .expect("lock edited file during verify");
            *self.guard.lock() = Some(f);
            Box::pin(async move {
                VerifyResult {
                    executed: prepare_executed_verify(
                        request.command,
                        ExecOutput {
                            exit_code: Some(1),
                            stdout: "error\n".repeat(400),
                            stderr: "boom".into(),
                            timed_out: false,
                            error: None,
                        },
                        5,
                        request.max_bytes,
                    ),
                    job_id: None,
                    log_id: Some("rb-log".into()),
                    pending_log: None,
                    capture_truncated: false,
                }
            })
        }
    }

    let rb_file = dir.path().join("rb.txt");
    std::fs::write(&rb_file, "before").expect("seed rb");
    let rb_seen = Arc::new(Mutex::new(BTreeSet::new()));
    let rb_owners = MultiOwners(Arc::clone(&rb_seen));
    let rb_runner = LockDuringVerify {
        target: rb_file.clone(),
        guard: Mutex::new(None),
    };
    let rb_out = run_apply_edits_with_services(
        json!({"edits":[{"path":"rb.txt","hunks":[{"target":"before","replacement":"after"}]}],
            "verify":"fail", "max_verify_chars":150, "rollback_on_verify_fail":true}),
        dir.path(),
        default_cfg(),
        None,
        EditServices {
            verify_runner: Some(&rb_runner),
            log_read_enabled: true,
            lock_diagnostics: Some(&rb_owners),
            ..Default::default()
        },
    )
    .await;
    assert!(rb_out.is_error, "{}", rb_out.text);
    assert!(
        rb_out.text.contains("incomplete rollback"),
        "{}",
        rb_out.text
    );
    assert!(rb_out.text.contains("File lock: holder"), "{}", rb_out.text);
    assert!(rb_seen.lock().contains("rb.txt"));
    let rb_data = rb_out
        .structured_content
        .expect("merged structured content");
    assert_eq!(rb_data["log_id"], "rb-log");
    assert_eq!(rb_data["write"], "unknown");
    assert_eq!(rb_data["rollback"], "incomplete");
    assert!(rb_data.get("revisions").is_none());
    assert!(
        rb_data["file_locks"]
            .as_array()
            .is_some_and(|arr| !arr.is_empty()),
        "expected file_locks alongside log_id, got: {rb_data}"
    );
}
