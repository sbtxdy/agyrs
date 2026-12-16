//! Real Windows pipes, including backpressure and cancellation.

use super::*;
use crate::exec::Runtime;
use crate::jobs::{JobRecord, ReadJobRequest, ReadySpec, RegistryLimits, WriteJobRequest};
use crate::shared::limits::{COMPACT_SCREEN_BYTES, MAX_JOB_WAIT_MS, MAX_STDIN_BYTES};
use uuid::Uuid;

async fn python_available() -> bool {
    crate::env::detect_python(false, Duration::from_secs(3), CancellationToken::new())
        .await
        .is_ok()
        || crate::shared::require_env_test("interactive stdin tests: Python unavailable")
}

fn session(audit_target: AuditTarget) -> Arc<ExecutionService> {
    ExecutionService::with_config(ExecutionServiceConfig {
        jobs: Arc::new(JobRegistry::with_limits(RegistryLimits {
            audit_target: audit_target.clone(),
            ..Default::default()
        })),
        workspace: Arc::new(StaticWorkspaceProvider::new(std::env::temp_dir())),
        audit_target,
        ..Default::default()
    })
}

fn launch(script: &str) -> ExecuteRequest {
    ExecuteRequest {
        shell: Runtime::Python,
        command: script.into(),
        run_in_background: true,
        interactive: true,
        timeout_ms: Some(20_000),
        ..Default::default()
    }
}

fn input(id: &str, text: &str, close_stdin: bool) -> WriteJobRequest {
    WriteJobRequest {
        job_id: id.to_owned(),
        stdin: (!text.is_empty()).then(|| text.to_owned()),
        close_stdin,
        timeout_ms: Some(5_000),
    }
}

async fn start(svc: &Arc<ExecutionService>, request: ExecuteRequest) -> Arc<JobRecord> {
    let wait_for_ready = request.ready.is_some();
    let out = svc
        .execute(request, CancellationToken::new(), None, None)
        .await
        .unwrap();
    if wait_for_ready {
        assert_eq!(out["wait_reason"], "matched", "{out}");
    }
    assert_eq!(out["interactive"], true, "{out}");
    assert_eq!(out["stdin_closed"], false, "{out}");
    let id = out["job_id"].as_str().unwrap();
    svc.jobs().get_job(id).unwrap()
}

async fn finish(job: &JobRecord) {
    tokio::time::timeout(Duration::from_secs(8), job.wait_finished())
        .await
        .expect("job must settle");
    assert_eq!(job.handle.stdin_closed(), Some(true));
}

#[test]
fn request_validation_guards_bytes_ids_timeouts_and_foreground() {
    for invalid in ["".into(), " ".into(), "x\n".into(), "j".repeat(129)] {
        assert!(input(&invalid, "x", false).validate().is_err());
    }
    assert!(input("job", "", false).validate().is_err());
    assert!(input("job", "", true).validate().is_ok());
    assert!(
        input("job", &"界".repeat(MAX_STDIN_BYTES / 3 + 1), false)
            .validate()
            .is_err()
    );
    let mut req = input("job", &"a".repeat(MAX_STDIN_BYTES), false);
    for ms in [0, MAX_JOB_WAIT_MS + 1] {
        req.timeout_ms = Some(ms);
        assert!(req.validate().is_err());
    }
    req.timeout_ms = Some(MAX_JOB_WAIT_MS);
    assert!(req.validate().is_ok());
    let mut req = launch("print(0)");
    req.run_in_background = false;
    assert!(
        validate_execute_request(&req)
            .unwrap_err()
            .contains("interactive")
    );
    req.run_in_background = true;
    req.one_shot = true;
    assert!(
        validate_execute_request(&req)
            .unwrap_err()
            .contains("interactive")
    );
}

