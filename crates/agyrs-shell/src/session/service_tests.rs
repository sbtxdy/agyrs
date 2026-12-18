use super::*;
use crate::env::detect_bash;
use crate::exec::ExecOptions;
use crate::jobs::{
    JobListRequest, ReadySpec, RegistryLimits, StopJobRequest, list_job_summaries, stop_job,
};
use crate::session::batch::BatchCommandItem;
use crate::shared::limits::COMPACT_SCREEN_BYTES;
use uuid::Uuid;

fn test_service(cwd: PathBuf) -> Arc<ExecutionService> {
    let jobs = Arc::new(JobRegistry::with_limits(RegistryLimits {
        audit_target: AuditTarget::Disabled,
        ..RegistryLimits::default()
    }));
    ExecutionService::with_config(ExecutionServiceConfig {
        jobs,
        semaphore: Arc::new(FifoSemaphore::new(MAX_CONCURRENCY)),
        workspace: Arc::new(StaticWorkspaceProvider::new(cwd)),
        audit_target: AuditTarget::Disabled,
        spill_dir: None,
        stdout_tap: None,
        stderr_tap: None,
        one_shot: false,
        reachable_exits: None,
        output_compactor: None,
        read_only_dirs: Vec::new(),
    })
}

// Bound cross-test MSYS2 bash.exe stampedes across this module on high-core hosts without
// weakening any per-test timeout, handoff, or output assertion.
static REAL_BASH_TEST_GATE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

async fn has_git_bash() -> bool {
    detect_bash(false, Duration::from_secs(3), CancellationToken::new())
        .await
        .is_ok()
}

async fn real_git_bash_guard() -> Option<tokio::sync::SemaphorePermit<'static>> {
    if !has_git_bash().await {
        let _ = crate::shared::require_env_test("service_tests: Git Bash unavailable");
        return None;
    }
    Some(
        REAL_BASH_TEST_GATE
            .acquire()
            .await
            .expect("real git bash test semaphore stays open"),
    )
}

#[tokio::test]
async fn native_exec_blocks_risky_argv_before_lookup_and_audits_rejections() {
    let audit = std::env::temp_dir().join(format!("agyrs-native-{}.jsonl", Uuid::new_v4()));
    let service = ExecutionService::with_config(ExecutionServiceConfig {
        workspace: Arc::new(StaticWorkspaceProvider::new(std::env::temp_dir())),
        audit_target: AuditTarget::Path(audit.clone()),
        read_only_dirs: vec![std::env::temp_dir().join("protected space")],
        ..Default::default()
    });
    for (program, args) in [
        ("git.exe", vec!["-C", "two words", "push", "audit-marker"]),
        ("git.exe", vec!["reset", "--hard"]),
        (r"git.exe\.", vec!["reset", "--hard"]),
        ("rm.exe", vec!["-rf", "path"]),
        ("cp.exe", vec!["file", "protected space/file"]),
        ("cmd.exe", vec!["/c", "echo noop"]),
        ("powershell.exe", vec!["-Command", "echo noop"]),
    ] {
        let request = OneShotExecInput {
            program: Some(format!(r"C:\missing-agyrs-program\{program}")),
            args: Some(args.into_iter().map(str::to_owned).collect()),
            ..Default::default()
        }
        .into_execute_request()
        .unwrap();
        let out = service
            .execute(request, CancellationToken::new(), None, None)
            .await
            .unwrap();
        assert_eq!(out["error_code"], "HOST_APPROVAL_REQUIRED", "{out}");
        assert!(out["audit_id"].is_string());
    }
    service.close().await;
    let text = std::fs::read_to_string(&audit).unwrap();
    assert!(text.contains("native") && text.contains("HOST_APPROVAL_REQUIRED"));
    assert!(!text.contains("audit-marker"));
    std::fs::remove_file(audit).unwrap();
}

#[tokio::test]
async fn private_console_is_reserved_for_killable_background_and_handoff_jobs() {
    if crate::env::detect_python(false, Duration::from_secs(3), CancellationToken::new())
        .await
        .is_err()
    {
        let _ = crate::shared::require_env_test("console policy test: Python unavailable");
        return;
    }
    let all = ReachableExits::all_mcp();
    let no_wait = ReachableExits {
        job_wait: false,
        ..all
    };
    let no_kill = ReachableExits {
        job_kill: false,
        ..all
    };
    for (exits, one_shot, background, expected) in [
        (all, true, false, "0"),
        (no_wait, false, false, "0"),
        (no_kill, false, false, "0"),
        (all, false, false, "1"),
        (no_wait, false, true, "1"),
    ] {
        let service = ExecutionService::with_config(ExecutionServiceConfig {
            jobs: Arc::new(JobRegistry::with_limits(RegistryLimits {
                audit_target: AuditTarget::Disabled,
                reachable_exits: exits,
                ..Default::default()
            })),
            audit_target: AuditTarget::Disabled,
            reachable_exits: Some(exits),
            ..Default::default()
        });
        let request = ExecuteRequest {
            shell: crate::exec::Runtime::Python,
            command: "import ctypes\nprint(int(bool(ctypes.windll.kernel32.GetConsoleWindow())))"
                .into(),
            one_shot,
            run_in_background: background,
            ..Default::default()
        };
        let output = service
            .execute(request, CancellationToken::new(), None, None)
            .await
            .unwrap();
        let stdout = if background {
            let id = output["job_id"]
                .as_str()
                .unwrap_or_else(|| panic!("{output}"));
            let job = service.jobs().get_job(id).unwrap();
            tokio::time::timeout(Duration::from_secs(10), job.wait_finished())
                .await
                .expect("background console probe");
            String::from_utf8(job.handle.stdout().memory_head()).unwrap()
        } else {
            assert_eq!(output["exit_code"], 0, "{output}");
            output["stdout"].as_str().unwrap().to_owned()
        };
        service.close().await;
        assert_eq!(
            stdout.trim(),
            expected,
            "{exits:?}, {one_shot}, {background}"
        );
    }
}

#[tokio::test]
async fn native_exec_preserves_windows_argv_exit_logs_timeout_and_cancel() {
    let Ok(executable) =
        crate::env::detect_python(false, Duration::from_secs(3), CancellationToken::new()).await
    else {
        let _ = crate::shared::require_env_test("native argv test: Python unavailable");
        return;
    };
    let service = test_service(std::env::temp_dir());
    let request = |script: &str| {
        OneShotExecInput {
            program: Some(executable.to_string_lossy().into_owned()),
            args: Some(vec!["-c".into(), script.into()]),
            ..Default::default()
        }
        .into_execute_request()
        .unwrap()
    };
    let values = ["", "a b", "汉字💡", r#"say \"x\""#, "a b\\", "|;$*%", "\t"];
    let mut echo = request("import sys,json; print(json.dumps(sys.argv[1:])); sys.exit(7)");
    echo.native_args
        .as_mut()
        .unwrap()
        .extend(values.map(str::to_owned));
    let run = |request| service.execute(request, CancellationToken::new(), None, None);
    let output = run(echo).await.unwrap();
    assert_eq!(output["exit_code"], 7, "{output}");
    assert_eq!(
        serde_json::from_str::<Value>(output["stdout"].as_str().unwrap()).unwrap(),
        json!(values)
    );
    let mut long = request("print('z' * 4096)");
    long.one_shot = false;
    long.options.max_output_bytes = Some(128);
    let logged = run(long).await.unwrap();
    assert_eq!(logged["truncated"], true, "{logged}");
    let log_id = logged["log_id"].as_str().unwrap();
    assert!(service.jobs().get_log(log_id).is_some());
    let sensitive = request("print('TOKEN=' + 'native-marker' * 3)");
    let preview = run(sensitive).await.unwrap();
    assert_eq!(
        preview["stdout"].as_str().unwrap().trim_end(),
        format!("TOKEN={}", "native-marker".repeat(3))
    );
    let mut slow = request("import time; time.sleep(15)");
    slow.timeout_ms = Some(1_000);
    let timed = run(slow.clone()).await.unwrap();
    assert_eq!(timed["killed_by"], "timeout", "{timed}");
    slow.timeout_ms = Some(10_000);
    let cancel = CancellationToken::new();
    let signal = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        cancel.cancel();
    };
    let (cancelled, ()) = tokio::join!(service.execute(slow, cancel.clone(), None, None), signal);
    let cancelled = cancelled.unwrap();
    assert_eq!(cancelled["killed_by"], "kill", "{cancelled}");
    assert!(cancelled["job_id"].is_null());
    let mut background = request("import time; time.sleep(15)");
    background.one_shot = false;
    background.foreground_wait_ms = Some(300);
    let handed_off = run(background).await.unwrap();
    assert_eq!(handed_off["still_running"], true, "{handed_off}");
    let id = handed_off["job_id"].as_str().unwrap();
    let job = service.jobs().get_job(id).unwrap();
    assert_eq!(job.runtime, crate::exec::Runtime::Native);
    assert!(!job.command.contains("time.sleep"));
    service.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn file_lock_attribution_reaches_foreground_and_handed_off_exec_receipts() {
    use crate::jobs::{ReadJobRequest, read_job};
    use std::os::windows::fs::OpenOptionsExt;

    if crate::env::detect_pwsh(false, Duration::from_secs(3), CancellationToken::new())
        .await
        .is_err()
    {
        let _ = crate::shared::require_env_test("file lock attribution: PowerShell unavailable");
        return;
    }
    let dir = std::env::temp_dir();
    let name = format!("private lock {}.bin", Uuid::new_v4());
    let path = dir.join(&name);
    let held = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .share_mode(0)
        .open(&path)
        .unwrap();
    let service = test_service(dir);
    let mut receipts = Vec::new();
    for handoff in [false, true] {
        let stream = if handoff { "Out" } else { "Error" };
        let req = ExecuteRequest {
            shell: crate::exec::Runtime::Pwsh,
            command: format!(
                r#"try {{ [IO.File]::OpenRead((Join-Path $PWD '{name}')).Dispose() }} catch {{
                    $code = $_.Exception.GetBaseException().HResult -band 65535
                    [Console]::Error.WriteLine('driver message')
                    [Console]::{stream}.WriteLine("failed to open '{name}' (os error $code)")
                    exit 23
                }}"#
            ),
            foreground_wait_ms: handoff.then_some(1),
            ..Default::default()
        };
        let mut receipt = service
            .execute(
                req,
                CancellationToken::new(),
                None,
                Some(COMPACT_SCREEN_BYTES),
            )
            .await
            .unwrap();
        if handoff {
            let wait = ReadJobRequest {
                job_id: Some(receipt["job_id"].as_str().unwrap().to_string()),
                wait_ms: Some(10_000),
                ..Default::default()
            };
            receipt = read_job(
                &wait,
                service.jobs(),
                CancellationToken::new(),
                None,
                Some(COMPACT_SCREEN_BYTES),
            )
            .await
            .unwrap();
        }
        receipts.push(receipt);
    }
    // A batch item goes through the same launch path but only gets the manual CLI hint.
    let batch = service
        .execute_batch(
            BatchRequest {
                commands: vec![BatchCommandItem {
                    shell: Some(crate::exec::Runtime::Pwsh),
                    command: format!(r#"[Console]::Error.WriteLine("EBUSY: '{name}'"); exit 4"#),
                    ..Default::default()
                }],
                ..Default::default()
            },
            CancellationToken::new(),
            None,
            None,
        )
        .await
        .unwrap();
    service.close().await;
    drop(held);
    std::fs::remove_file(path).unwrap();

    let item = &batch["results"][0];
    assert_eq!(item["exit_code"], 4, "{batch}");
    assert!(
        item["hint"]
            .as_str()
            .unwrap()
            .contains("agyrs file-locks FILE"),
        "{item}"
    );
    for (receipt, stream) in receipts.iter().zip(["stderr", "stdout"]) {
        assert_eq!(receipt["exit_code"], 23, "{receipt}");
        let error = receipt[stream].as_str().unwrap();
        assert!(
            error.contains(&format!("failed to open '{name}' (os error 32)")),
            "{receipt}"
        );
        let hint = receipt["hint"].as_str().unwrap();
        assert!(
            hint.contains("locked_by=") && hint.contains(&format!("PID {}", std::process::id())),
            "{receipt}"
        );
        assert!(!hint.contains(&name));
    }
}

