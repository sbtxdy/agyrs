use super::*;
use crate::jobs::{AuditTarget, JobRegistry, RegistryLimits, StreamSelection};
use crate::session::{ExecutionServiceConfig, FifoSemaphore};
use std::path::Path;
use uuid::Uuid;

fn test_service(dir: &Path) -> Arc<ExecutionService> {
    let target = AuditTarget::Path(dir.join("audit.jsonl"));
    ExecutionService::with_config(ExecutionServiceConfig {
        jobs: Arc::new(JobRegistry::with_limits(RegistryLimits {
            audit_target: target.clone(),
            ..RegistryLimits::default()
        })),
        semaphore: Arc::new(FifoSemaphore::new(1)),
        spill_dir: Some(dir.join("spill")),
        audit_target: target,
        ..ExecutionServiceConfig::default()
    })
}

fn assert_no_retained_handles(svc: &ExecutionService) {
    let snap = svc.jobs().list_snapshot(true);
    assert!(snap.jobs.is_empty() && snap.logs.is_empty());
}

fn request(dir: &Path, command: &str, timeout: Duration) -> InlineVerifyRequest {
    InlineVerifyRequest {
        runtime: None,
        foreground_wait_ms: None,
        command: command.to_owned(),
        cwd: dir.to_owned(),
        deadline: Instant::now() + timeout,
        capture_bytes: 128,
        retain_log: true,
    }
}

#[tokio::test]
async fn verify_respects_read_only_dirs_before_launch_or_handoff() {
    let dir = std::env::temp_dir().join(format!("agyrs-verify-policy-{}", Uuid::new_v4()));
    let svc = ExecutionService::with_config(ExecutionServiceConfig {
        read_only_dirs: vec![dir.join("protected")],
        ..ExecutionServiceConfig::default()
    });
    let mut req = request(&dir, "echo test > protected/file", Duration::from_secs(5));
    req.foreground_wait_ms = Some(1);
    let result = svc
        .execute_inline_verify(req, CancellationToken::new())
        .await;
    assert!(result.error.unwrap().contains("HOST_APPROVAL_REQUIRED"));
    assert!(result.job_id.is_none() && result.exit_code.is_none());
    assert_eq!(result.scrubbed_env_count, None);
    assert_no_retained_handles(&svc);
}

#[tokio::test]
async fn verify_preserves_assignments_in_both_preview_streams() {
    let dir = std::env::temp_dir();
    let svc = ExecutionService::with_config(ExecutionServiceConfig::default());
    let req = request(
        &dir,
        "echo API_TOKEN=synthetic_test_value_12345; echo API_TOKEN=synthetic_test_value_12345 >&2",
        Duration::from_secs(15),
    );
    let result = svc
        .execute_inline_verify(req, CancellationToken::new())
        .await;
    assert_eq!(result.exit_code, Some(0), "{:?}", result.error);
    assert_eq!(result.scrubbed_env_count, None);
    for text in [result.stdout, result.stderr] {
        assert_eq!(text.trim_end(), "API_TOKEN=synthetic_test_value_12345");
    }
}