#[tokio::test]
async fn ordered_input_ready_eof_and_session_isolation() {
    if !python_available().await {
        return;
    }
    let audit = std::env::temp_dir().join(format!("agyrs-input-{}.jsonl", Uuid::new_v4()));
    let svc = session(AuditTarget::Path(audit.clone()));
    let mut req = launch(
        "import sys\nprint('FIRST', len(input()), flush=True)\nprint('SECOND', len(input()), flush=True)\nprint(sys.stdin.buffer.read().hex())",
    );
    req.stdin = Some("private-initial\n".into());
    req.ready = Some(JobStartReady {
        spec: ReadySpec {
            text: Some("FIRST 15".into()),
            ..Default::default()
        },
        wait_ms: Some(8_000),
    });
    let job = start(&svc, req).await;
    let id = &job.job_id;
    let cancel = CancellationToken::new;
    let other = session(AuditTarget::Disabled);
    let unavailable = other
        .write_job(&input(id, "unexpected", false), cancel())
        .await;
    assert_eq!(unavailable["error_code"], "JOB_NOT_FOUND");
    assert_eq!(unavailable["status_known"], false);
    assert_eq!(unavailable["bytes_written"], 0);
    other.close().await;

    let cancelled = cancel();
    cancelled.cancel();
    let receipt = svc.write_job(&input(id, "ignored", true), cancelled).await;
    assert_eq!(receipt["error_code"], "EXEC_CANCELLED");
    assert_eq!(receipt["stdin_closed"], false);
    let receipt = svc
        .write_job(&input(id, "private-next\n", false), cancel())
        .await;
    assert_eq!(receipt["bytes_written"], 13, "{receipt}");
    assert_eq!(receipt["stdin_closed"], false);
    assert!(!receipt.to_string().contains("private-next"));

    let wait = ReadJobRequest {
        job_id: Some(id.clone()),
        ready: Some(ReadySpec {
            text: Some("SECOND [0-9]+".to_string()),
            regex: true,
            ..Default::default()
        }),
        wait_ms: Some(8_000),
        ..Default::default()
    };
    let observed = svc
        .read_prepared(
            &wait,
            svc.prepare_read(&wait).unwrap(),
            cancel(),
            None,
            Some(COMPACT_SCREEN_BYTES),
        )
        .await;
    assert_eq!(observed["wait_reason"], "matched", "{observed}");
    assert_eq!(observed["match"]["text"], "SECOND 12");
    let receipt = svc.write_job(&input(id, "字\r\n\0", true), cancel()).await;
    assert_eq!(receipt["bytes_written"], 6);
    assert_eq!(receipt["stdin_closed"], true);
    finish(&job).await;
    assert_eq!(job.exit_code(), Some(0));
    let stdout = String::from_utf8(job.handle.stdout().memory_head()).unwrap();
    assert!(stdout.contains("e5ad970d0a00"), "{stdout}");
    let last = svc.write_job(&input(id, "", true), cancel()).await;
    assert_eq!(last["error_code"], "JOB_STDIN_CLOSED");
    assert_eq!(last["bytes_written"], 0);
    svc.close().await;
    let log = std::fs::read_to_string(&audit).unwrap();
    assert!(log.contains(id));
    assert!(!log.contains("private-initial") && !log.contains("private-next"));
    std::fs::remove_file(audit).unwrap();
}