#[tokio::test]
async fn real_git_bash_foreground_completion_and_timeout_handoff() {
    let Some(_git_bash_guard) = real_git_bash_guard().await else {
        return;
    };
    let dir = std::env::temp_dir().join(format!("agyrs-session-fg-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let svc = test_service(dir.clone());

    // 1. Clean foreground completion
    let res = svc
        .execute(
            ExecuteRequest {
                command: "printf 'hello-%s\\n' world".to_string(),
                ..ExecuteRequest::default()
            },
            CancellationToken::new(),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(res["exit_code"], 0);
    assert_eq!(res["stdout"], "hello-world\n");
    assert_eq!(res["still_running"], false);

    // 2. Short `foreground_wait_ms` triggers handoff to JobRegistry with same handle
    let handoff = svc
        .execute(
            ExecuteRequest {
                command: "echo started; sleep 10".to_string(),
                foreground_wait_ms: Some(300),
                ..ExecuteRequest::default()
            },
            CancellationToken::new(),
            None,
            Some(COMPACT_SCREEN_BYTES),
        )
        .await
        .unwrap();
    assert_eq!(handoff["still_running"], true);
    assert_eq!(handoff["timed_out"], false);
    assert!(handoff["exit_code"].is_null());
    let compact_handoff = crate::shared::present::present_value(
        handoff.clone(),
        crate::shared::present::PresentOptions::new(true, false, None),
    );
    assert_eq!(compact_handoff["still_running"], true);
    assert!(
        compact_handoff.get("timed_out").is_none(),
        "compact handoff must omit timed_out: {compact_handoff}"
    );
    // Default 120s timeout is cleared on handoff -> timeout_ms == 0
    assert_eq!(handoff["timeout_ms"], 0);
    let job_id = handoff["job_id"].as_str().unwrap().to_string();
    assert!(handoff["hint"].as_str().unwrap().contains("job_wait"));
    assert!(handoff["read_hint"].as_str().unwrap().contains(&job_id));

    // Stop the handed-off job cleanly
    let killed = stop_job(
        &StopJobRequest {
            job_id: job_id.clone(),
            graceful_ms: 0,
            discard: false,
            include_command: Some(false),
        },
        svc.jobs(),
    )
    .await;
    assert_eq!(killed["status"], "killed");

    svc.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn real_git_bash_exec_batch_concurrency_fail_fast_and_omit_passing() {
    let Some(_git_bash_guard) = real_git_bash_guard().await else {
        return;
    };
    let dir = std::env::temp_dir().join(format!("agyrs-session-batch-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let svc = test_service(dir.clone());

    // 1. `omit_passing_output: true` + `fail_fast: true` with concurrency 1
    let batch_ff = svc
        .execute_batch(
            BatchRequest {
                commands: vec![
                    BatchCommandItem {
                        name: Some("pass-1".to_string()),
                        command: "echo passed-body".to_string(),
                        ..BatchCommandItem::default()
                    },
                    BatchCommandItem {
                        name: Some("fail-2".to_string()),
                        command: "echo boom >&2; exit 7".to_string(),
                        ..BatchCommandItem::default()
                    },
                    BatchCommandItem {
                        name: Some("skip-3".to_string()),
                        command: "echo should-not-run".to_string(),
                        ..BatchCommandItem::default()
                    },
                ],
                concurrency: Some(1),
                fail_fast: Some(true),
                omit_passing_output: Some(true),
                ..BatchRequest::default()
            },
            CancellationToken::new(),
            None,
            Some(COMPACT_SCREEN_BYTES),
        )
        .await
        .unwrap();

    assert_eq!(batch_ff["ok"], false);
    assert_eq!(batch_ff["total"], 3);
    assert_eq!(batch_ff["succeeded"], 1);
    assert_eq!(batch_ff["failed"], 1);
    assert_eq!(batch_ff["handed_off"], 0);
    assert_eq!(batch_ff["not_started"], 1);

    // Passing item stripped stdout body but retained a readable log_id!
    let r0 = &batch_ff["results"][0];
    assert_eq!(r0["exit_code"], 0);
    assert!(r0.get("stdout").is_none());
    let log_id = r0["log_id"]
        .as_str()
        .expect("passing item with output should have log_id");
    assert!(svc.jobs().get_log(log_id).is_some());

    // Failure summary & not_started_summary present ahead of results
    assert_eq!(batch_ff["failure_summary"][0]["index"], 1);
    assert_eq!(batch_ff["failure_summary"][0]["exit_code"], 7);
    assert_eq!(batch_ff["failure_summary"][0]["diagnostic"], "boom");
    assert_eq!(batch_ff["not_started_summary"][0]["index"], 2);
    assert_eq!(
        batch_ff["not_started_summary"][0]["error_code"],
        "BATCH_FAIL_FAST"
    );

    // 2. Batch with handoff hands off slow item while completing fast item
    let batch_ho = svc
        .execute_batch(
            BatchRequest {
                commands: vec![
                    BatchCommandItem {
                        name: Some("fast".to_string()),
                        command: "echo quick".to_string(),
                        ..BatchCommandItem::default()
                    },
                    BatchCommandItem {
                        name: Some("slow".to_string()),
                        command: "sleep 0.9; echo done".to_string(),
                        ..BatchCommandItem::default()
                    },
                ],
                concurrency: Some(2),
                foreground_wait_ms: Some(350),
                ..BatchRequest::default()
            },
            CancellationToken::new(),
            None,
            Some(COMPACT_SCREEN_BYTES),
        )
        .await
        .unwrap();
    assert_eq!(batch_ho["handed_off"], 1);
    assert_eq!(batch_ho["succeeded"], 1);
    assert_eq!(batch_ho["handoff_summary"][0]["index"], 1);

    let ho_job_id = batch_ho["handoff_summary"][0]["job_id"].as_str().unwrap();
    let ho_job = svc
        .jobs()
        .get_job(ho_job_id)
        .expect("handed off job must be registered");
    ho_job.wait_finished().await;
    assert_eq!(ho_job.state_snapshot().exit_code, Some(0));

    svc.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

async fn launch_sleep_job(svc: Arc<ExecutionService>) -> Value {
    svc.execute(
        ExecuteRequest {
            command: "sleep 30".into(),
            run_in_background: true,
            ..ExecuteRequest::default()
        },
        CancellationToken::new(),
        None,
        None,
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn foreground_launch_survives_caller_drop_until_process_is_reaped() {
    let Some(_git_bash_guard) = real_git_bash_guard().await else {
        return;
    };
    for close_during_launch in [true, false] {
        let svc = test_service(std::env::temp_dir());
        let (started, mut launched) = tokio::sync::mpsc::channel(1);
        let (_, resume) = svc
            .before_foreground_registration
            .get_or_init(|| (started, tokio::sync::Notify::new()));
        let service = Arc::clone(&svc);
        let request = tokio::spawn(async move {
            service
                .execute(
                    ExecuteRequest {
                        command: "sleep 30".into(),
                        ..Default::default()
                    },
                    CancellationToken::new(),
                    None,
                    None,
                )
                .await
        });
        let pid = tokio::time::timeout(Duration::from_secs(10), launched.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(crate::win32::is_owned_pid_alive(pid));
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
        if close_during_launch {
            let mut close = std::pin::pin!(svc.close());
            tokio::select! {
                biased;
                () = &mut close => panic!("close returned before foreground registration"),
                () = svc.shutdown.cancelled() => {}
            }
            resume.notify_one();
            tokio::time::timeout(Duration::from_secs(10), close)
                .await
                .unwrap();
        } else {
            resume.notify_one();
            tokio::time::timeout(Duration::from_secs(10), async {
                while crate::win32::is_owned_pid_alive(pid) {
                    assert_eq!(svc.semaphore().active(), 1);
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("drop must reap even without closing the session");
            svc.close().await;
        }
        assert!(!crate::win32::is_owned_pid_alive(pid));
        assert_eq!(svc.in_flight_count(), 0);
        assert_eq!(svc.semaphore().active(), 0);
    }
}

#[tokio::test]
async fn close_drains_unregistered_background_launch_even_if_caller_drops() {
    let Some(_git_bash_guard) = real_git_bash_guard().await else {
        return;
    };
    for drop_caller in [false, true] {
        let svc = test_service(std::env::temp_dir());
        let (started, mut launched) = tokio::sync::mpsc::channel(1);
        let (_, resume) = svc
            .before_background_registration
            .get_or_init(|| (started, tokio::sync::Notify::new()));
        let request = tokio::spawn(launch_sleep_job(Arc::clone(&svc)));
        let pid = tokio::time::timeout(Duration::from_secs(10), launched.recv())
            .await
            .expect("process must reach registration")
            .unwrap();
        let started_alive = crate::win32::is_owned_pid_alive(pid);
        let request = if drop_caller {
            request.abort();
            assert!(request.await.unwrap_err().is_cancelled());
            None
        } else {
            Some(request)
        };

        let mut close = std::pin::pin!(svc.close());
        let returned_early = tokio::select! {
            biased;
            () = &mut close => true,
            () = svc.shutdown.cancelled() => false,
        };
        resume.notify_one();
        if !returned_early {
            tokio::time::timeout(Duration::from_secs(10), close)
                .await
                .expect("close must drain the new process");
        }
        let response = match request {
            Some(request) => Some(request.await.unwrap()),
            None => None,
        };
        let alive = crate::win32::is_owned_pid_alive(pid);
        let jobs = svc.jobs().list_snapshot(false).jobs;
        if alive {
            svc.jobs().kill_all_jobs().await;
        }
        assert!(started_alive, "process {pid} was not running before close");
        assert!(!returned_early, "close finished before registration");
        assert!(!alive, "process {pid} survived close");
        assert!(jobs.is_empty(), "unexpected job after close: {jobs:?}");
        if let Some(response) = response {
            assert_eq!(response["error_code"], "SERVER_CLOSED", "{response}");
            assert!(response.get("job_id").is_none());
        }
    }
}

#[tokio::test]
async fn close_stops_registered_background_while_later_launch_is_in_flight() {
    let Some(_git_bash_guard) = real_git_bash_guard().await else {
        return;
    };
    let svc = test_service(std::env::temp_dir());
    let first = launch_sleep_job(Arc::clone(&svc)).await;
    let first_job = svc
        .jobs()
        .get_job(first["job_id"].as_str().unwrap())
        .unwrap();

    let (started, mut launched) = tokio::sync::mpsc::channel(1);
    let (_, resume) = svc
        .before_background_registration
        .get_or_init(|| (started, tokio::sync::Notify::new()));
    let second = tokio::spawn(launch_sleep_job(Arc::clone(&svc)));
    let deadline = Duration::from_secs(10);
    let second_pid = tokio::time::timeout(deadline, launched.recv())
        .await
        .ok()
        .flatten();
    let second_running = second_pid.is_some_and(crate::win32::is_owned_pid_alive);

    let close_svc = Arc::clone(&svc);
    let close = tokio::spawn(async move {
        close_svc.close().await;
    });
    let first_stopped = tokio::time::timeout(deadline, first_job.wait_finished())
        .await
        .is_ok()
        && !crate::win32::is_owned_pid_alive(first_job.pid());
    let returned_early = close.is_finished();
    resume.notify_one();
    let drained = tokio::time::timeout(deadline, async { tokio::join!(close, second) }).await;
    if drained.is_err() {
        svc.jobs().kill_all_jobs().await;
    }
    let (closed, response) = drained.expect("close and second launch must finish after release");
    closed.unwrap();
    let second_response = response.unwrap();
    let second_pid = second_pid.expect("second process must reach registration");
    assert!(
        second_running,
        "second process was not running before close"
    );
    assert!(!returned_early, "close finished before the second launch");
    assert!(
        first_stopped,
        "registered job remained alive while close waited"
    );
    assert_eq!(
        second_response["error_code"], "SERVER_CLOSED",
        "{second_response}"
    );
    assert!(!crate::win32::is_owned_pid_alive(second_pid));
    assert_eq!(svc.jobs().active_job_count(false), 0);
    let jobs = svc.jobs().list_snapshot(false).jobs;
    assert_eq!(jobs.len(), 1, "only the first job should be retained");
    assert_eq!(jobs[0].job_id, first_job.job_id);
}

#[tokio::test]
async fn service_close_stops_in_flight_foreground_and_background_jobs() {
    let Some(_git_bash_guard) = real_git_bash_guard().await else {
        return;
    };
    let dir = std::env::temp_dir().join(format!("agyrs-session-close-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let svc = test_service(dir.clone());

    // Start one explicit background job
    let bg = svc
        .execute(
            ExecuteRequest {
                command: "sleep 30".to_string(),
                run_in_background: true,
                ..ExecuteRequest::default()
            },
            CancellationToken::new(),
            None,
            None,
        )
        .await
        .unwrap();
    let bg_id = bg["job_id"].as_str().unwrap().to_string();
    let bg_pid = bg["pid"].as_u64().unwrap() as u32;
    assert!(bg_pid > 0);

    // Start one long foreground command concurrently with delayed close
    let fg_fut = svc.execute(
        ExecuteRequest {
            command: "sleep 30".to_string(),
            ..ExecuteRequest::default()
        },
        CancellationToken::new(),
        None,
        None,
    );
    let close_fut = async {
        for _ in 0..50 {
            if svc.in_flight_count() > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!svc.running_pids().is_empty());
        svc.close().await;
    };

    let (fg_res, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(fg_fut, close_fut)
    })
    .await
    .expect("foreground task should finish promptly on close");
    let fg_res = fg_res.unwrap();
    assert_eq!(fg_res["still_running"], false);

    let list = list_job_summaries(svc.jobs(), &JobListRequest::default(), None);
    assert_eq!(list["running_total"], 0);
    let bg_job = svc.jobs().get_job(&bg_id).unwrap();
    assert!(!bg_job.is_running());

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn real_git_bash_one_shot_kills_at_timeout_without_handoff() {
    let Some(_git_bash_guard) = real_git_bash_guard().await else {
        return;
    };
    let dir = std::env::temp_dir().join(format!("agyrs-session-oneshot-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let svc = test_service(dir.clone());

    let res = svc
        .execute(
            ExecuteRequest {
                command: "echo before-sleep; sleep 10".to_string(),
                timeout_ms: Some(1_800),
                one_shot: true,
                ..ExecuteRequest::default()
            },
            CancellationToken::new(),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(res["timed_out"], true);
    assert_eq!(res["killed_by"], "timeout");
    assert_eq!(res["exit_code"], -1);
    assert_eq!(res["still_running"], false);
    assert!(res.get("job_id").is_none());
    assert!(res.get("log_id").is_none());
    assert!(res["stdout"].as_str().unwrap().contains("before-sleep"));

    svc.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn real_git_bash_filter_truncation_log_id_and_keyed_ready_resume() {
    let Some(_git_bash_guard) = real_git_bash_guard().await else {
        return;
    };
    let dir = std::env::temp_dir().join(format!("agyrs-session-filter-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let svc = test_service(dir.clone());

    // 1. Filtered foreground exec drops non-matching lines -> retains readable `log_id` & `read_hint`
    let filtered = svc
        .execute(
            ExecuteRequest {
                command: "printf 'alpha\\nMATCH-1\\nbeta\\nMATCH-2\\n'".to_string(),
                options: ExecOptions {
                    filter_regex: Some("MATCH".to_string()),
                    ..ExecOptions::default()
                },
                ..ExecuteRequest::default()
            },
            CancellationToken::new(),
            None,
            Some(COMPACT_SCREEN_BYTES),
        )
        .await
        .unwrap();
    assert_eq!(filtered["exit_code"], 0);
    assert!(filtered["stdout"].as_str().unwrap().contains("MATCH-1"));
    assert!(!filtered["stdout"].as_str().unwrap().contains("alpha"));
    let log_id = filtered["log_id"]
        .as_str()
        .expect("filtered output should retain log_id");
    assert!(filtered["read_hint"].as_str().unwrap().contains(log_id));
    assert!(svc.jobs().get_log(log_id).is_some());

    // 2. Windows `cmd //c` emits non-mutating pathconv switch advice in `warnings`
    let warned = svc
        .execute(
            ExecuteRequest {
                command: "cmd //c echo ok".to_string(),
                ..ExecuteRequest::default()
            },
            CancellationToken::new(),
            None,
            None,
        )
        .await
        .unwrap();
    let warnings = warned["warnings"]
        .as_array()
        .expect("expected switch advice warning");
    assert!(
        warnings
            .iter()
            .any(|w| w.as_str().is_some_and(|s| s.contains("Use cmd /c")))
    );

    // 3. `job_start` with `ready.text` matches marker cleanly
    let req_ready = ExecuteRequest {
        command: "sleep 0.25; echo READY_NOW; sleep 5".to_string(),
        run_in_background: true,
        ready: Some(JobStartReady {
            spec: ReadySpec {
                text: Some("READY_NOW".to_string()),
                ..ReadySpec::default()
            },
            wait_ms: Some(5_000),
        }),
        ..ExecuteRequest::default()
    };
    let matched = svc
        .execute(req_ready, CancellationToken::new(), None, None)
        .await
        .unwrap();
    assert!(matched["job_id"].as_str().is_some());
    assert_eq!(matched["wait_reason"], "matched");
    assert_eq!(matched["match"]["text"], "READY_NOW");

    svc.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn exec_batch_omit_passing_omits_redundant_read_hint_for_short_passes() {
    let Some(_git_bash_guard) = real_git_bash_guard().await else {
        return;
    };
    let dir = std::env::temp_dir().join(format!("agyrs-session-omit-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let svc = test_service(dir.clone());

    let batch = svc
        .execute_batch(
            BatchRequest {
                commands: vec![
                    BatchCommandItem {
                        name: Some("short-multiline-pass".to_string()),
                        command: "printf 'line 1\\nline 2\\nline 3\\nline 4\\n'".to_string(),
                        ..BatchCommandItem::default()
                    },
                    BatchCommandItem {
                        name: Some("over-budget-pass".to_string()),
                        command: "printf '0123456789abcdef0123456789abcdef0123456789abcdef\\n'"
                            .to_string(),
                        ..BatchCommandItem::default()
                    },
                    BatchCommandItem {
                        name: Some("fail-item".to_string()),
                        command: "echo 'error[E0308]: mismatched types'; exit 1".to_string(),
                        ..BatchCommandItem::default()
                    },
                ],
                options: Some(ExecOptions {
                    max_output_bytes: Some(32),
                    ..ExecOptions::default()
                }),
                concurrency: Some(1),
                fail_fast: Some(true),
                omit_passing_output: Some(true),
                ..BatchRequest::default()
            },
            CancellationToken::new(),
            None,
            Some(COMPACT_SCREEN_BYTES),
        )
        .await
        .unwrap();

    assert_eq!(batch["ok"], false);
    assert_eq!(batch["succeeded"], 2);
    assert_eq!(batch["failed"], 1);

    let short_pass = &batch["results"][0];
    assert_eq!(short_pass["exit_code"], 0);
    assert!(short_pass.get("stdout").is_none());
    let short_log_id = short_pass["log_id"]
        .as_str()
        .expect("short passing item with output must retain log_id");
    assert!(svc.jobs().get_log(short_log_id).is_some());
    assert!(
        short_pass.get("read_hint").is_none(),
        "short passing item under omit_passing_output must not emit redundant read_hint: {short_pass}"
    );

    let trunc_pass = &batch["results"][1];
    assert_eq!(trunc_pass["exit_code"], 0);
    assert!(trunc_pass.get("stdout").is_none());
    assert!(trunc_pass.get("log_id").and_then(Value::as_str).is_some());
    assert!(
        trunc_pass
            .get("read_hint")
            .and_then(Value::as_str)
            .is_some(),
        "truly truncated passing item must still preserve read_hint: {trunc_pass}"
    );

    // Batch overflowing the 4 KiB compact screen budget still keeps omitted short pass compact
    // (no redundant `read_hint`) while recording its `log_id` in `success_log_summary`.
    let big_fail_cmd = "for i in $(seq 1 120); do echo \"error line $i: xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\"; done; exit 1";
    let screen_batch = svc
        .execute_batch(
            BatchRequest {
                commands: vec![
                    BatchCommandItem {
                        name: Some("short-pass-over-screen".to_string()),
                        command: "printf 'alpha\\nbeta\\ngamma\\n'".to_string(),
                        ..BatchCommandItem::default()
                    },
                    BatchCommandItem {
                        name: Some("large-fail".to_string()),
                        command: big_fail_cmd.to_string(),
                        ..BatchCommandItem::default()
                    },
                ],
                concurrency: Some(1),
                fail_fast: Some(true),
                omit_passing_output: Some(true),
                ..BatchRequest::default()
            },
            CancellationToken::new(),
            None,
            Some(COMPACT_SCREEN_BYTES),
        )
        .await
        .unwrap();
    let sp = &screen_batch["results"][0];
    let sp_log_id = sp["log_id"]
        .as_str()
        .expect("short pass in >4 KiB batch must keep log_id");
    assert!(
        sp.get("read_hint").is_none(),
        "short pass in >4 KiB batch must keep omitting read_hint: {sp}"
    );
    assert!(
        screen_batch["success_log_summary"]
            .as_array()
            .is_some_and(|rows| rows
                .iter()
                .any(|r| r["index"] == 0 && r["log_id"] == sp_log_id)),
        "success_log_summary must record omitted pass log_id: {screen_batch}"
    );

    // Non-compact (`compact_screen_budget: None`) also omits redundant `read_hint` on short pass.
    let raw_batch = svc
        .execute_batch(
            BatchRequest {
                commands: vec![BatchCommandItem {
                    name: Some("short-pass-non-compact".to_string()),
                    command: "printf 'one\\ntwo\\nthree\\n'".to_string(),
                    ..BatchCommandItem::default()
                }],
                omit_passing_output: Some(true),
                ..BatchRequest::default()
            },
            CancellationToken::new(),
            None,
            None,
        )
        .await
        .unwrap();
    assert!(raw_batch["results"][0]["log_id"].as_str().is_some());
    assert!(raw_batch["results"][0].get("read_hint").is_none());

    svc.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn real_git_bash_compact_screen_fit_advances_read_hint_without_replaying_head() {
    use crate::jobs::{ReadJobRequest, ReadOptions, StreamSelection, read_job};
    use crate::shared::present::{PresentOptions, present_to_json_string};

    let Some(_git_bash_guard) = real_git_bash_guard().await else {
        return;
    };
    let dir = std::env::temp_dir().join(format!("agyrs-session-screenfit-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let svc = test_service(dir.clone());

    let parse_read_hint = |res: &Value| -> Value {
        let hint = res["read_hint"]
            .as_str()
            .expect("overflow response must attach read_hint");
        let json_str = hint
            .strip_prefix("log_read ")
            .expect("read_hint must begin with `log_read `");
        serde_json::from_str(json_str).expect("read_hint body must be valid JSON")
    };

    // 1. 5467 B output under 4 KiB compact screen fits <= 4096 B, sets offset_bytes to the exact
    //    shown head end, and a single follow-up log_read bridges seamlessly to stdout_tail.
    let mut expected_5467 = String::with_capacity(5467);
    for i in 1..=100 {
        expected_5467.push_str(&format!(
            "L{i:03}:0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKL\n"
        ));
    }
    expected_5467.push_str("END:ZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZ\n");
    assert_eq!(expected_5467.len(), 5467);

    let cmd_5467 = concat!(
        "i=1; while [ $i -le 100 ]; do ",
        "printf 'L%03d:0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKL\\n' $i; ",
        "i=$((i+1)); done; ",
        "printf 'END:ZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZ\\n'"
    );
    let res_5467 = svc
        .execute(
            ExecuteRequest {
                command: cmd_5467.to_string(),
                ..ExecuteRequest::default()
            },
            CancellationToken::new(),
            None,
            Some(COMPACT_SCREEN_BYTES),
        )
        .await
        .unwrap();
    let (compact_5467, wire_5467) =
        present_to_json_string(res_5467.clone(), PresentOptions::new(true, false, None));
    assert!(
        wire_5467.len() <= COMPACT_SCREEN_BYTES,
        "fitted compact JSON must stay <= 4096 B, got {}",
        wire_5467.len()
    );
    let log_id_5467 = compact_5467["log_id"].as_str().expect("must retain log_id");
    let rh_5467 = parse_read_hint(&compact_5467);
    let head_5467 = compact_5467["stdout"].as_str().unwrap();
    let tail_5467 = compact_5467["stdout_tail"].as_str().unwrap();
    let offset_5467 = rh_5467["offset_bytes"].as_u64().unwrap();
    let page_5467 = rh_5467["options"]["tail_bytes"].as_u64().unwrap() as usize;
    assert_eq!(offset_5467, head_5467.len() as u64);
    assert!(offset_5467 > 0 && offset_5467 < 5467);
    assert!(page_5467 > 2000, "measured page_bytes={page_5467}");

    let mid_page = read_job(
        &ReadJobRequest {
            log_id: Some(log_id_5467.to_string()),
            stream: Some(StreamSelection::Stdout),
            offset_bytes: Some(offset_5467),
            options: ReadOptions {
                tail_bytes: Some(page_5467),
                ..ReadOptions::default()
            },
            ..ReadJobRequest::default()
        },
        svc.jobs(),
        CancellationToken::new(),
        None,
        Some(COMPACT_SCREEN_BYTES),
    )
    .await
    .unwrap();
    let mid_text = mid_page["stdout"].as_str().unwrap();
    let tail_start = expected_5467.len() - tail_5467.len();
    assert!(
        (offset_5467 as usize) + mid_text.len() >= tail_start,
        "one log_read from offset_bytes={offset_5467} with page={page_5467} must reach tail_start={tail_start}"
    );
    let missing_mid = &mid_text[..(tail_start - offset_5467 as usize)];
    let reconstructed = format!("{head_5467}{missing_mid}{tail_5467}");
    assert_eq!(reconstructed, expected_5467);

    // 2. 3900 B raw output (< 4096 B raw, > 4096 B compact JSON) shrinks to <= 4096 B with
    //    offset_bytes strictly < 3900 (never EOF).
    let cmd_3900 = concat!(
        "i=1; while [ $i -le 150 ]; do ",
        "printf 'R%03d:0123456789abcdefghij\\n' $i; ",
        "i=$((i+1)); done"
    );
    let res_3900 = svc
        .execute(
            ExecuteRequest {
                command: cmd_3900.to_string(),
                ..ExecuteRequest::default()
            },
            CancellationToken::new(),
            None,
            Some(COMPACT_SCREEN_BYTES),
        )
        .await
        .unwrap();
    let (compact_3900, wire_3900) =
        present_to_json_string(res_3900.clone(), PresentOptions::new(true, false, None));
    assert!(
        wire_3900.len() <= COMPACT_SCREEN_BYTES,
        "3900 B fitted compact JSON must stay <= 4096 B, got {}",
        wire_3900.len()
    );
    assert_eq!(compact_3900["truncated"], true);
    let rh_3900 = parse_read_hint(&compact_3900);
    let offset_3900 = rh_3900["offset_bytes"].as_u64().unwrap();
    assert!(
        offset_3900 > 0 && offset_3900 < 3900,
        "3900 B output offset_bytes must stay strictly before EOF, got {offset_3900}"
    );
    let log_id_3900 = compact_3900["log_id"].as_str().unwrap();
    let mid_3900 = read_job(
        &ReadJobRequest {
            log_id: Some(log_id_3900.to_string()),
            stream: Some(StreamSelection::Stdout),
            offset_bytes: Some(offset_3900),
            options: ReadOptions {
                tail_bytes: Some(rh_3900["options"]["tail_bytes"].as_u64().unwrap() as usize),
                ..ReadOptions::default()
            },
            ..ReadJobRequest::default()
        },
        svc.jobs(),
        CancellationToken::new(),
        None,
        Some(COMPACT_SCREEN_BYTES),
    )
    .await
    .unwrap();
    assert!(
        !mid_3900["stdout"].as_str().unwrap().is_empty(),
        "follow-up read from fitted offset_bytes must return the omitted middle"
    );

    // 3. exec_batch DeferredScreenLog preserves fitted head offset for truncated item while
    //    keeping offset_bytes: 0 for short untruncated items (never EOF).
    let batch = svc
        .execute_batch(
            BatchRequest {
                commands: vec![
                    BatchCommandItem {
                        name: Some("long-5467".to_string()),
                        command: cmd_5467.to_string(),
                        ..BatchCommandItem::default()
                    },
                    BatchCommandItem {
                        name: Some("short-ok".to_string()),
                        command: "printf 'short-batch-item-output\\n'".to_string(),
                        ..BatchCommandItem::default()
                    },
                ],
                concurrency: Some(1),
                ..BatchRequest::default()
            },
            CancellationToken::new(),
            None,
            Some(COMPACT_SCREEN_BYTES),
        )
        .await
        .unwrap();
    let batch_long_rh = parse_read_hint(&batch["results"][0]);
    let batch_long_off = batch_long_rh["offset_bytes"].as_u64().unwrap();
    assert!(
        batch_long_off > 0 && batch_long_off < 5467,
        "batch deferred retention must preserve fitted offset, got {batch_long_off}"
    );
    let batch_short_rh = parse_read_hint(&batch["results"][1]);
    assert_eq!(
        batch_short_rh["offset_bytes"], 0,
        "untruncated short batch item must keep offset_bytes: 0 instead of EOF"
    );

    svc.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn real_git_bash_exec_batch_mixed_stream_overflow_preserves_precise_stdout_read_hint() {
    use crate::jobs::{ReadJobRequest, ReadOptions, StreamSelection, read_job};
    use crate::shared::present::{PresentOptions, present_value};

    let Some(_git_bash_guard) = real_git_bash_guard().await else {
        return;
    };
    let dir = std::env::temp_dir().join(format!("agyrs-session-batch-mixed-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let svc = test_service(dir.clone());

    let mut expected_stdout = String::with_capacity(5467);
    for i in 1..=100 {
        expected_stdout.push_str(&format!(
            "L{i:03}:0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKL\n"
        ));
    }
    expected_stdout
        .push_str("END:ZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZ\n");
    assert_eq!(expected_stdout.len(), 5467);

    let mut expected_stderr = String::with_capacity(200);
    for i in 1..=5 {
        expected_stderr.push_str(&format!("ERR-LINE-{i}: short stderr diagnostic msg\n"));
    }
    assert_eq!(expected_stderr.len(), 200);

    let stdout_file = dir.join("item0_stdout.txt");
    let stderr_file = dir.join("item0_stderr.txt");
    std::fs::write(&stdout_file, &expected_stdout).unwrap();
    std::fs::write(&stderr_file, &expected_stderr).unwrap();
    let stdout_posix = stdout_file.to_string_lossy().replace('\\', "/");
    let stderr_posix = stderr_file.to_string_lossy().replace('\\', "/");

    let item1_out = "ITEM1: short sibling batch output 0123456789abcde\n".repeat(4);
    assert_eq!(item1_out.len(), 200);

    let batch = svc
        .execute_batch(
            BatchRequest {
                commands: vec![
                    BatchCommandItem {
                        name: Some("mixed-5k-out-200b-err".to_string()),
                        command: format!("cat '{stdout_posix}'; cat '{stderr_posix}' >&2"),
                        ..BatchCommandItem::default()
                    },
                    BatchCommandItem {
                        name: Some("short-sibling".to_string()),
                        command: format!("printf '%s' '{item1_out}'"),
                        ..BatchCommandItem::default()
                    },
                ],
                concurrency: Some(1),
                ..BatchRequest::default()
            },
            CancellationToken::new(),
            None,
            Some(COMPACT_SCREEN_BYTES),
        )
        .await
        .unwrap();

    assert_eq!(batch["ok"], true);
    assert_eq!(batch["succeeded"], 2);

    let item0 = &batch["results"][0];
    assert_eq!(item0["stderr"].as_str(), Some(expected_stderr.as_str()));
    let hint_str = item0["read_hint"]
        .as_str()
        .expect("overflowed mixed item must keep read_hint");
    let rh: Value = serde_json::from_str(
        hint_str
            .strip_prefix("log_read ")
            .expect("read_hint must begin with `log_read `"),
    )
    .expect("read_hint body must be valid JSON");

    assert_eq!(
        rh["stream"], "stdout",
        "DeferredScreenLog must preserve single-stream stdout read_hint instead of degrading to both: {rh}"
    );
    assert!(
        rh.get("stderr_offset_bytes").is_none(),
        "complete stderr must not be re-read via stderr_offset_bytes: {rh}"
    );
    let page_bytes = rh["options"]["tail_bytes"].as_u64().unwrap() as usize;
    assert!(
        page_bytes > 2000,
        "single-stream stdout tail_bytes must not be halved by stderr, got {page_bytes}"
    );

    let compact_item0 = present_value(item0.clone(), PresentOptions::new(true, false, None));
    let head = compact_item0["stdout"].as_str().unwrap();
    let tail = compact_item0["stdout_tail"].as_str().unwrap();
    let log_id = rh["log_id"].as_str().unwrap().to_string();
    let mut cursor = rh["offset_bytes"].as_u64().unwrap();
    assert_eq!(cursor, head.len() as u64);
    assert!(cursor > 0 && (cursor as usize) < expected_stdout.len());

    let tail_start = expected_stdout.len() - tail.len();
    let mut middle = String::new();
    while (cursor as usize) < tail_start {
        let page = read_job(
            &ReadJobRequest {
                log_id: Some(log_id.clone()),
                stream: Some(StreamSelection::Stdout),
                offset_bytes: Some(cursor),
                options: ReadOptions {
                    tail_bytes: Some(page_bytes),
                    ..ReadOptions::default()
                },
                ..ReadJobRequest::default()
            },
            svc.jobs(),
            CancellationToken::new(),
            None,
            Some(COMPACT_SCREEN_BYTES),
        )
        .await
        .unwrap();
        let chunk = page["stdout"].as_str().unwrap();
        let next = page["next_offset"].as_u64().unwrap();
        assert!(next > cursor, "paging must make forward progress");
        middle.push_str(chunk);
        cursor = next;
    }

    let needed = tail_start - head.len();
    let reconstructed = format!("{head}{}{tail}", &middle[..needed]);
    assert_eq!(reconstructed, expected_stdout);

    svc.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn real_git_bash_compact_screen_fit_multibyte_chinese_and_high_escape_reconstructs_exact_bytes()
 {
    use crate::jobs::{ReadJobRequest, ReadOptions, StreamSelection, read_job};
    use crate::shared::present::{PresentOptions, present_to_json_string};

    let Some(_git_bash_guard) = real_git_bash_guard().await else {
        return;
    };
    let dir = std::env::temp_dir().join(format!("agyrs-session-cjk-escape-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let svc = test_service(dir.clone());

    let mut expected = String::new();
    for i in 1..=90 {
        expected.push_str(&format!(
            "行{i:03}\t\"路径\":\"C:\\\\项目\\\\文件_{i:03}.json\"\t状态=\"正常\"\n"
        ));
    }
    assert!(expected.len() > COMPACT_SCREEN_BYTES);
    let fixture = dir.join("cjk_escaped.txt");
    std::fs::write(&fixture, &expected).unwrap();
    let fixture_posix = fixture.to_string_lossy().replace('\\', "/");

    let res = svc
        .execute(
            ExecuteRequest {
                command: format!("cat '{fixture_posix}'"),
                ..ExecuteRequest::default()
            },
            CancellationToken::new(),
            None,
            Some(COMPACT_SCREEN_BYTES),
        )
        .await
        .unwrap();

    let (compact, wire) = present_to_json_string(res, PresentOptions::new(true, false, None));
    assert!(
        wire.len() <= COMPACT_SCREEN_BYTES,
        "CJK + high-escape fitted compact response must stay <= 4096 B, got {}",
        wire.len()
    );
    assert_eq!(compact["truncated"], true);

    let head = compact["stdout"].as_str().unwrap();
    let tail = compact["stdout_tail"].as_str().unwrap();
    assert!(expected.starts_with(head));
    assert!(expected.ends_with(tail));

    let rh: Value = serde_json::from_str(
        compact["read_hint"]
            .as_str()
            .expect("fitted response must emit read_hint")
            .strip_prefix("log_read ")
            .unwrap(),
    )
    .unwrap();
    let log_id = rh["log_id"].as_str().unwrap().to_string();
    let mut cursor = rh["offset_bytes"].as_u64().unwrap();
    let page_bytes = rh["options"]["tail_bytes"].as_u64().unwrap() as usize;
    assert_eq!(cursor, head.len() as u64);
    assert!(cursor > 0 && (cursor as usize) < expected.len());

    let tail_start = expected.len() - tail.len();
    let mut middle = String::new();
    while (cursor as usize) < tail_start {
        let page = read_job(
            &ReadJobRequest {
                log_id: Some(log_id.clone()),
                stream: Some(StreamSelection::Stdout),
                offset_bytes: Some(cursor),
                options: ReadOptions {
                    tail_bytes: Some(page_bytes),
                    ..ReadOptions::default()
                },
                ..ReadJobRequest::default()
            },
            svc.jobs(),
            CancellationToken::new(),
            None,
            Some(COMPACT_SCREEN_BYTES),
        )
        .await
        .unwrap();
        let (_, page_wire) = present_to_json_string(
            page.clone(),
            PresentOptions::new(true, true, Some("stdout")),
        );
        assert!(
            page_wire.len() <= COMPACT_SCREEN_BYTES,
            "follow-up CJK + escape page must stay <= 4096 B, got {}",
            page_wire.len()
        );
        let chunk = page["stdout"].as_str().unwrap();
        let next = page["next_offset"].as_u64().unwrap();
        assert!(
            next > cursor,
            "paging must advance across multibyte UTF-8 characters"
        );
        middle.push_str(chunk);
        cursor = next;
    }

    let needed = tail_start - head.len();
    let reconstructed = format!("{head}{}{tail}", &middle[..needed]);
    assert_eq!(reconstructed, expected);

    svc.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn real_git_bash_high_concurrency_cold_start_and_timeout_settlement() {
    let Some(_git_bash_guard) = real_git_bash_guard().await else {
        return;
    };
    let dir = std::env::temp_dir().join(format!("agyrs-session-conc-{}", Uuid::new_v4()));
    let spill_dir = dir.join("spill");
    std::fs::create_dir_all(&spill_dir).unwrap();
    let jobs = Arc::new(JobRegistry::with_limits(RegistryLimits {
        audit_target: AuditTarget::Disabled,
        ..RegistryLimits::default()
    }));
    let svc = ExecutionService::with_config(ExecutionServiceConfig {
        jobs,
        workspace: Arc::new(StaticWorkspaceProvider::new(dir.clone())),
        audit_target: AuditTarget::Disabled,
        spill_dir: Some(spill_dir.clone()),
        ..ExecutionServiceConfig::default()
    });

    let mut tasks = tokio::task::JoinSet::new();
    for i in 0..8usize {
        let svc_c = Arc::clone(&svc);
        tasks.spawn(async move {
            if i < 4 {
                // First 4 fill all foreground slots with coincident timeout + foreground budget.
                let res = svc_c
                    .execute(
                        ExecuteRequest {
                            command: format!("echo slow-{i}; sleep 10"),
                            timeout_ms: Some(1_200),
                            foreground_wait_ms: Some(1_200),
                            ..ExecuteRequest::default()
                        },
                        CancellationToken::new(),
                        None,
                        Some(COMPACT_SCREEN_BYTES),
                    )
                    .await
                    .unwrap();
                if res["still_running"] == true {
                    let jid = res["job_id"]
                        .as_str()
                        .expect("handoff must return job_id")
                        .to_string();
                    let waited = crate::jobs::read_job(
                        &crate::jobs::ReadJobRequest {
                            job_id: Some(jid),
                            wait_ms: Some(5_000),
                            ..crate::jobs::ReadJobRequest::default()
                        },
                        svc_c.jobs(),
                        CancellationToken::new(),
                        None,
                        Some(COMPACT_SCREEN_BYTES),
                    )
                    .await
                    .unwrap();
                    assert_eq!(waited["timed_out"], true, "slow task {i} waited: {waited}");
                    assert_eq!(waited["killed_by"], "timeout", "slow task {i}: {waited}");
                } else {
                    assert_eq!(res["timed_out"], true, "slow task {i} must time out: {res}");
                    assert_eq!(res["killed_by"], "timeout", "slow task {i}: {res}");
                }
            } else {
                // Next 4 queue behind the occupied FIFO slots, cold-start Git Bash, and settle cleanly.
                let res = svc_c
                    .execute(
                        ExecuteRequest {
                            command: format!("printf 'fast-{i}\\n'"),
                            timeout_ms: Some(15_000),
                            ..ExecuteRequest::default()
                        },
                        CancellationToken::new(),
                        None,
                        Some(COMPACT_SCREEN_BYTES),
                    )
                    .await
                    .unwrap();
                assert_eq!(res["exit_code"], 0, "fast task {i} failed: {res}");
                assert!(
                    res["stdout"]
                        .as_str()
                        .unwrap_or("")
                        .contains(&format!("fast-{i}")),
                    "fast task {i} missing stdout: {res}"
                );
            }
        });
    }

    while let Some(joined) = tasks.join_next().await {
        joined.expect("concurrent Git Bash task panicked");
    }

    svc.close().await;
    // All temp command scripts must be cleaned up cleanly after settlement.
    let leftover_scripts: Vec<_> = std::fs::read_dir(&spill_dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".sh"))
        .collect();
    assert!(
        leftover_scripts.is_empty(),
        "leftover temp scripts after concurrent settlement: {leftover_scripts:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn real_git_bash_exec_batch_4kib_compacts_passing_and_trims_failing_within_budget() {
    use crate::jobs::{ReadJobRequest, read_job};
    use crate::shared::present::compact_wire_len;

    let Some(_git_bash_guard) = real_git_bash_guard().await else {
        return;
    };
    let dir = std::env::temp_dir().join(format!("agyrs-session-batch-4k-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let svc = test_service(dir.clone());

    // 1. Four passing items each outputting ~1500 B (~6000 B total): default compact mode shares
    //    the remaining 4096 B wire budget with refitted head+tail previews + read_hint + log_id,
    //    while `omit_passing_output: Some(true)` compacts to `output_omitted: true`.
    let mut pass_cmds = Vec::new();
    let mut expected_outputs = Vec::new();
    for i in 0..4 {
        let line = format!("PASS-{i}:0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJ\n");
        let body = line.repeat(28);
        assert!(body.len() >= 1_450 && body.len() <= 1_600);
        let file = dir.join(format!("pass_{i}.txt"));
        std::fs::write(&file, &body).unwrap();
        let posix = file.to_string_lossy().replace('\\', "/");
        pass_cmds.push(BatchCommandItem {
            name: Some(format!("pass-{i}")),
            command: format!("cat '{posix}'"),
            ..BatchCommandItem::default()
        });
        expected_outputs.push(body);
    }

    let pass_batch = svc
        .execute_batch(
            BatchRequest {
                commands: pass_cmds.clone(),
                concurrency: Some(2),
                ..BatchRequest::default()
            },
            CancellationToken::new(),
            None,
            Some(COMPACT_SCREEN_BYTES),
        )
        .await
        .unwrap();
    assert_eq!(pass_batch["ok"], true);
    assert_eq!(pass_batch["succeeded"], 4);
    let pass_wire = compact_wire_len(&pass_batch, false);
    assert!(
        pass_wire <= COMPACT_SCREEN_BYTES,
        "4x1500B passing batch must fit <= 4096 B, got {pass_wire}: {pass_batch}"
    );
    assert_eq!(
        pass_batch["success_log_summary"].as_array().unwrap().len(),
        4
    );
    for (i, expected) in expected_outputs.iter().enumerate() {
        let item = &pass_batch["results"][i];
        assert_eq!(item["exit_code"], 0);
        assert!(
            item.get("output_omitted").is_none(),
            "default mode should refit 1500B passing item instead of omitting: {item}"
        );
        assert!(item["stdout"].as_str().is_some_and(|s| !s.is_empty()));
        assert_eq!(item["truncated"], true);
        assert!(item["read_hint"].as_str().is_some());
        let log_id = item["log_id"].as_str().expect("passing item keeps log_id");
        let full = read_job(
            &ReadJobRequest {
                log_id: Some(log_id.to_string()),
                ..ReadJobRequest::default()
            },
            svc.jobs(),
            CancellationToken::new(),
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(full["stdout"].as_str(), Some(expected.as_str()));
    }

    let omit_batch = svc
        .execute_batch(
            BatchRequest {
                commands: pass_cmds,
                concurrency: Some(2),
                omit_passing_output: Some(true),
                ..BatchRequest::default()
            },
            CancellationToken::new(),
            None,
            Some(COMPACT_SCREEN_BYTES),
        )
        .await
        .unwrap();
    assert_eq!(omit_batch["ok"], true);
    assert_eq!(omit_batch["succeeded"], 4);
    assert!(compact_wire_len(&omit_batch, false) <= COMPACT_SCREEN_BYTES);
    for (i, expected) in expected_outputs.iter().enumerate() {
        let item = &omit_batch["results"][i];
        assert_eq!(item["exit_code"], 0);
        assert!(item.get("stdout").is_none());
        assert!(item.get("read_hint").is_none());
        let log_id = item["log_id"].as_str().expect("omitted item keeps log_id");
        let full = read_job(
            &ReadJobRequest {
                log_id: Some(log_id.to_string()),
                ..ReadJobRequest::default()
            },
            svc.jobs(),
            CancellationToken::new(),
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(full["stdout"].as_str(), Some(expected.as_str()));
    }

    // 2. Four failing items each outputting ~1400 B stdout + ~1400 B stderr ending in a distinct
    //    marker: batch trims inline streams prioritizing stderr tails, preserves failure_summary
    //    and log_id, and stays <= 4096 B.
    let mut fail_cmds = Vec::new();
    for i in 0..4 {
        let out_body =
            format!("OUT-{i}:0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJ\n").repeat(25);
        let mut err_body =
            format!("ERR-{i}:0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJ\n").repeat(24);
        err_body.push_str(&format!("FINAL_ERR_MARKER_{i}\n"));
        let out_f = dir.join(format!("fail_out_{i}.txt"));
        let err_f = dir.join(format!("fail_err_{i}.txt"));
        std::fs::write(&out_f, &out_body).unwrap();
        std::fs::write(&err_f, &err_body).unwrap();
        let out_p = out_f.to_string_lossy().replace('\\', "/");
        let err_p = err_f.to_string_lossy().replace('\\', "/");
        fail_cmds.push(BatchCommandItem {
            name: Some(format!("fail-{i}")),
            command: format!("cat '{out_p}'; cat '{err_p}' >&2; exit 1"),
            ..BatchCommandItem::default()
        });
    }

    let fail_batch = svc
        .execute_batch(
            BatchRequest {
                commands: fail_cmds,
                concurrency: Some(2),
                ..BatchRequest::default()
            },
            CancellationToken::new(),
            None,
            Some(COMPACT_SCREEN_BYTES),
        )
        .await
        .unwrap();
    assert_eq!(fail_batch["ok"], false);
    assert_eq!(fail_batch["failed"], 4);
    let fail_wire = compact_wire_len(&fail_batch, false);
    assert!(
        fail_wire <= COMPACT_SCREEN_BYTES,
        "4x2800B failing batch must fit <= 4096 B, got {fail_wire}: {fail_batch}"
    );
    let summary = fail_batch["failure_summary"].as_array().unwrap();
    assert_eq!(summary.len(), 4);
    for (i, row) in summary.iter().enumerate() {
        assert!(
            row["log_id"].as_str().is_some(),
            "failure_summary[{i}] missing log_id: {row}"
        );
        let item = &fail_batch["results"][i];
        assert!(
            item["log_id"].as_str().is_some(),
            "results[{i}] missing log_id: {item}"
        );
        let err_text = item
            .get("stderr_tail")
            .or_else(|| item.get("stderr"))
            .and_then(Value::as_str)
            .unwrap_or("");
        assert!(
            err_text.contains(&format!("FINAL_ERR_MARKER_{i}")),
            "failing item {i} must preserve stderr tail marker: {item}"
        );
    }

    svc.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn verify_compact_uses_injected_compactor_and_retains_log_id() {
    use crate::exec::ExecOptions;
    use crate::jobs::{ReadJobRequest, StreamSelection, read_job};
    use crate::session::{BuildOutputCompactor, CompactCommandInput};
    use crate::shared::present::{PresentOptions, present_to_json_string};

    struct TestCompactor;
    impl BuildOutputCompactor for TestCompactor {
        fn compact(&self, input: &CompactCommandInput<'_>) -> Option<String> {
            let line = input
                .stderr
                .lines()
                .find(|l| l.contains("ERROR_ROOT"))
                .unwrap_or("OK");
            Some(format!("COMPACT(code={:?}): {line}", input.exit_code))
        }
    }

    let Some(_git_bash_guard) = real_git_bash_guard().await else {
        return;
    };
    let dir = std::env::temp_dir().join(format!("agyrs-verify-compact-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();

    // 1. Injected compactor produces `verify_summary`, clears redundant stdout/stderr, and keeps `log_id`.
    let jobs = Arc::new(JobRegistry::with_limits(RegistryLimits {
        audit_target: AuditTarget::Disabled,
        ..RegistryLimits::default()
    }));
    let svc = ExecutionService::with_config(ExecutionServiceConfig {
        jobs,
        workspace: Arc::new(StaticWorkspaceProvider::new(dir.clone())),
        audit_target: AuditTarget::Disabled,
        output_compactor: Some(Arc::new(TestCompactor)),
        ..ExecutionServiceConfig::default()
    });

    let res = svc
        .execute(
            ExecuteRequest {
                command: "echo NOISE_STDOUT; echo 'ERROR_ROOT: bad symbol' >&2; exit 2".to_string(),
                options: ExecOptions {
                    verify_compact: Some(crate::exec::VerifyCompact::Always),
                    ..ExecOptions::default()
                },
                ..ExecuteRequest::default()
            },
            CancellationToken::new(),
            None,
            Some(COMPACT_SCREEN_BYTES),
        )
        .await
        .unwrap();

    let (compact, wire) = present_to_json_string(res, PresentOptions::new(true, false, None));
    assert!(wire.len() <= COMPACT_SCREEN_BYTES, "wire={}", wire.len());
    assert_eq!(compact["exit_code"], 2);
    assert_eq!(
        compact["verify_summary"].as_str(),
        Some("COMPACT(code=Some(2)): ERROR_ROOT: bad symbol")
    );
    assert!(
        compact.get("stdout").is_none(),
        "compact verify output should drop raw stdout: {compact}"
    );
    let log_id = compact["log_id"]
        .as_str()
        .expect("verify_compact must retain full raw log_id");
    let raw = read_job(
        &ReadJobRequest {
            log_id: Some(log_id.to_string()),
            stream: Some(StreamSelection::Stdout),
            ..ReadJobRequest::default()
        },
        svc.jobs(),
        CancellationToken::new(),
        None,
        Some(COMPACT_SCREEN_BYTES),
    )
    .await
    .unwrap();
    assert!(
        raw["stdout"]
            .as_str()
            .unwrap_or("")
            .contains("NOISE_STDOUT"),
        "retained log must keep original stdout: {raw}"
    );

    for (command, want_summary) in [
        ("echo raw-success", false),
        ("echo 'ERROR_ROOT: broken' >&2; exit 1", true),
    ] {
        let res = svc
            .execute(
                ExecuteRequest {
                    command: command.to_owned(),
                    options: ExecOptions {
                        verify_compact: Some(crate::exec::VerifyCompact::OnFail),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                CancellationToken::new(),
                None,
                Some(COMPACT_SCREEN_BYTES),
            )
            .await
            .unwrap();
        assert_eq!(res.get("verify_summary").is_some(), want_summary, "{res}");
        if !want_summary {
            assert_eq!(res["stdout"].as_str().unwrap().trim(), "raw-success");
        }
    }

    // 2. Without an injected compactor, ExecutionService falls back cleanly with a warning.
    let plain = test_service(dir.clone());
    let fallback = plain
        .execute(
            ExecuteRequest {
                command: "echo PLAIN_FALLBACK".to_string(),
                options: ExecOptions {
                    verify_compact: Some(crate::exec::VerifyCompact::Always),
                    ..ExecOptions::default()
                },
                ..ExecuteRequest::default()
            },
            CancellationToken::new(),
            None,
            Some(COMPACT_SCREEN_BYTES),
        )
        .await
        .unwrap();
    assert!(fallback.get("verify_summary").is_none());
    assert!(
        fallback["stdout"]
            .as_str()
            .unwrap_or("")
            .contains("PLAIN_FALLBACK")
    );
    assert!(fallback["warnings"].as_array().is_some_and(|w| {
        w.iter()
            .any(|v| v.as_str().unwrap_or("").contains("verify_compact"))
    }));

    // 3. Combining verify_compact with filter_regex is rejected upfront.
    let conflict = svc
        .execute(
            ExecuteRequest {
                command: "echo hi".to_string(),
                options: ExecOptions {
                    verify_compact: Some(crate::exec::VerifyCompact::Always),
                    filter_regex: Some("hi".to_string()),
                    ..ExecOptions::default()
                },
                ..ExecuteRequest::default()
            },
            CancellationToken::new(),
            None,
            Some(COMPACT_SCREEN_BYTES),
        )
        .await;
    assert!(conflict.is_err());

    // 4. Multi-item exec_batch with verify_compact must still fit <= COMPACT_SCREEN_BYTES.
    struct VerboseCompactor;
    impl crate::session::BuildOutputCompactor for VerboseCompactor {
        fn compact(&self, input: &crate::session::CompactCommandInput<'_>) -> Option<String> {
            let line = format!("ERR_HEAD: {} ", input.stdout.trim());
            let repeated = line.repeat(80);
            let cap = input.max_bytes.min(repeated.len());
            Some(repeated[..cap].to_string())
        }
    }
    let batch_jobs = Arc::new(JobRegistry::with_limits(RegistryLimits {
        audit_target: AuditTarget::Disabled,
        ..RegistryLimits::default()
    }));
    let batch_svc = ExecutionService::with_config(ExecutionServiceConfig {
        jobs: batch_jobs,
        audit_target: AuditTarget::Disabled,
        output_compactor: Some(Arc::new(VerboseCompactor)),
        ..ExecutionServiceConfig::default()
    });
    let batch_out = batch_svc
        .execute_batch(
            crate::session::BatchRequest {
                cwd: Some(dir.display().to_string()),
                commands: (0..4)
                    .map(|idx| crate::session::BatchCommandItem {
                        name: Some(format!("step-{idx}")),
                        command: format!("echo FAIL_ITEM_{idx} && exit 1"),
                        ..crate::session::BatchCommandItem::default()
                    })
                    .collect(),
                options: Some(ExecOptions {
                    verify_compact: Some(crate::exec::VerifyCompact::Always),
                    ..ExecOptions::default()
                }),
                ..crate::session::BatchRequest::default()
            },
            CancellationToken::new(),
            None,
            Some(COMPACT_SCREEN_BYTES),
        )
        .await
        .unwrap();
    let (_, batch_wire) =
        present_to_json_string(batch_out.clone(), PresentOptions::new(true, false, None));
    assert!(
        batch_wire.len() <= COMPACT_SCREEN_BYTES,
        "exec_batch with verify_compact must fit <= 4096 B, got {}",
        batch_wire.len()
    );
    assert!(
        batch_out["results"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["log_id"].as_str().is_some()),
        "each failed verify_compact batch item must retain log_id: {batch_out}"
    );
    batch_svc.close().await;

    plain.close().await;
    svc.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn exec_batch_prioritizes_failure_tail_over_passing_output() {
    use crate::shared::present::{PresentOptions, present_to_json_string};

    let Some(_git_bash_guard) = real_git_bash_guard().await else {
        return;
    };
    let svc = test_service(std::env::temp_dir());
    let budget = agyrs_core::limits::CODEX_INLINE_MAX_BYTES;
    // Put the mismatch 6,000 bytes from the end. Only the failure needs individual
    // screen fitting with the 8,300-byte sibling. Both need it with the larger sibling.
    let failure = BatchCommandItem {
        command: "printf '%028000dexpected: A\\nactual: B\\n%06000d' 0 0 >&2; exit 7".into(),
        ..Default::default()
    };
    for (failure_index, passing_bytes) in [(0, 8300), (1, 34000)] {
        let mut commands = vec![BatchCommandItem {
            command: format!("printf '%0{passing_bytes}d' 0"),
            ..Default::default()
        }];
        commands.insert(failure_index, failure.clone());
        let result = svc
            .execute_batch(
                BatchRequest {
                    commands,
                    ..Default::default()
                },
                CancellationToken::new(),
                None,
                Some(budget),
            )
            .await
            .unwrap();
        let (batch, wire) = present_to_json_string(result, PresentOptions::compact_screen(false));
        assert!(wire.len() <= budget);
        let failed = &batch["results"][failure_index];
        assert_eq!(failed["exit_code"], 7);
        assert_eq!(batch["failure_summary"][0]["index"], failure_index);
        assert_eq!(batch["failure_summary"][0]["log_id"], failed["log_id"]);
        let tail = failed["stderr_tail"].as_str().unwrap();
        assert!(
            tail.contains("expected: A\nactual: B"),
            "tail: {} B",
            tail.len()
        );
        let hint = failed["read_hint"].as_str().unwrap();
        let args: Value = serde_json::from_str(hint.strip_prefix("log_read ").unwrap()).unwrap();
        assert_eq!(args["log_id"], failed["log_id"]);
        assert_eq!(
            args["stderr_offset_bytes"],
            failed["stderr"].as_str().unwrap().len()
        );
        let pass = &batch["results"][1 - failure_index];
        let log = svc
            .jobs()
            .get_log(pass["log_id"].as_str().unwrap())
            .unwrap();
        assert_eq!(log.stdout.total_bytes(), passing_bytes);
    }
    svc.close().await;
}

#[tokio::test]
async fn real_git_bash_16kib_compact_screen_fit_and_batch_stay_within_budget() {
    use crate::jobs::{ReadJobRequest, ReadOptions, StreamSelection, read_job};
    use crate::shared::limits::DEFAULT_PLUGIN_COMPACT_SCREEN_BYTES;
    use crate::shared::present::{PresentOptions, present_to_json_string};

    let Some(_git_bash_guard) = real_git_bash_guard().await else {
        return;
    };
    let dir = std::env::temp_dir().join(format!("agyrs-session-16kib-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let svc = test_service(dir.clone());
    let budget = DEFAULT_PLUGIN_COMPACT_SCREEN_BYTES;

    let mut expected = String::new();
    for i in 1..=700 {
        expected.push_str(&format!(
            "line-{i:04} status=ok path=crates/agyrs-shell/src/module_{i:02}.rs\n"
        ));
    }
    assert!(expected.len() > budget * 2);
    let fixture = dir.join("sixteen_kib.txt");
    std::fs::write(&fixture, &expected).unwrap();
    let fixture_posix = fixture.to_string_lossy().replace('\\', "/");

    let res = svc
        .execute(
            ExecuteRequest {
                command: format!("cat '{fixture_posix}'"),
                options: ExecOptions {
                    max_output_bytes: Some(budget),
                    ..ExecOptions::default()
                },
                ..ExecuteRequest::default()
            },
            CancellationToken::new(),
            None,
            Some(budget),
        )
        .await
        .unwrap();

    let (compact, wire) = present_to_json_string(res, PresentOptions::new(true, false, None));
    assert!(
        wire.len() <= budget && wire.len() > COMPACT_SCREEN_BYTES,
        "9 KiB fitted exec response should use expanded budget within {budget} B, got {}",
        wire.len()
    );

    let head = compact["stdout"].as_str().unwrap();
    let tail = compact["stdout_tail"].as_str().unwrap();
    let rh: Value = serde_json::from_str(
        compact["read_hint"]
            .as_str()
            .expect("9 KiB overflow must emit read_hint")
            .strip_prefix("log_read ")
            .unwrap(),
    )
    .unwrap();
    let log_id = rh["log_id"].as_str().unwrap().to_string();
    let mut cursor = rh["offset_bytes"].as_u64().unwrap();
    let page_bytes = rh["options"]["tail_bytes"].as_u64().unwrap() as usize;
    assert!(
        page_bytes > COMPACT_SCREEN_BYTES && page_bytes <= budget - 1_024,
        "9 KiB page_bytes should scale beyond 4 KiB, got {page_bytes}"
    );
    assert_eq!(cursor, head.len() as u64);

    let tail_start = expected.len() - tail.len();
    let mut middle = String::new();
    while (cursor as usize) < tail_start {
        let page = read_job(
            &ReadJobRequest {
                log_id: Some(log_id.clone()),
                stream: Some(StreamSelection::Stdout),
                offset_bytes: Some(cursor),
                options: ReadOptions {
                    tail_bytes: Some(page_bytes),
                    ..ReadOptions::default()
                },
                ..ReadJobRequest::default()
            },
            svc.jobs(),
            CancellationToken::new(),
            None,
            Some(budget),
        )
        .await
        .unwrap();
        let (_, page_wire) = present_to_json_string(
            page.clone(),
            PresentOptions::new(true, true, Some("stdout")),
        );
        assert!(
            page_wire.len() <= budget,
            "9 KiB follow-up page must stay <= {budget} B, got {}",
            page_wire.len()
        );
        let chunk = page["stdout"].as_str().unwrap();
        let next = page["next_offset"].as_u64().unwrap();
        assert!(next > cursor);
        middle.push_str(chunk);
        cursor = next;
    }
    let reconstructed = format!("{head}{}{tail}", &middle[..tail_start - head.len()]);
    assert_eq!(reconstructed, expected);

    let batch = svc
        .execute_batch(
            crate::session::BatchRequest {
                cwd: Some(dir.display().to_string()),
                commands: (0..4)
                    .map(|idx| crate::session::BatchCommandItem {
                        name: Some(format!("job-{idx}")),
                        command: if idx == 3 {
                            format!("cat '{fixture_posix}' >&2; exit 1")
                        } else {
                            format!("cat '{fixture_posix}'")
                        },
                        ..crate::session::BatchCommandItem::default()
                    })
                    .collect(),
                options: Some(ExecOptions {
                    max_output_bytes: Some(budget),
                    ..ExecOptions::default()
                }),
                ..crate::session::BatchRequest::default()
            },
            CancellationToken::new(),
            None,
            Some(budget),
        )
        .await
        .unwrap();
    let (_, batch_wire) =
        present_to_json_string(batch.clone(), PresentOptions::new(true, false, None));
    assert!(
        batch_wire.len() <= budget && batch_wire.len() > COMPACT_SCREEN_BYTES,
        "9 KiB exec_batch should fit <= {budget} B while keeping richer failure output, got {}",
        batch_wire.len()
    );
    assert_eq!(batch["failed"], 1);
    assert!(batch["results"][3]["log_id"].as_str().is_some());

    svc.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn real_git_bash_progress_collapse_binary_guard_and_silent_handoff_process_tree() {
    use crate::jobs::{ReadJobRequest, ReadOptions, read_job};

    let Some(_git_bash_guard) = real_git_bash_guard().await else {
        return;
    };
    let dir = std::env::temp_dir().join(format!("agyrs-hardening-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let svc = test_service(dir.clone());

    // 1. Real progress-bar storm collapses >90% under default strip_ansi: true.
    let progress_cmd = "for i in $(seq 1 200); do printf 'Fetching crate %03d/200\\r' \"$i\"; done; printf 'Fetching crate 200/200 COMPLETE\\n'";
    let prog_clean = svc
        .execute(
            ExecuteRequest {
                command: progress_cmd.to_string(),
                ..ExecuteRequest::default()
            },
            CancellationToken::new(),
            None,
            Some(COMPACT_SCREEN_BYTES),
        )
        .await
        .unwrap();
    assert_eq!(prog_clean["exit_code"], 0, "{prog_clean}");
    let clean_out = prog_clean["stdout"].as_str().unwrap_or("");
    assert!(
        clean_out.contains("Fetching crate 200/200 COMPLETE"),
        "clean output missing final frame: {clean_out:?}"
    );
    assert!(
        !clean_out.contains('\r'),
        "clean output kept bare CR: {clean_out:?}"
    );
    assert!(
        clean_out.len() < 80,
        "expected dramatic progress-bar collapse, got {} bytes: {clean_out:?}",
        clean_out.len()
    );

    // 2. Real binary output (PNG header + NUL bytes) is guarded and retains log_id for raw read.
    let bin_res = svc
        .execute(
            ExecuteRequest {
                command:
                    "printf '\\211PNG\\r\\n\\032\\n\\000\\000\\000\\rIHDR\\000\\001\\002\\003'"
                        .to_string(),
                ..ExecuteRequest::default()
            },
            CancellationToken::new(),
            None,
            Some(COMPACT_SCREEN_BYTES),
        )
        .await
        .unwrap();
    assert_eq!(bin_res["exit_code"], 0, "{bin_res}");
    let bin_out = bin_res["stdout"].as_str().unwrap_or("");
    assert!(
        bin_out.starts_with("[binary output omitted:"),
        "binary stream must emit safe placeholder: {bin_res}"
    );
    assert!(!bin_out.contains('\0'));
    let log_id = bin_res["log_id"]
        .as_str()
        .expect("binary output must retain log_id for raw inspection");
    let raw_read = read_job(
        &ReadJobRequest {
            log_id: Some(log_id.to_string()),
            offset_bytes: Some(0),
            options: ReadOptions {
                strip_ansi: Some(false),
                ..ReadOptions::default()
            },
            ..ReadJobRequest::default()
        },
        svc.jobs(),
        CancellationToken::new(),
        None,
        None,
    )
    .await
    .unwrap();
    let raw_out = raw_read["stdout"].as_str().unwrap_or("");
    assert!(raw_out.contains("PNG") && raw_out.contains("IHDR") && raw_out.contains('\0'));

    // 3. Real silent process handed off after short foreground_wait_ms includes live process tree.
    let handoff = svc
        .execute(
            ExecuteRequest {
                command: "sleep 15".to_string(),
                foreground_wait_ms: Some(300),
                ..ExecuteRequest::default()
            },
            CancellationToken::new(),
            None,
            Some(COMPACT_SCREEN_BYTES),
        )
        .await
        .unwrap();
    assert_eq!(handoff["still_running"], true, "{handoff}");
    let hint = handoff["hint"].as_str().unwrap_or("");
    assert!(
        hint.contains("Active processes ("),
        "handoff hint must report live Windows Job Object process tree: {handoff}"
    );

    svc.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn verify_compact_handoff_auto_compacts_on_job_wait_once_finished() {
    use crate::exec::ExecOptions;
    use crate::jobs::ReadJobRequest;
    use crate::session::{BuildOutputCompactor, CompactCommandInput};
    use crate::shared::present::{PresentOptions, present_to_json_string};

    struct HandoffCompactor;
    impl BuildOutputCompactor for HandoffCompactor {
        fn compact(&self, input: &CompactCommandInput<'_>) -> Option<String> {
            let line = input
                .stderr
                .lines()
                .find(|l| l.contains("HANDOFF_ERR"))
                .unwrap_or("OK");
            Some(format!(
                "HANDOFF_COMPACT(code={:?}): {line}",
                input.exit_code
            ))
        }
    }

    let Some(_git_bash_guard) = real_git_bash_guard().await else {
        return;
    };
    let dir = std::env::temp_dir().join(format!("agyrs-handoff-verify-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();

    let jobs = Arc::new(JobRegistry::with_limits(RegistryLimits {
        audit_target: AuditTarget::Disabled,
        ..RegistryLimits::default()
    }));
    let svc = ExecutionService::with_config(ExecutionServiceConfig {
        jobs,
        workspace: Arc::new(StaticWorkspaceProvider::new(dir.clone())),
        audit_target: AuditTarget::Disabled,
        output_compactor: Some(Arc::new(HandoffCompactor)),
        ..ExecutionServiceConfig::default()
    });

    let handoff = svc
        .execute(
            ExecuteRequest {
                command: "sleep 0.6; echo NOISE_OUT; echo 'HANDOFF_ERR: boom' >&2; exit 3"
                    .to_string(),
                foreground_wait_ms: Some(150),
                options: ExecOptions {
                    verify_compact: Some(crate::exec::VerifyCompact::Always),
                    ..ExecOptions::default()
                },
                ..ExecuteRequest::default()
            },
            CancellationToken::new(),
            None,
            Some(COMPACT_SCREEN_BYTES),
        )
        .await
        .unwrap();
    assert_eq!(handoff["still_running"], true, "{handoff}");
    assert!(
        handoff["hint"]
            .as_str()
            .unwrap_or("")
            .contains("verify_compact"),
        "handoff hint should note verify_compact: {handoff}"
    );
    let job_id = handoff["job_id"].as_str().unwrap().to_string();

    let wait_req = ReadJobRequest {
        job_id: Some(job_id),
        wait_ms: Some(10_000),
        compact: Some(true),
        ..ReadJobRequest::default()
    };
    let prepared = svc.prepare_read(&wait_req).unwrap();
    let waited = svc
        .read_prepared(
            &wait_req,
            prepared,
            CancellationToken::new(),
            None,
            Some(COMPACT_SCREEN_BYTES),
        )
        .await;
    assert_eq!(waited["still_running"], false);
    assert_eq!(waited["exit_code"], 3);
    let (compact, wire) = present_to_json_string(waited, PresentOptions::new(true, false, None));
    assert!(wire.len() <= COMPACT_SCREEN_BYTES, "wire={}", wire.len());
    assert_eq!(compact["status"], "exited");
    assert!(compact.get("still_running").is_none());
    assert_eq!(compact["exit_code"], 3);
    assert_eq!(
        compact["verify_summary"].as_str(),
        Some("HANDOFF_COMPACT(code=Some(3)): HANDOFF_ERR: boom")
    );
    assert!(compact.get("stdout").is_none());
    assert!(compact.get("stderr").is_none());
    assert!(compact["read_hint"].as_str().is_some());

    svc.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn exec_non_head_tail_lines_and_filter_regex_fit_compact_screen_budget() {
    use crate::exec::ExecOptions;
    use crate::shared::present::{PresentOptions, present_to_json_string};

    let Some(_git_bash_guard) = real_git_bash_guard().await else {
        return;
    };
    let dir = std::env::temp_dir().join(format!("agyrs-nonhead-fit-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let svc = test_service(dir.clone());

    let cmd = "for i in $(seq 1 180); do echo \"MATCH_${i}: payload_0123456789_payload_0123456789\"; done";
    let tail_res = svc
        .execute(
            ExecuteRequest {
                command: cmd.to_string(),
                compact: Some(true),
                options: ExecOptions {
                    tail_lines: Some(180),
                    ..ExecOptions::default()
                },
                ..ExecuteRequest::default()
            },
            CancellationToken::new(),
            None,
            Some(COMPACT_SCREEN_BYTES),
        )
        .await
        .unwrap();
    let (tail_compact, tail_wire) =
        present_to_json_string(tail_res, PresentOptions::new(true, false, None));
    assert!(
        tail_wire.len() <= COMPACT_SCREEN_BYTES,
        "tail_lines must fit <= 4096 B, got {}",
        tail_wire.len()
    );
    assert_eq!(tail_compact["truncated"], true);
    assert!(tail_compact["log_id"].as_str().is_some());
    let tail_out = tail_compact["stdout"].as_str().unwrap_or("");
    assert!(
        tail_out.contains("MATCH_180:"),
        "must keep tail: {tail_out}"
    );
    assert!(!tail_out.contains("MATCH_1:"), "must trim head: {tail_out}");

    let filter_res = svc
        .execute(
            ExecuteRequest {
                command: cmd.to_string(),
                compact: Some(true),
                options: ExecOptions {
                    filter_regex: Some("MATCH_".to_string()),
                    ..ExecOptions::default()
                },
                ..ExecuteRequest::default()
            },
            CancellationToken::new(),
            None,
            Some(COMPACT_SCREEN_BYTES),
        )
        .await
        .unwrap();
    let (filter_compact, filter_wire) =
        present_to_json_string(filter_res, PresentOptions::new(true, false, None));
    assert!(
        filter_wire.len() <= COMPACT_SCREEN_BYTES,
        "filter_regex must fit <= 4096 B, got {}",
        filter_wire.len()
    );
    assert_eq!(filter_compact["truncated"], true);
    assert!(filter_compact["log_id"].as_str().is_some());
    let filter_out = filter_compact["stdout"].as_str().unwrap_or("");
    assert!(
        filter_out.contains("MATCH_1:"),
        "must keep earliest match head: {filter_out}"
    );
    assert!(
        !filter_out.contains("MATCH_180:"),
        "must trim tail: {filter_out}"
    );

    svc.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn exec_filter_regex_keeps_earliest_matches_when_exceeding_preview_budget() {
    use crate::shared::limits::DEFAULT_PLUGIN_COMPACT_SCREEN_BYTES;
    use crate::shared::present::{PresentOptions, present_to_json_string};

    let Some(_git_bash_guard) = real_git_bash_guard().await else {
        return;
    };
    let dir = std::env::temp_dir().join(format!("agyrs-filter-preview-budget-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let svc = test_service(dir.clone());

    // >20 KiB of matching output, exceeding both plugin and standalone
    // preview budgets so `select_log_lines` itself must keep the earliest matches.
    let cmd = r#"awk 'BEGIN { for (i=1; i<=400; i++) printf "MATCH_%d: payload_0123456789_payload_0123456789_payload\n", i }'"#;

    // (a1) Plugin compact screen budget with filter_regex and no tail_lines/tail_bytes.
    let plugin_res = svc
        .execute(
            ExecuteRequest {
                command: cmd.to_string(),
                compact: Some(true),
                options: ExecOptions {
                    filter_regex: Some("MATCH_".to_string()),
                    ..ExecOptions::default()
                },
                ..ExecuteRequest::default()
            },
            CancellationToken::new(),
            None,
            Some(DEFAULT_PLUGIN_COMPACT_SCREEN_BYTES),
        )
        .await
        .unwrap();
    let (plugin_compact, plugin_wire) =
        present_to_json_string(plugin_res, PresentOptions::new(true, false, None));
    assert!(
        plugin_wire.len() <= DEFAULT_PLUGIN_COMPACT_SCREEN_BYTES,
        "filter_regex must fit <= {} B, got {}",
        DEFAULT_PLUGIN_COMPACT_SCREEN_BYTES,
        plugin_wire.len()
    );
    assert_eq!(plugin_compact["truncated"], true);
    assert!(plugin_compact["log_id"].as_str().is_some());
    let plugin_out = plugin_compact["stdout"].as_str().unwrap_or("");
    assert!(
        plugin_out.contains("MATCH_1:"),
        "must keep earliest match under plugin budget: {plugin_out}"
    );
    assert!(
        !plugin_out.contains("MATCH_400:"),
        "must trim tail under plugin budget: {plugin_out}"
    );

    // (a2) Default standalone preview budget (16,384 B, no compact_screen_budget shrink) also
    // keeps earliest matches.
    let default_res = svc
        .execute(
            ExecuteRequest {
                command: cmd.to_string(),
                compact: Some(true),
                options: ExecOptions {
                    filter_regex: Some("MATCH_".to_string()),
                    ..ExecOptions::default()
                },
                ..ExecuteRequest::default()
            },
            CancellationToken::new(),
            None,
            None,
        )
        .await
        .unwrap();
    let (default_compact, _) =
        present_to_json_string(default_res, PresentOptions::new(true, false, None));
    assert_eq!(default_compact["truncated"], true);
    assert!(default_compact["log_id"].as_str().is_some());
    let default_out = default_compact["stdout"].as_str().unwrap_or("");
    assert!(
        default_out.contains("MATCH_1:"),
        "must keep earliest match under default preview budget: {default_out}"
    );
    assert!(
        !default_out.contains("MATCH_400:"),
        "must trim tail under default preview budget: {default_out}"
    );

    // (b) Explicit tail_bytes keeps tail matches even with filter_regex.
    let tail_res = svc
        .execute(
            ExecuteRequest {
                command: cmd.to_string(),
                compact: Some(true),
                options: ExecOptions {
                    filter_regex: Some("MATCH_".to_string()),
                    tail_bytes: Some(2048),
                    ..ExecOptions::default()
                },
                ..ExecuteRequest::default()
            },
            CancellationToken::new(),
            None,
            Some(DEFAULT_PLUGIN_COMPACT_SCREEN_BYTES),
        )
        .await
        .unwrap();
    let (tail_compact, tail_wire) =
        present_to_json_string(tail_res, PresentOptions::new(true, false, None));
    assert!(
        tail_wire.len() <= DEFAULT_PLUGIN_COMPACT_SCREEN_BYTES,
        "tail_bytes filter_regex must fit <= {} B, got {}",
        DEFAULT_PLUGIN_COMPACT_SCREEN_BYTES,
        tail_wire.len()
    );
    assert_eq!(tail_compact["truncated"], true);
    assert!(tail_compact["log_id"].as_str().is_some());
    let tail_out = tail_compact["stdout"].as_str().unwrap_or("");
    assert!(
        tail_out.contains("MATCH_400:"),
        "must keep tail matches when tail_bytes is set: {tail_out}"
    );
    assert!(
        !tail_out.contains("MATCH_1:"),
        "must trim head matches when tail_bytes is set: {tail_out}"
    );

    svc.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn real_git_bash_exec_digest_renders_csv_skeleton_and_retains_log_id() {
    use crate::shared::present::{PresentOptions, present_to_json_string};

    let Some(_git_bash_guard) = real_git_bash_guard().await else {
        return;
    };
    let dir = std::env::temp_dir().join(format!("agyrs-session-digest-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let svc = test_service(dir.clone());

    let cmd = "printf 'id,name,status\\n'; i=1; while [ $i -le 40 ]; do printf '%d,row_%02d,ok\\n' $i $i; i=$((i+1)); done";
    let res = svc
        .execute(
            ExecuteRequest {
                command: cmd.to_string(),
                options: ExecOptions {
                    digest: Some(true),
                    ..ExecOptions::default()
                },
                ..ExecuteRequest::default()
            },
            CancellationToken::new(),
            None,
            Some(COMPACT_SCREEN_BYTES),
        )
        .await
        .unwrap();

    let (compact, wire) = present_to_json_string(res, PresentOptions::new(true, false, None));
    assert!(wire.len() <= COMPACT_SCREEN_BYTES, "len={}", wire.len());
    let digest = compact["digest"].as_str().expect("must emit digest");
    assert!(
        digest.contains("table (csv) | 40 rows x 3 cols"),
        "{digest}"
    );
    assert!(compact.get("stdout").is_none());
    let log_id = compact["log_id"].as_str().expect("must retain log_id");
    assert!(svc.jobs().get_log(log_id).is_some());
    assert!(
        compact["read_hint"]
            .as_str()
            .is_some_and(|h| h.contains("\"offset_bytes\":0"))
    );

    svc.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn real_git_bash_and_pwsh_exec_batch_dag_diamond_file_spill_and_failure_gates() {
    let Some(_git_bash_guard) = real_git_bash_guard().await else {
        return;
    };
    let dir = std::env::temp_dir().join(format!("agyrs-session-dag-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let svc = test_service(dir.clone());

    // 1. Diamond DAG (`a -> b, c -> d`) with `omit_passing_output: true` still passes `$OUT_*`.
    let diamond = svc
        .execute_batch(
            BatchRequest {
                commands: vec![
                    BatchCommandItem {
                        id: Some("a".to_string()),
                        command: "printf 'root-val\\n'".to_string(),
                        ..BatchCommandItem::default()
                    },
                    BatchCommandItem {
                        id: Some("b".to_string()),
                        command: "printf 'B:%s' \"$OUT_a\"".to_string(),
                        after: Some(vec!["a".to_string()]),
                        ..BatchCommandItem::default()
                    },
                    BatchCommandItem {
                        id: Some("c".to_string()),
                        command: "printf 'C:%s' \"$OUT_a\"".to_string(),
                        after: Some(vec!["a".to_string()]),
                        ..BatchCommandItem::default()
                    },
                    BatchCommandItem {
                        id: Some("d".to_string()),
                        command: "printf '%s|%s|%s' \"${OUT_a:-UNSET}\" \"$OUT_b\" \"$OUT_c\""
                            .to_string(),
                        after: Some(vec!["b".to_string(), "c".to_string()]),
                        ..BatchCommandItem::default()
                    },
                ],
                omit_passing_output: Some(true),
                ..BatchRequest::default()
            },
            CancellationToken::new(),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(diamond["ok"], true, "{diamond}");
    assert_eq!(diamond["succeeded"], 4);
    assert_eq!(diamond["results"][0]["id"], "a");
    assert_eq!(diamond["results"][3]["id"], "d");
    // Verify via a non-omitted sibling or read log that d saw all upstream values:
    let d_log_id = diamond["results"][3]["log_id"]
        .as_str()
        .expect("omitted d must retain log_id")
        .to_string();
    let d_log = svc.jobs().get_log(&d_log_id).expect("d log present");
    let d_stdout = crate::output::capture_channel_for_compact(&d_log.stdout);
    assert_eq!(d_stdout, "UNSET|B:root-val|C:root-val");

    // 2. Large upstream output (> 16 KiB) passes `$FILE_<id>` (and omits `$OUT_<id>`), then temp dir drops.
    let big_dag = svc
        .execute_batch(
            BatchRequest {
                commands: vec![
                    BatchCommandItem {
                        id: Some("gen".to_string()),
                        command: "i=0; while [ $i -lt 1800 ]; do printf '0123456789'; i=$((i+1)); done".to_string(),
                        ..BatchCommandItem::default()
                    },
                    BatchCommandItem {
                        id: Some("bash_read".to_string()),
                        command: "printf '%s|%s' \"${OUT_gen:-UNSET}\" \"$(wc -c < \"$FILE_gen\" | tr -d ' ')\"; printf '%s' \"$FILE_gen\" > spill_path.txt".to_string(),
                        after: Some(vec!["gen".to_string()]),
                        ..BatchCommandItem::default()
                    },
                    BatchCommandItem {
                        id: Some("pwsh_read".to_string()),
                        shell: Some(crate::exec::Runtime::Pwsh),
                        command: "\"$($env:OUT_gen -eq $null)|$( (Get-Item $env:FILE_gen).Length )\"".to_string(),
                        after: Some(vec!["gen".to_string()]),
                        ..BatchCommandItem::default()
                    },
                ],
                ..BatchRequest::default()
            },
            CancellationToken::new(),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(big_dag["ok"], true, "{big_dag}");
    assert_eq!(big_dag["results"][1]["stdout"], "UNSET|18000");
    let pwsh_out = big_dag["results"][2]["stdout"]
        .as_str()
        .unwrap_or("")
        .trim();
    assert_eq!(pwsh_out, "True|18000", "{big_dag}");
    let spilled_file = std::fs::read_to_string(dir.join("spill_path.txt")).unwrap();
    assert!(
        !std::path::Path::new(spilled_file.trim()).exists(),
        "DAG spill file must be cleaned up when exec_batch returns: {spilled_file}"
    );

    // 3. Failure propagation (`a` fails -> `b` & `c` skipped BATCH_DEP_FAILED; `d` after_any runs with OUT_a).
    let fail_prop = svc
        .execute_batch(
            BatchRequest {
                commands: vec![
                    BatchCommandItem {
                        id: Some("a".to_string()),
                        command: "printf 'partial-out'; echo boom >&2; exit 4".to_string(),
                        ..BatchCommandItem::default()
                    },
                    BatchCommandItem {
                        id: Some("b".to_string()),
                        command: "echo should-skip-b".to_string(),
                        after: Some(vec!["a".to_string()]),
                        ..BatchCommandItem::default()
                    },
                    BatchCommandItem {
                        id: Some("c".to_string()),
                        command: "echo should-skip-c".to_string(),
                        after: Some(vec!["b".to_string()]),
                        ..BatchCommandItem::default()
                    },
                    BatchCommandItem {
                        id: Some("d".to_string()),
                        command: "printf 'SAW:%s' \"$OUT_a\"".to_string(),
                        after_any: Some(vec!["a".to_string()]),
                        ..BatchCommandItem::default()
                    },
                ],
                fail_fast: Some(false),
                ..BatchRequest::default()
            },
            CancellationToken::new(),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(fail_prop["ok"], false, "{fail_prop}");
    assert_eq!(fail_prop["failed"], 1);
    assert_eq!(fail_prop["not_started"], 2);
    assert_eq!(fail_prop["succeeded"], 1);
    assert_eq!(fail_prop["results"][1]["error_code"], "BATCH_DEP_FAILED");
    assert_eq!(fail_prop["results"][2]["error_code"], "BATCH_DEP_FAILED");
    assert_eq!(fail_prop["results"][3]["exit_code"], 0);
    assert_eq!(fail_prop["results"][3]["stdout"], "SAW:partial-out");

    // 4. `fail_fast: true` skips even `after_any` downstream with `BATCH_FAIL_FAST`.
    let fail_fast_dag = svc
        .execute_batch(
            BatchRequest {
                commands: vec![
                    BatchCommandItem {
                        id: Some("a".to_string()),
                        command: "exit 3".to_string(),
                        ..BatchCommandItem::default()
                    },
                    BatchCommandItem {
                        id: Some("d".to_string()),
                        command: "echo should-not-run".to_string(),
                        after_any: Some(vec!["a".to_string()]),
                        ..BatchCommandItem::default()
                    },
                ],
                fail_fast: Some(true),
                ..BatchRequest::default()
            },
            CancellationToken::new(),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(fail_fast_dag["results"][1]["status"], "not_started");
    assert_eq!(fail_fast_dag["results"][1]["error_code"], "BATCH_FAIL_FAST");

    // 5. Upstream handoff causes both `after` and `after_any` dependents to settle as `BATCH_DEP_FAILED`.
    let handoff_dag = svc
        .execute_batch(
            BatchRequest {
                commands: vec![
                    BatchCommandItem {
                        id: Some("slow".to_string()),
                        command: "sleep 10".to_string(),
                        ..BatchCommandItem::default()
                    },
                    BatchCommandItem {
                        id: Some("dep_ok".to_string()),
                        command: "echo never".to_string(),
                        after: Some(vec!["slow".to_string()]),
                        ..BatchCommandItem::default()
                    },
                    BatchCommandItem {
                        id: Some("dep_any".to_string()),
                        command: "echo never-any".to_string(),
                        after_any: Some(vec!["slow".to_string()]),
                        ..BatchCommandItem::default()
                    },
                ],
                foreground_wait_ms: Some(1_200),
                ..BatchRequest::default()
            },
            CancellationToken::new(),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(handoff_dag["handed_off"], 1, "{handoff_dag}");
    assert_eq!(handoff_dag["not_started"], 2, "{handoff_dag}");
    assert_eq!(handoff_dag["results"][1]["error_code"], "BATCH_DEP_FAILED");
    assert_eq!(handoff_dag["results"][2]["error_code"], "BATCH_DEP_FAILED");

    svc.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn dag_rejects_truncated_stdout_and_accepts_complete_stdout_with_open_stderr() {
    let Ok(python_exe) =
        crate::env::detect_python(false, Duration::from_secs(3), CancellationToken::new()).await
    else {
        let _ =
            crate::shared::require_env_test("DAG descendant pipe regression: Python unavailable");
        return;
    };
    let dir = std::env::temp_dir().join(format!(
        "agyrs-dag-descendant-pipe-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let script_path = dir.join("hold_pipe.py");
    std::fs::write(
        &script_path,
        r#"import os, subprocess, sys
fd = 1 if sys.argv[1] == "stdout" else 2
os.write(1, b"prefix")
subprocess.Popen(
    [sys.executable, "-c", f"import os, time; time.sleep(5); os.write({fd}, b'late')"],
    stdin=subprocess.DEVNULL,
    stdout=sys.stdout if fd == 1 else subprocess.DEVNULL,
    stderr=sys.stderr if fd == 2 else subprocess.DEVNULL,
)
"#,
    )
    .unwrap();
    let svc = test_service(dir.clone());
    let python_arg = python_exe.to_string_lossy().replace('\'', "''");
    let script_arg = script_path.to_string_lossy().replace('\'', "''");
    let producer = |id: &str, stream: &str| BatchCommandItem {
        id: Some(id.into()),
        command: format!("& '{python_arg}' '{script_arg}' {stream}"),
        shell: Some(crate::exec::Runtime::Pwsh),
        ..Default::default()
    };
    let reader = |id: &str| BatchCommandItem {
        command: format!(
            "import os
print(os.environ['OUT_{id}'])"
        ),
        after: Some(vec![id.into()]),
        ..Default::default()
    };
    let batch = svc
        .execute_batch(
            BatchRequest {
                commands: vec![
                    producer("a", "stdout"),
                    producer("b", "stderr"),
                    reader("a"),
                    reader("b"),
                    BatchCommandItem {
                        command: "print('still ran')".into(),
                        after_any: Some(vec!["a".into()]),
                        ..Default::default()
                    },
                ],
                shell: Some(crate::exec::Runtime::Python),
                ..Default::default()
            },
            CancellationToken::new(),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(batch["results"][0]["exit_code"], 0, "{batch}");
    assert_eq!(batch["results"][1]["exit_code"], 0, "{batch}");
    assert_eq!(batch["results"][2]["error_code"], "EXEC_FAILED", "{batch}");
    assert_eq!(batch["results"][4]["exit_code"], 0, "{batch}");
    assert!(
        batch["results"][2]["hint"]
            .as_str()
            .unwrap()
            .contains("before stdout reached EOF")
    );
    assert_eq!(
        batch["results"][3]["stdout"].as_str().unwrap().trim(),
        "prefix",
        "{batch}"
    );
    svc.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn dag_inputs_require_complete_output_but_finally_survives_fail_fast() {
    let Some(_guard) = real_git_bash_guard().await else {
        return;
    };
    let service = test_service(std::env::temp_dir());
    let request: BatchRequest = serde_json::from_value(json!({
        "commands": [
            {"command":"printf clean", "finally":true},
            {"id":"source", "command":"printf partial; exit 3"},
            {"command":"printf '%s' \"$OUT_source\"", "inputs":["source"]},
            {"command":"printf skipped", "after":["source"]},
            {"command":"printf '%s' \"$OUT_source\"", "inputs":["source"], "finally":true}
        ],
        "concurrency":1,
        "fail_fast":true
    }))
    .unwrap();
    let run = |request| service.execute_batch(request, CancellationToken::new(), None, None);
    let fast = run(request.clone()).await.unwrap();
    assert_eq!(fast["results"][0]["stdout"], "clean", "{fast}");
    assert_eq!(
        fast["results"][2]["error_code"], "BATCH_FAIL_FAST",
        "{fast}"
    );
    assert_eq!(fast["results"][4]["stdout"], "partial", "{fast}");
    let mut slow = request.clone();
    slow.fail_fast = Some(false);
    slow.commands[1].command = "printf partial; sleep 10".into();
    slow.commands[1].timeout_ms = Some(1_000);
    slow.commands[0].finally = None;
    slow.commands[0].after_any = Some(vec!["source".into()]);
    let timed = run(slow).await.unwrap();
    assert_eq!(timed["results"][0]["stdout"], "clean", "{timed}");
    assert_eq!(timed["results"][1]["timed_out"], true, "{timed}");
    for index in [2, 4] {
        assert_eq!(
            timed["results"][index]["error_code"], "EXEC_FAILED",
            "{timed}"
        );
    }
    assert_eq!(
        timed["results"][3]["error_code"], "BATCH_DEP_FAILED",
        "{timed}"
    );
    let cancel = CancellationToken::new();
    cancel.cancel();
    let cancelled = service
        .execute_batch(request, cancel, None, None)
        .await
        .unwrap();
    assert_eq!(cancelled["not_started"], 5, "{cancelled}");
    service.close().await;
}

#[tokio::test]
async fn real_git_bash_dag_files_preserve_full_json_and_opt_in_raw_bytes() {
    use crate::output::StreamEncoding;
    use sha2::{Digest, Sha256};

    let Some(_git_bash_guard) = real_git_bash_guard().await else {
        return;
    };
    let dir = std::env::temp_dir().join(format!("agyrs-dag-data-{}", Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let svc = test_service(dir.clone());
    let payload = "j".repeat(9 * 1024 * 1024);
    std::fs::write(
        dir.join("large.json"),
        serde_json::to_vec(&payload).unwrap(),
    )
    .unwrap();
    let text = "测试".repeat(1150);
    let utf16: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
    std::fs::write(dir.join("utf16.bin"), &utf16).unwrap();
    let bytes = [0xff, 0xfe, 0x1b, b'[', b'0', b'm', 0, 0x80, 0x0a];
    std::fs::write(dir.join("bytes.bin"), bytes).unwrap();
    let batch = svc
        .execute_batch(
            BatchRequest {
                commands: vec![
                    BatchCommandItem {
                        id: Some("json".into()),
                        command: "cat large.json".into(),
                        ..Default::default()
                    },
                    BatchCommandItem {
                        id: Some("text".into()),
                        command: "cat utf16.bin".into(),
                        options: Some(ExecOptions {
                            encoding: Some(StreamEncoding::Utf16Le),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    BatchCommandItem {
                        id: Some("bin".into()),
                        command: "cat bytes.bin".into(),
                        raw_file: Some(true),
                        ..Default::default()
                    },
                    BatchCommandItem {
                        after: Some(vec!["json".into(), "text".into(), "bin".into()]),
                        command: r#"cp "$FILE_json" copy.json && cp "$FILE_text" copy.txt && sha256sum < "$FILE_bin" | cut -d' ' -f1"#.into(),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
            CancellationToken::new(),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(batch["succeeded"], 4, "{batch}");
    let copy = std::fs::read(dir.join("copy.json")).unwrap();
    let parsed: String = serde_json::from_slice(&copy).unwrap();
    assert!(parsed == payload, "downstream JSON payload differs");
    assert_eq!(std::fs::read_to_string(dir.join("copy.txt")).unwrap(), text);
    assert_eq!(
        batch["results"][3]["stdout"].as_str().unwrap().trim(),
        Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    );
    svc.close().await;
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn real_git_bash_exec_batch_fail_fast_aborts_in_flight_and_keeps_outer_cancel_handoff() {
    let Some(_git_bash_guard) = real_git_bash_guard().await else {
        return;
    };
    let dir = std::env::temp_dir().join(format!("agyrs-fail-fast-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let svc = test_service(dir.clone());

    // Case A: concurrent fail_fast=true actively kills in-flight sibling, skips queued item,
    // and sorts root-cause failure ahead of BATCH_FAIL_FAST entries.
    let started = std::time::Instant::now();
    let ff = svc
        .execute_batch(
            BatchRequest {
                commands: vec![
                    BatchCommandItem {
                        command: "sleep 30".to_string(),
                        ..BatchCommandItem::default()
                    },
                    BatchCommandItem {
                        command: "sleep 0.6; echo root-cause >&2; exit 7".to_string(),
                        ..BatchCommandItem::default()
                    },
                    BatchCommandItem {
                        command: "echo should-not-run".to_string(),
                        ..BatchCommandItem::default()
                    },
                ],
                concurrency: Some(2),
                fail_fast: Some(true),
                ..BatchRequest::default()
            },
            CancellationToken::new(),
            None,
            None,
        )
        .await
        .unwrap();

    assert!(
        started.elapsed() < Duration::from_secs(10),
        "fail_fast should abort in-flight sleep 30 promptly: elapsed={:?}, ff={ff}",
        started.elapsed()
    );
    assert_eq!(ff["ok"], false, "{ff}");
    assert_eq!(ff["handed_off"], 0, "{ff}");
    assert_eq!(svc.jobs().running_background(), 0);
    assert_eq!(ff["failure_summary"][0]["index"], 1, "{ff}");
    assert_eq!(ff["failure_summary"][0]["exit_code"], 7, "{ff}");
    assert_eq!(ff["results"][0]["error_code"], "BATCH_FAIL_FAST", "{ff}");
    assert_eq!(ff["results"][0]["killed_by"], "kill", "{ff}");
    assert_eq!(ff["results"][2]["status"], "not_started", "{ff}");
    assert_eq!(ff["results"][2]["error_code"], "BATCH_FAIL_FAST", "{ff}");

    // Case B: outer cancel with fail_fast=true still hands off in-flight jobs to background.
    let outer_cancel = CancellationToken::new();
    let cancel_trigger = outer_cancel.clone();
    let svc_ref = &svc;
    let cancel_fut = async move {
        for _ in 0..100 {
            if svc_ref.in_flight_count() > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        cancel_trigger.cancel();
    };
    let batch_fut = svc.execute_batch(
        BatchRequest {
            commands: vec![
                BatchCommandItem {
                    command: "sleep 2".to_string(),
                    ..BatchCommandItem::default()
                },
                BatchCommandItem {
                    command: "sleep 2".to_string(),
                    ..BatchCommandItem::default()
                },
            ],
            concurrency: Some(2),
            fail_fast: Some(true),
            foreground_wait_ms: Some(15_000),
            ..BatchRequest::default()
        },
        outer_cancel,
        None,
        None,
    );

    let (cancelled_batch, ()) = tokio::join!(batch_fut, cancel_fut);
    let cancelled_batch = cancelled_batch.unwrap();
    assert!(
        cancelled_batch["handed_off"].as_u64().unwrap_or(0) >= 1,
        "outer cancel must still hand off rather than kill via fail_fast: {cancelled_batch}"
    );
    let results = cancelled_batch["results"].as_array().unwrap();
    assert!(
        results
            .iter()
            .all(|r| r.get("error_code").and_then(|v| v.as_str()) != Some("BATCH_FAIL_FAST")),
        "outer cancel must not tag items with BATCH_FAIL_FAST: {cancelled_batch}"
    );

    svc.close().await;

    // Case C: queue-contention P1 regression — one sibling running, one blocked in
    // `acquire_foreground_slot` when outer cancel fires. The queued item settles with
    // `EXEC_CANCELLED`, which must NOT fire `fail_fast_abort` to kill the running sibling.
    let q_jobs = Arc::new(JobRegistry::with_limits(RegistryLimits {
        audit_target: AuditTarget::Disabled,
        ..RegistryLimits::default()
    }));
    let svc_queue = ExecutionService::with_config(ExecutionServiceConfig {
        jobs: q_jobs,
        semaphore: Arc::new(FifoSemaphore::new(1)),
        workspace: Arc::new(StaticWorkspaceProvider::new(dir.clone())),
        audit_target: AuditTarget::Disabled,
        spill_dir: None,
        stdout_tap: None,
        stderr_tap: None,
        one_shot: false,
        reachable_exits: None,
        output_compactor: None,
        read_only_dirs: Vec::new(),
    });

    let q_cancel = CancellationToken::new();
    let q_trigger = q_cancel.clone();
    let svc_q_ref = &svc_queue;
    let q_cancel_fut = async move {
        for _ in 0..100 {
            if svc_q_ref.in_flight_count() > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        q_trigger.cancel();
    };
    let q_batch_fut = svc_queue.execute_batch(
        BatchRequest {
            commands: vec![
                BatchCommandItem {
                    command: "sleep 4".to_string(),
                    ..BatchCommandItem::default()
                },
                BatchCommandItem {
                    command: "sleep 4".to_string(),
                    ..BatchCommandItem::default()
                },
            ],
            concurrency: Some(2),
            fail_fast: Some(true),
            foreground_wait_ms: Some(15_000),
            ..BatchRequest::default()
        },
        q_cancel,
        None,
        None,
    );

    let (queued_cancel, ()) = tokio::join!(q_batch_fut, q_cancel_fut);
    let queued_cancel = queued_cancel.unwrap();
    assert_eq!(queued_cancel["handed_off"], 1, "{queued_cancel}");
    let q_results = queued_cancel["results"].as_array().unwrap();
    assert!(
        q_results
            .iter()
            .any(|r| r.get("job_id").and_then(|v| v.as_str()).is_some()),
        "running sibling must hand off to a background job: {queued_cancel}"
    );
    assert!(
        q_results
            .iter()
            .any(|r| r.get("error_code").and_then(|v| v.as_str()) == Some("EXEC_CANCELLED")),
        "queued sibling must settle as EXEC_CANCELLED: {queued_cancel}"
    );
    assert!(
        q_results
            .iter()
            .all(|r| r.get("error_code").and_then(|v| v.as_str()) != Some("BATCH_FAIL_FAST")),
        "outer cancel on queued sibling must not trigger BATCH_FAIL_FAST: {queued_cancel}"
    );

    svc_queue.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn disabled_job_wait_executes_synchronously_without_handoff_and_preserves_raw_dag_bytes() {
    let _gate = REAL_BASH_TEST_GATE.acquire().await.unwrap();
    if !has_git_bash().await {
        let _ = crate::shared::require_env_test(
            "disabled_job_wait_executes_synchronously_without_handoff: Git Bash unavailable",
        );
        return;
    }

    let dir = std::env::temp_dir().join(format!("agyrs-sync-no-jw-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();

    let exits = crate::shared::tools::ReachableExits {
        log_read: true,
        ..crate::shared::tools::ReachableExits::cli_only()
    };
    let jobs = Arc::new(JobRegistry::with_limits(RegistryLimits {
        audit_target: AuditTarget::Disabled,
        reachable_exits: exits,
        ..RegistryLimits::default()
    }));
    let svc = ExecutionService::with_config(ExecutionServiceConfig {
        jobs,
        workspace: Arc::new(StaticWorkspaceProvider::new(dir.clone())),
        audit_target: AuditTarget::Disabled,
        reachable_exits: Some(exits),
        ..ExecutionServiceConfig::default()
    });

    // 1. Reject full-profile options before launch. The synchronous limit itself is valid.
    for (wait, timeout, field) in [
        (Some(25), None, "foreground_wait_ms"),
        (None, Some(240_000), "timeout_ms"),
    ] {
        let error = svc
            .execute(
                ExecuteRequest {
                    command: "echo unexpected > launched.txt".into(),
                    foreground_wait_ms: wait,
                    timeout_ms: timeout,
                    ..ExecuteRequest::default()
                },
                CancellationToken::new(),
                None,
                None,
            )
            .await
            .unwrap_err();
        assert!(error.contains(field), "{error}");
    }
    assert!(!dir.join("launched.txt").exists());
    let ok_res = svc
        .execute(
            ExecuteRequest {
                command: "sleep 0.35; echo sync_done".to_string(),
                timeout_ms: Some(crate::shared::limits::FOREGROUND_MS),
                ..ExecuteRequest::default()
            },
            CancellationToken::new(),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(ok_res["exit_code"], 0, "{ok_res}");
    assert_eq!(ok_res["still_running"], false, "{ok_res}");
    assert_eq!(ok_res["timeout_ms"], crate::shared::limits::FOREGROUND_MS);
    assert!(ok_res.get("job_id").is_none(), "{ok_res}");
    assert!(
        ok_res["stdout"]
            .as_str()
            .unwrap_or("")
            .contains("sync_done")
    );

    // 2. Timeout kills process tree and never returns an unreachable job_id.
    let to_res = svc
        .execute(
            ExecuteRequest {
                command: "sleep 10".to_string(),
                timeout_ms: Some(1_000),
                ..ExecuteRequest::default()
            },
            CancellationToken::new(),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(to_res["timed_out"], true, "{to_res}");
    assert_eq!(to_res["still_running"], false, "{to_res}");
    assert!(to_res.get("job_id").is_none(), "{to_res}");
    assert_eq!(to_res["timeout_ms"], 1_000, "{to_res}");
    assert!(!to_res["hint"].as_str().unwrap().contains("job_start"));

    let batch = svc
        .execute_batch(
            crate::session::BatchRequest {
                commands: vec![
                    BatchCommandItem {
                        id: Some("s1".to_string()),
                        command: "sleep 0.4 && printf 'ghp_1234567890abcdef1234567890'".to_string(),
                        ..BatchCommandItem::default()
                    },
                    BatchCommandItem {
                        id: Some("s2".to_string()),
                        after: Some(vec!["s1".to_string()]),
                        command: "printf '%s' \"${#OUT_s1}\"".to_string(),
                        ..BatchCommandItem::default()
                    },
                ],
                ..crate::session::BatchRequest::default()
            },
            CancellationToken::new(),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(batch["ok"], true, "{batch}");
    let r0 = batch["results"][0]["stdout"].as_str().unwrap_or("");
    let r1 = batch["results"][1]["stdout"].as_str().unwrap_or("");
    assert_eq!(r0, "ghp_1234567890abcdef1234567890", "{batch}");
    assert_eq!(r1, r0.len().to_string(), "{batch}");

    svc.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}