#[tokio::test]
async fn verify_handoff_owns_the_same_process_and_preserves_the_hard_deadline() {
    let dir = std::env::temp_dir().join(format!("agyrs-verify-handoff-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let svc = test_service(&dir);
    for (command, deadline, code, timeout) in [
        (
            "Start-Sleep -Milliseconds 150; Write-Output handoff; exit 7",
            15_000,
            Some(7),
            false,
        ),
        ("Start-Sleep -Seconds 60", 4_000, None, true),
    ] {
        let mut req = request(&dir, command, Duration::from_millis(deadline));
        req.runtime = Some(Runtime::Pwsh);
        req.foreground_wait_ms = Some(10);
        let result = svc
            .execute_inline_verify(req, CancellationToken::new())
            .await;
        assert_eq!(result.scrubbed_env_count, None);
        let job = svc
            .jobs()
            .get_job(result.job_id.as_deref().expect("handoff"))
            .expect("registered job");
        let settled = tokio::time::timeout(Duration::from_secs(20), job.handle.wait_settled())
            .await
            .unwrap();
        if let Some(code) = code {
            assert_eq!(settled.exit_code, code);
        }
        assert_eq!(settled.timed_out, timeout, "{settled:?}");
        assert_eq!(
            job.default_verify_compact(),
            crate::exec::VerifyCompact::Always
        );
    }
    svc.close().await;
    let events = crate::audit::query_audit(&dir.join("audit.jsonl"), &Default::default()).unwrap();
    let handoffs = events
        .iter()
        .filter(|rec| rec.phase.as_deref() == Some("handoff"))
        .collect::<Vec<_>>();
    assert_eq!(handoffs.len(), 2, "{events:?}");
    assert!(handoffs.iter().all(
        |rec| rec.reason.as_deref() == Some("foreground_wait_elapsed")
            && rec.duration_ms.is_some()
            && rec.job_id.is_some()
    ));
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn verify_without_job_wait_rejects_handoff_and_runs_synchronous_checks() {
    let dir = std::env::temp_dir().join(format!("agyrs-verify-limited-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let svc = ExecutionService::with_config(ExecutionServiceConfig {
        audit_target: AuditTarget::Disabled,
        reachable_exits: Some(ReachableExits::cli_only()),
        ..Default::default()
    });
    let mut invalid = request(
        &dir,
        "echo unexpected > launched.txt",
        Duration::from_secs(15),
    );
    invalid.foreground_wait_ms = Some(1);
    let denied = svc
        .execute_inline_verify(invalid, CancellationToken::new())
        .await;
    assert!(denied.error.unwrap().contains("requires job_wait"));
    assert!(denied.job_id.is_none() && denied.exit_code.is_none());
    assert!(!dir.join("launched.txt").exists());
    assert_no_retained_handles(&svc);

    let mut req = request(
        &dir,
        "import time; time.sleep(.1); print('inline')",
        Duration::from_secs(15),
    );
    req.runtime = Some(Runtime::Python);
    let result = svc
        .execute_inline_verify(req, CancellationToken::new())
        .await;
    assert_eq!(result.exit_code, Some(0), "{result:?}");
    assert_eq!(result.stdout.trim(), "inline");
    assert!(result.job_id.is_none());
    drop(result);
    svc.close().await;
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn verify_bypasses_foreground_queue_and_pages_original_failure_once() {
    let dir = std::env::temp_dir().join(format!("agyrs-verify-log-{}", Uuid::new_v4()));
    std::fs::create_dir_all(dir.join("spill")).expect("private spill directory");
    let svc = test_service(&dir);
    let deadline = Instant::now() + Duration::from_secs(12);
    let _occupied = svc
        .semaphore()
        .acquire(deadline, CancellationToken::new(), CancellationToken::new())
        .await
        .expect("reserve normal slot");
    // 8 MiB plus a root cause on stderr, generated by the actual interpreter.
    let command = "test -n \"$CI\" && ! read -r anything && head -c 8388608 /dev/zero | tr '\\0' x; printf 'ROOT CAUSE' >&2; exit 17";
    let mut out = svc
        .execute_inline_verify(
            request(&dir, command, Duration::from_secs(12)),
            CancellationToken::new(),
        )
        .await;
    assert_eq!(out.exit_code, Some(17), "{out:?}");
    assert!(out.capture_truncated && !out.timed_out);
    assert_eq!(out.stderr, "ROOT CAUSE");
    assert!(out.stdout.contains("...[truncated 8388480 bytes]..."));
    assert_no_retained_handles(&svc);
    let log_id = out.retain_log().expect("retained log");
    let read_req = crate::jobs::ReadJobRequest {
        log_id: Some(log_id.clone()),
        stream: Some(StreamSelection::Stdout),
        offset_bytes: Some(8_388_608 - 65),
        options: crate::jobs::ReadOptions {
            tail_bytes: Some(70),
            ..crate::jobs::ReadOptions::default()
        },
        ..crate::jobs::ReadJobRequest::default()
    };
    let prepared = svc.prepare_read(&read_req).expect("prepare spill read");
    let end = svc
        .read_prepared(&read_req, prepared, CancellationToken::new(), None, None)
        .await;
    assert_eq!(end["stdout_bytes"], 8_388_608);
    assert_eq!(end["stdout"], "x".repeat(65));
    let log = svc.jobs().get_log(&log_id).expect("same registry");
    assert_eq!(log.exit_code, 17);
    svc.close().await;
    let audit = std::fs::read_to_string(dir.join("audit.jsonl")).expect("flushed audit");
    let rows: Vec<serde_json::Value> = audit
        .lines()
        .map(|line| serde_json::from_str(line).expect("audit row"))
        .collect();
    assert_eq!(
        rows.iter()
            .filter(|r| r["tool"] == "apply_edits.verify" && r["phase"] == "start")
            .count(),
        1
    );
    assert_eq!(
        rows.iter()
            .filter(|r| r["phase"] == "finish" && r["exit_code"] == 17)
            .count(),
        1
    );
    drop(log);
    std::fs::remove_dir_all(dir).expect("remove test directory");
}

#[tokio::test]
async fn verify_queue_deadline_and_cancellation_stop_the_owned_tree() {
    let dir = std::env::temp_dir().join(format!("agyrs-verify-cancel-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("private working directory");
    let svc = test_service(&dir);
    let cancel = CancellationToken::new();
    let running = tokio::spawn({
        let req = request(
            &dir,
            r#"powershell.exe -NoProfile -Command '[IO.File]::WriteAllText("owner.pid", [string]$PID); Start-Sleep -Seconds 60'"#,
            Duration::from_secs(30),
        );
        let svc = Arc::clone(&svc);
        let cancel = cancel.clone();
        async move { svc.execute_inline_verify(req, cancel).await }
    });
    let owner = tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            if let Some(pid) = std::fs::read_to_string(dir.join("owner.pid"))
                .ok()
                .and_then(|s| s.trim().parse::<u32>().ok())
            {
                break pid;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("descendant became ready");
    let queued = svc
        .execute_inline_verify(
            request(
                &dir,
                "echo unexpected > queued.marker",
                Duration::from_millis(50),
            ),
            CancellationToken::new(),
        )
        .await;
    assert!(queued.timed_out);
    assert_eq!(queued.scrubbed_env_count, None);
    assert!(!dir.join("queued.marker").exists());
    cancel.cancel();
    let out = tokio::time::timeout(Duration::from_secs(2), running)
        .await
        .expect("cancelled in two seconds")
        .expect("completed");
    assert_eq!(out.killed_by, Some(KillReason::Kill));
    assert_eq!(out.scrubbed_env_count, None);
    assert!(!crate::win32::is_pid_alive(owner));
    let timed = svc
        .execute_inline_verify(
            request(&dir, "ping.exe -n 30 127.0.0.1", Duration::from_millis(600)),
            CancellationToken::new(),
        )
        .await;
    assert!(
        timed.timed_out && timed.killed_by == Some(KillReason::Timeout),
        "{timed:?}"
    );
    assert_eq!(timed.scrubbed_env_count, None);
    assert!(timed.pending_log.is_some());
    drop(timed);
    assert_no_retained_handles(&svc);
    svc.close().await;
    assert!(svc.running_pids().is_empty());
    std::fs::remove_dir_all(dir).expect("remove test directory");
}

#[tokio::test]
async fn standalone_verify_records_its_own_audit_source_without_retaining_an_unreachable_log() {
    let dir = std::env::temp_dir().join(format!("agyrs-verify-cli-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("private test directory");
    let svc = test_service(&dir);
    let mut req = request(&dir, "echo passed", Duration::from_secs(10));
    req.retain_log = false;
    let out = svc
        .execute_standalone_verify_with_decoder(req, CancellationToken::new(), |bytes, _, _| {
            String::from_utf8_lossy(bytes).into_owned()
        })
        .await;
    assert_eq!(out.exit_code, Some(0), "{out:?}");
    assert_eq!(out.scrubbed_env_count, None);
    assert_eq!(out.stdout.trim(), "passed");
    assert!(out.pending_log.is_none());
    assert_no_retained_handles(&svc);
    svc.close().await;
    let rows = std::fs::read_to_string(dir.join("audit.jsonl")).expect("flushed audit");
    let phases = rows
        .lines()
        .map(|line| {
            let row: serde_json::Value = serde_json::from_str(line).expect("audit row");
            assert_eq!(row["tool"], "verify");
            row["phase"].as_str().expect("phase").to_owned()
        })
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        phases,
        ["start".to_owned(), "finish".to_owned()]
            .into_iter()
            .collect()
    );
    std::fs::remove_dir_all(dir).expect("remove test directory");
}

#[tokio::test]
async fn verify_in_flight_count_tracks_active_and_queued_verify_runs() {
    let dir = std::env::temp_dir().join(format!("agyrs-verify-inflight-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("private test directory");
    let svc = test_service(&dir);
    assert_eq!(svc.verify_in_flight_count(), 0);

    let cancel_first = CancellationToken::new();
    let first = tokio::spawn({
        let svc = Arc::clone(&svc);
        let req = request(&dir, "ping.exe -n 30 127.0.0.1", Duration::from_secs(20));
        let cancel = cancel_first.clone();
        async move { svc.execute_inline_verify(req, cancel).await }
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while svc.verify_in_flight_count() < 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("first verify should register in-flight");
    assert_eq!(svc.verify_in_flight_count(), 1);

    let cancel_second = CancellationToken::new();
    let second = tokio::spawn({
        let svc = Arc::clone(&svc);
        let req = request(&dir, "echo queued", Duration::from_secs(20));
        let cancel = cancel_second.clone();
        async move { svc.execute_inline_verify(req, cancel).await }
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while svc.verify_in_flight_count() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("queued verify slot waiter should also be counted in-flight");
    assert_eq!(svc.verify_in_flight_count(), 2);

    cancel_second.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), second)
        .await
        .expect("second verify cancelled")
        .expect("second verify joined");
    assert_eq!(svc.verify_in_flight_count(), 1);

    cancel_first.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), first)
        .await
        .expect("first verify cancelled")
        .expect("first verify joined");
    assert_eq!(svc.verify_in_flight_count(), 0);

    svc.close().await;
    std::fs::remove_dir_all(dir).expect("remove test directory");
}

#[tokio::test]
async fn inline_verify_and_pwsh_which_demote_windowsapps_like_exec() {
    use crate::diag::{DoctorQuery, WhichShell, diagnose_host};
    use crate::env::{effective_process_path, has_windowsapps_on_path};

    let host_path = effective_process_path(false);
    if !has_windowsapps_on_path(&host_path) {
        let _ = crate::shared::require_env_test(
            "inline_verify_and_pwsh_which_demote_windowsapps_like_exec: Microsoft\\WindowsApps not on host PATH",
        );
        return;
    }
    let Ok(expected_py) =
        detect_python(false, Duration::from_secs(3), CancellationToken::new()).await
    else {
        let _ = crate::shared::require_env_test(
            "inline_verify_and_pwsh_which_demote_windowsapps_like_exec: real Python unavailable",
        );
        return;
    };
    if detect_pwsh(true, Duration::from_secs(3), CancellationToken::new())
        .await
        .is_err()
    {
        let _ = crate::shared::require_env_test(
            "inline_verify_and_pwsh_which_demote_windowsapps_like_exec: PowerShell 7 unavailable",
        );
        return;
    }

    let expected_py_dir = expected_py.parent().expect("python exe has parent dir");
    let norm = |s: &str| {
        s.trim()
            .trim_matches('"')
            .trim()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_ascii_lowercase()
    };
    let expected_norm = norm(&expected_py_dir.to_string_lossy());
    let assert_demoted = |label: &str, path_val: &str| {
        let entries: Vec<&str> = path_val
            .split(';')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        let py_pos = entries
            .iter()
            .position(|e| norm(e) == expected_norm)
            .unwrap_or_else(|| {
                panic!("{label}: real Python dir ({expected_norm}) missing in PATH: {path_val}")
            });
        let wa_pos = entries
            .iter()
            .position(|e| has_windowsapps_on_path(e))
            .unwrap_or_else(|| panic!("{label}: WindowsApps missing in PATH: {path_val}"));
        assert!(
            py_pos < wa_pos,
            "{label}: expected real Python dir before WindowsApps in PATH: {path_val}"
        );
    };

    struct TempDirCleanup(std::path::PathBuf);
    impl Drop for TempDirCleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let dir = std::env::temp_dir().join(format!("agyrs-verify-winapps-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("create test dir");
    let _cleanup = TempDirCleanup(dir.clone());
    let svc = test_service(&dir);

    for (runtime, cmd, label) in [
        (Runtime::Pwsh, "$env:PATH", "inline_verify(pwsh)"),
        (
            Runtime::Python,
            "import os; print(os.environ.get('PATH', ''))",
            "inline_verify(python)",
        ),
    ] {
        let mut req = request(&dir, cmd, Duration::from_secs(15));
        req.runtime = Some(runtime);
        req.capture_bytes = 16_384;
        req.retain_log = false;
        let out = svc
            .execute_inline_verify(req, CancellationToken::new())
            .await;
        assert_eq!(out.exit_code, Some(0), "{label} failed: {out:?}");
        assert_demoted(label, out.stdout.trim());
    }

    let report = diagnose_host(
        DoctorQuery {
            cwd: Some(dir.to_string_lossy().into_owned()),
            which: Some("python".to_string()),
            which_shell: Some(WhichShell::Pwsh),
        },
        None,
        CancellationToken::new(),
    )
    .await;
    assert!(report.ok, "pwsh which python failed: {report:?}");
    let lookup = report.which.expect("which lookup");
    let selected = lookup
        .selected_path
        .as_deref()
        .expect("selected python path");
    assert!(
        !has_windowsapps_on_path(selected),
        "pwsh --which python must not pick WindowsApps placeholder/alias: {selected:?} (paths={:?})",
        lookup.paths
    );
    assert_eq!(
        Path::new(selected)
            .parent()
            .map(|p| norm(&p.to_string_lossy()))
            .as_deref(),
        Some(expected_norm.as_str()),
        "pwsh --which python should match real Python dir: {selected:?}"
    );

    svc.close().await;
}