#[tokio::test]
async fn bash_and_pwsh_receive_interactive_data_without_an_implicit_newline() {
    let svc = session(AuditTarget::Disabled);
    for (shell, script) in [
        (
            Runtime::Bash,
            r#"echo READY; read -r answer; printf 'reply=%s\n' "$answer""#,
        ),
        (
            Runtime::Pwsh,
            r#"[Console]::WriteLine('READY'); [Console]::WriteLine('reply=' + [Console]::ReadLine())"#,
        ),
    ] {
        let timeout = Duration::from_secs(3);
        let cancel = CancellationToken::new();
        let available = if shell == Runtime::Bash {
            crate::env::detect_bash(false, timeout, cancel)
                .await
                .is_ok()
        } else {
            crate::env::detect_pwsh(false, timeout, cancel)
                .await
                .is_ok()
        };
        if !available {
            let _ = crate::shared::require_env_test("interactive tests need Bash and PowerShell");
            continue;
        }
        let mut req = launch(script);
        req.shell = shell;
        req.ready = Some(JobStartReady {
            spec: ReadySpec {
                text: Some("READY".into()),
                ..Default::default()
            },
            wait_ms: Some(8_000),
        });
        let job = start(&svc, req).await;
        for segment in ["part-", "two\n"] {
            let receipt = svc
                .write_job(
                    &input(&job.job_id, segment, false),
                    CancellationToken::new(),
                )
                .await;
            assert_eq!(receipt["bytes_written"], segment.len(), "{receipt}");
        }
        finish(&job).await;
        assert_eq!(job.exit_code(), Some(0));
        let stdout = String::from_utf8(job.handle.stdout().memory_head()).unwrap();
        assert!(stdout.contains("reply=part-two"), "{shell:?}: {stdout}");
        let closed = svc
            .write_job(
                &input(&job.job_id, "extra", false),
                CancellationToken::new(),
            )
            .await;
        assert_eq!(closed["error_code"], "JOB_STDIN_CLOSED");
    }
    svc.close().await;
}

#[tokio::test]
async fn cancelled_or_dropped_unpublished_starts_reap_the_child_before_initial_input() {
    if !python_available().await {
        return;
    }
    for drop_caller in [false, true] {
        let svc = session(AuditTarget::Disabled);
        let (started, mut launched) = tokio::sync::mpsc::channel(1);
        let (_, resume) = svc
            .before_background_registration
            .get_or_init(|| (started, tokio::sync::Notify::new()));
        let mut req = launch("import time\ntime.sleep(15)");
        req.stdin = Some("initial".into());
        let cancel = CancellationToken::new();
        let task = {
            let svc = Arc::clone(&svc);
            let cancel = cancel.clone();
            tokio::spawn(async move { svc.execute(req, cancel, None, None).await.unwrap() })
        };
        let pid = tokio::time::timeout(Duration::from_secs(8), launched.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(crate::win32::is_owned_pid_alive(pid));
        if drop_caller {
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
            resume.notify_one();
        } else {
            cancel.cancel();
            resume.notify_one();
            let receipt = task.await.unwrap();
            assert_eq!(receipt["error_code"], "EXEC_CANCELLED", "{receipt}");
            assert!(receipt.get("job_id").is_none());
        }
        // Synchronize with the detached owner after it has reaped the process.
        let fence = tokio::time::timeout(Duration::from_secs(8), svc.launches.write())
            .await
            .unwrap();
        assert!(!crate::win32::is_owned_pid_alive(pid));
        assert!(svc.jobs().list_snapshot(false).jobs.is_empty());
        drop(fence);
        svc.close().await;
    }
}

#[tokio::test]
async fn job_lifetime_interrupts_backpressured_initial_input_without_losing_its_id() {
    if !python_available().await {
        return;
    }
    let svc = session(AuditTarget::Disabled);
    let mut req = launch("import time\ntime.sleep(15)");
    req.stdin = Some("x".repeat(MAX_STDIN_BYTES));
    req.timeout_ms = Some(1_000);
    let out = tokio::time::timeout(
        Duration::from_secs(8),
        svc.execute(req, CancellationToken::new(), None, None),
    )
    .await
    .expect("job lifetime must interrupt the initial write")
    .unwrap();
    assert_eq!(out["error_code"], "JOB_STDIN_CLOSED", "{out}");
    assert_eq!(out["partial"], true);
    assert_eq!(out["stdin_closed"], true);
    assert!(out["bytes_written"].as_u64().unwrap() > 0);
    let job = svc.jobs().get_job(out["job_id"].as_str().unwrap()).unwrap();
    finish(&job).await;
    assert_eq!(job.killed_by(), Some(KillReason::Timeout));
    svc.close().await;
}

#[tokio::test]
async fn concurrent_writes_keep_frames_intact_and_close_only_sends_eof() {
    if !python_available().await {
        return;
    }
    let svc = session(AuditTarget::Disabled);
    let mut req = launch(
        "import sys\na=sys.stdin.buffer.read()\nprint(len(a), a==b'A'*200000 + b'B'*200000)",
    );
    req.stdin = Some("A".repeat(100_000));
    let job = start(&svc, req).await;
    let id = &job.job_id;
    let first = input(id, &"A".repeat(100_000), false);
    let second = input(id, &"B".repeat(200_000), false);
    let close = input(id, "", true);
    let (a, b, c) = tokio::join! {
        biased;
        svc.write_job(&first, CancellationToken::new()),
        svc.write_job(&second, CancellationToken::new()),
        svc.write_job(&close, CancellationToken::new()),
    };
    assert_eq!(a["bytes_written"], 100_000, "{a}");
    assert_eq!(b["bytes_written"], 200_000, "{b}");
    assert_eq!(c["bytes_written"], 0, "{c}");
    assert_eq!(c["stdin_closed"], true);
    finish(&job).await;
    assert_eq!(job.exit_code(), Some(0));
    assert_eq!(
        String::from_utf8(job.handle.stdout().memory_head())
            .unwrap()
            .trim(),
        "400000 True"
    );
    svc.close().await;
}

#[tokio::test]
async fn backpressure_includes_queue_wait_and_reports_partial_delivery_on_cancel() {
    if !python_available().await {
        return;
    }
    let svc = session(AuditTarget::Disabled);
    let job = start(&svc, launch("import time\ntime.sleep(15)")).await;
    let id = &job.job_id;
    let full = input(id, &"x".repeat(MAX_STDIN_BYTES), false);
    let cancel = CancellationToken::new();
    let sending = svc.write_job(&full, cancel.clone());
    tokio::pin!(sending);
    // The first poll writes at most one 64 KiB chunk then deliberately yields.
    tokio::select! {
        biased;
        result = &mut sending => panic!("unexpected immediate completion: {result}"),
        () = std::future::ready(()) => {}
    }
    let mut queued = input(id, "should not arrive", false);
    queued.timeout_ms = Some(50);
    let expired = svc.write_job(&queued, CancellationToken::new()).await;
    assert_eq!(expired["error_code"], "JOB_WRITE_TIMEOUT");
    assert_eq!(expired["bytes_written"], 0);
    assert_eq!(expired["stdin_closed"], false);
    cancel.cancel();
    let result = sending.await;
    assert_eq!(result["error_code"], "EXEC_CANCELLED");
    assert_eq!(result["partial"], true);
    assert_eq!(result["stdin_closed"], true);
    assert!((1..MAX_STDIN_BYTES as u64).contains(&result["bytes_written"].as_u64().unwrap()));
    let closed = svc.write_job(&full, CancellationToken::new()).await;
    assert_eq!(closed["error_code"], "JOB_STDIN_CLOSED");
    assert_eq!(closed["bytes_written"], 0);
    svc.close().await;
    finish(&job).await;
}

#[tokio::test]
async fn graceful_stop_refuses_more_input_before_the_stop_worker_runs() {
    if !python_available().await {
        return;
    }
    let svc = session(AuditTarget::Disabled);
    let mut launch_req = launch(
        "import sys\nprint('READY', flush=True)\nsys.stdin.buffer.read()\nprint('EARLY_EOF')",
    );
    launch_req.ready = Some(JobStartReady {
        spec: ReadySpec {
            text: Some("READY".into()),
            ..Default::default()
        },
        wait_ms: Some(8_000),
    });
    let job = start(&svc, launch_req).await;
    let req = crate::jobs::StopJobRequest {
        job_id: job.job_id.clone(),
        graceful_ms: 1_600,
        ..Default::default()
    };
    let stopping = svc.stop_job(&req);
    tokio::pin!(stopping);
    // Poll through prepare_stop on this current-thread runtime. The spawned
    // stop worker cannot have run yet, so the child is still reading stdin.
    tokio::select! {
        biased;
        result = &mut stopping => panic!("unexpected immediate stop: {result}"),
        () = std::future::ready(()) => {}
    }
    assert!(job.handle.is_kill_pending());
    assert!(!job.handle.is_exited());
    for (text, eof) in [("ignored", false), ("", true)] {
        let result = svc
            .write_job(&input(&job.job_id, text, eof), CancellationToken::new())
            .await;
        assert_eq!(result["error_code"], "JOB_STDIN_CLOSED", "{result}");
        assert_eq!(result["bytes_written"], 0, "{result}");
        assert_eq!(result["stdin_closed"], true, "{result}");
    }
    let result = stopping.await;
    assert_eq!(result["status"], "killed", "{result}");
    finish(&job).await;
    assert_eq!(job.killed_by(), Some(KillReason::Kill));
    let stdout = String::from_utf8(job.handle.stdout().memory_head()).unwrap();
    assert!(!stdout.contains("EARLY_EOF"), "{stdout}");
    svc.close().await;
}

#[tokio::test]
async fn full_pipe_times_out_and_kill_and_shutdown_interrupt_pending_input() {
    if !python_available().await {
        return;
    }
    for mode in ["timeout", "kill", "shutdown", "drop"] {
        let svc = session(AuditTarget::Disabled);
        let job = start(&svc, launch("import time\ntime.sleep(15)")).await;
        let id = &job.job_id;
        let mut full = input(id, &"x".repeat(MAX_STDIN_BYTES), true);
        if mode == "timeout" {
            full.timeout_ms = Some(100);
        }
        {
            let sending = svc.write_job(&full, CancellationToken::new());
            tokio::pin!(sending);
            tokio::select! {
                biased;
                result = &mut sending => panic!("unexpected immediate completion: {result}"),
                () = std::future::ready(()) => {}
            }
            if mode == "kill" {
                let killed = svc
                    .stop_job(&crate::jobs::StopJobRequest {
                        job_id: id.clone(),
                        ..Default::default()
                    })
                    .await;
                assert_eq!(killed["status"], "killed", "{killed}");
            } else if mode == "shutdown" {
                svc.close().await;
            }
            if mode != "drop" {
                let result = tokio::time::timeout(Duration::from_secs(2), sending)
                    .await
                    .unwrap();
                let expected = match mode {
                    "timeout" => "JOB_WRITE_TIMEOUT",
                    "kill" => "JOB_STDIN_CLOSED",
                    _ => "SERVER_CLOSED",
                };
                assert_eq!(result["error_code"], expected, "{result}");
                assert_eq!(result["partial"], true, "{result}");
            }
        }
        assert_eq!(job.handle.stdin_closed(), Some(true));
        svc.close().await;
        finish(&job).await;
        assert!(!crate::win32::is_pid_alive(job.pid()));
    }
}

#[tokio::test]
async fn refuses_interpreter_and_noninteractive_writes_and_honors_job_timeout() {
    let svc = session(AuditTarget::Disabled);
    let blocked = svc
        .execute(
            ExecuteRequest {
                command: "bash -s".into(),
                interactive: true,
                run_in_background: true,
                ..Default::default()
            },
            CancellationToken::new(),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(blocked["error_code"], "HOST_APPROVAL_REQUIRED", "{blocked}");
    assert!(svc.running_pids().is_empty());
    if !python_available().await {
        svc.close().await;
        return;
    }
    let mut req = launch("print(input())");
    req.interactive = false;
    req.stdin = Some("ordinary\n".into());
    let out = svc
        .execute(req, CancellationToken::new(), None, None)
        .await
        .unwrap();
    let id = out["job_id"].as_str().unwrap();
    let receipt = svc
        .write_job(&input(id, "ignored", false), CancellationToken::new())
        .await;
    assert_eq!(receipt["error_code"], "JOB_NOT_INTERACTIVE");
    assert_eq!(receipt["bytes_written"], 0);
    let mut req = launch("import sys\nsys.stdin.read()");
    req.timeout_ms = Some(1_000);
    let timed = start(&svc, req).await;
    finish(&timed).await;
    assert_eq!(timed.killed_by(), Some(KillReason::Timeout));
    svc.close().await;
}
