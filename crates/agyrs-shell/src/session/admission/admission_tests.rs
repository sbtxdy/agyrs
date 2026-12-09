use super::*;
use crate::shared::win_path::is_msys_drive_path;
use uuid::Uuid;

fn sample_req(command: &str, cwd: Option<&str>) -> AdmissionRequest {
    AdmissionRequest {
        command: command.to_string(),
        runtime: Runtime::Bash,
        cwd: cwd.map(str::to_string),
        timeout_ms: None,
        run_in_background: false,
        reachable_exits: ReachableExits::all_mcp(),
        audit_id: "audit-test-1".to_string(),
        batch_deadline: None,
        session_id: None,
        no_roots: false,
    }
}

#[tokio::test]
async fn enforces_cwd_required_for_omitted_and_relative_paths() {
    let ws = StaticWorkspaceProvider::with_default(WorkspaceDefault {
        path: std::env::temp_dir(),
        fallback_reason: None,
        configured: false,
        cwd_required: true,
        warn_fallback: false,
        freshly_verified: false,
    });

    let omitted = admit_execution(
        &sample_req("echo ok", None),
        &ws,
        &AuditTarget::Disabled,
        CancellationToken::new(),
        CancellationToken::new(),
    )
    .await;
    match omitted {
        AdmissionOutcome::Rejected(v) => {
            assert_eq!(v["error_code"], "CWD_REQUIRED");
            assert!(
                v["stderr"]
                    .as_str()
                    .unwrap()
                    .contains("AGYRS_SHELL_REQUIRE_CWD")
            );
        }
        AdmissionOutcome::Admitted(_) => panic!("expected CWD_REQUIRED"),
    }

    let relative = admit_execution(
        &sample_req("echo ok", Some("sub/dir")),
        &ws,
        &AuditTarget::Disabled,
        CancellationToken::new(),
        CancellationToken::new(),
    )
    .await;
    match relative {
        AdmissionOutcome::Rejected(v) => {
            assert_eq!(v["error_code"], "CWD_REQUIRED");
            assert!(v["stderr"].as_str().unwrap().contains("sub/dir"));
        }
        AdmissionOutcome::Admitted(_) => panic!("expected CWD_REQUIRED for relative path"),
    }
}

#[tokio::test]
async fn handles_preflight_cancel_and_session_closed_immediately() {
    let ws = StaticWorkspaceProvider::new(std::env::temp_dir());

    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let out_cancel = admit_execution(
        &sample_req("echo ok", None),
        &ws,
        &AuditTarget::Disabled,
        cancelled,
        CancellationToken::new(),
    )
    .await;
    match out_cancel {
        AdmissionOutcome::Rejected(v) => assert_eq!(v["error_code"], "EXEC_CANCELLED"),
        AdmissionOutcome::Admitted(_) => panic!("expected EXEC_CANCELLED"),
    }

    let closed = CancellationToken::new();
    closed.cancel();
    let req = sample_req("echo ok", None);
    let out_close = admit_execution(
        &req,
        &ws,
        &AuditTarget::Disabled,
        CancellationToken::new(),
        closed,
    )
    .await;
    match out_close {
        AdmissionOutcome::Rejected(v) => {
            assert_eq!(v["error_code"], "SERVER_CLOSED");
        }
        AdmissionOutcome::Admitted(_) => panic!("expected SERVER_CLOSED"),
    }
}

#[tokio::test]
async fn background_admission_rejects_missing_cwd_and_writes_audit() {
    let audit_path =
        std::env::temp_dir().join(format!("gitbash-admit-audit-{}.jsonl", Uuid::new_v4()));
    let missing = std::env::temp_dir().join(format!("gitbash-no-such-dir-{}", Uuid::new_v4()));
    let ws = StaticWorkspaceProvider::new(std::env::temp_dir());

    let mut req = sample_req("echo hi", Some(&missing.to_string_lossy()));
    req.run_in_background = true;

    let out = admit_execution(
        &req,
        &ws,
        &AuditTarget::Path(audit_path.clone()),
        CancellationToken::new(),
        CancellationToken::new(),
    )
    .await;
    match out {
        AdmissionOutcome::Rejected(v) => {
            // On machines with Git Bash this hits INVALID_CWD; without Git Bash it hits BASH_NOT_FOUND.
            let code = v["error_code"].as_str().unwrap();
            assert!(
                code == "INVALID_CWD" || code == "BASH_NOT_FOUND",
                "unexpected error_code: {code}"
            );
        }
        AdmissionOutcome::Admitted(_) => panic!("missing background cwd must be rejected"),
    }
    flush_session_audits().await;
    let content = std::fs::read_to_string(&audit_path).unwrap_or_default();
    assert!(content.contains("audit-test-1"));
    let _ = std::fs::remove_file(&audit_path);
}

#[test]
fn msys_drive_path_check_handles_non_ascii_utf8_boundaries() {
    assert!(is_msys_drive_path("/d/项目名"));
    assert!(is_msys_drive_path("/c/中文目录/测试"));
    assert!(is_msys_drive_path("/cygdrive/d/项目名"));
    assert!(is_msys_drive_path("/CYGDRIVE/d/项目名"));
    assert!(!is_msys_drive_path("/a中文路径"));
    assert!(!is_msys_drive_path("/测试路径/子目录"));
}

#[tokio::test]
async fn cwd_verified_propagates_only_for_freshly_verified_local_omitted_cwd() {
    let temp_dir = std::env::temp_dir();
    let temp_str = temp_dir.to_string_lossy().into_owned();
    let verified_ws = StaticWorkspaceProvider::with_default(WorkspaceDefault {
        path: temp_dir.clone(),
        fallback_reason: None,
        configured: false,
        cwd_required: false,
        warn_fallback: false,
        freshly_verified: true,
    });
    let unverified_ws = StaticWorkspaceProvider::new(temp_dir);
    let network_ws = StaticWorkspaceProvider::with_default(WorkspaceDefault {
        path: PathBuf::from(r"\\server\share\repo"),
        fallback_reason: None,
        configured: false,
        cwd_required: false,
        warn_fallback: false,
        freshly_verified: true,
    });

    let first = admit_execution(
        &sample_req("echo ok", None),
        &verified_ws,
        &AuditTarget::Disabled,
        CancellationToken::new(),
        CancellationToken::new(),
    )
    .await;
    let omitted_launch = match first {
        AdmissionOutcome::Admitted(launch) => launch,
        AdmissionOutcome::Rejected(v) if v["error_code"] == "BASH_NOT_FOUND" => {
            let _ = crate::shared::require_env_test(
                "admission_tests: Git Bash unavailable (BASH_NOT_FOUND)",
            );
            return;
        }
        AdmissionOutcome::Rejected(v) => panic!("unexpected rejection: {v}"),
    };
    assert!(omitted_launch.cwd_verified);

    let cases: [(&str, Option<&str>, &StaticWorkspaceProvider, bool, bool); 6] = [
        ("blank cwd", Some("   "), &verified_ws, false, true),
        ("relative cwd", Some("sub"), &verified_ws, false, false),
        (
            "explicit absolute cwd",
            Some(temp_str.as_str()),
            &verified_ws,
            false,
            false,
        ),
        ("unverified provider", None, &unverified_ws, false, false),
        ("network workspace root", None, &network_ws, false, false),
        (
            "background check verifies cwd",
            None,
            &unverified_ws,
            true,
            true,
        ),
    ];

    for (label, cwd, provider, bg, expected_verified) in cases {
        let mut req = sample_req("echo ok", cwd);
        req.run_in_background = bg;
        let out = admit_execution(
            &req,
            provider,
            &AuditTarget::Disabled,
            CancellationToken::new(),
            CancellationToken::new(),
        )
        .await;
        match out {
            AdmissionOutcome::Admitted(launch) => {
                assert_eq!(launch.cwd_verified, expected_verified, "case: {label}");
            }
            AdmissionOutcome::Rejected(v) => panic!("unexpected rejection for {label}: {v}"),
        }
    }
}

#[tokio::test]
async fn wsl_session_guard_marks_unhealthy_on_timeout_and_deducts_admission_budget() {
    use crate::env::{CachedWslDistroInfo, WslError, detect_python, system_tool};
    use crate::exec::{
        drain_session_daemons_sync, is_session_guard_registered_for_test,
        spawn_mock_session_guard_for_test,
    };
    use crate::win32::is_pid_alive;
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    async fn resolve_script_runner(
        py_script: &str,
        ps_script: &str,
    ) -> Option<(PathBuf, Vec<String>)> {
        if let Ok(py) = detect_python(false, Duration::from_secs(5), CancellationToken::new()).await
        {
            return Some((
                py,
                vec!["-u".to_string(), "-c".to_string(), py_script.to_string()],
            ));
        }
        let ps = system_tool(&[r"WindowsPowerShell\v1.0\powershell.exe"]);
        if ps.is_file() {
            return Some((
                ps,
                vec![
                    "-NoProfile".to_string(),
                    "-NonInteractive".to_string(),
                    "-Command".to_string(),
                    ps_script.to_string(),
                ],
            ));
        }
        let _ = crate::shared::require_env_test(
            "wsl_session_guard_marks_unhealthy_on_timeout_and_deducts_admission_budget: Python and PowerShell unavailable",
        );
        None
    }

    // 1. Hung session guard RPC times out, flips `unhealthy` (`!is_alive()`), evicts & kills guard,
    //    and exhausts remaining budget without spawning a fresh cold fallback probe.
    let Some((exe_hang, args_hang)) = resolve_script_runner(
        "import sys, time; sys.stdout.write('ready\\n'); sys.stdout.flush(); time.sleep(30)",
        "[Console]::Out.Write(\"ready`n\"); [Console]::Out.Flush(); Start-Sleep -Seconds 30",
    )
    .await
    else {
        return;
    };

    let sid_hang = 920_000_001;
    let distro = "MockAdmissionTimeoutDistro";
    let guard_hang = spawn_mock_session_guard_for_test(sid_hang, distro, exe_hang, args_hang);
    assert!(
        guard_hang.wait_ready_blocking(Duration::from_secs(10)),
        "hung mock guard must become ready"
    );
    assert!(guard_hang.is_alive());
    assert!(is_session_guard_registered_for_test(sid_hang, distro));

    let cached = CachedWslDistroInfo {
        executable: PathBuf::from(r"C:\__agyrs_shell_nonexistent_wsl__.exe"),
        distro: distro.to_string(),
        home: Some("/home/tester".to_string()),
        mount_root: Some("/mnt/".to_string()),
        drives: BTreeMap::from([("c".to_string(), "/mnt/c".to_string())]),
    };

    let fallback_invoked = Arc::new(AtomicBool::new(false));
    let fallback_flag = Arc::clone(&fallback_invoked);
    let err = probe_wsl_with_guard_then_fallback(
        Some(sid_hang),
        Some(cached.clone()),
        r"C:\Work",
        Duration::from_millis(120),
        CancellationToken::new(),
        move |_rem, _tok| async move {
            fallback_flag.store(true, Ordering::Release);
            Err(WslError::new(
                ErrorCode::WslDetectionTimeout,
                "unexpected cold fallback",
            ))
        },
    )
    .await
    .unwrap_err();

    assert_eq!(err.error_code, ErrorCode::WslDetectionTimeout);
    assert!(
        !fallback_invoked.load(Ordering::Acquire),
        "exhausted guard budget must not grant a second full fallback budget"
    );
    assert!(
        !guard_hang.is_alive(),
        "timed-out session guard must immediately report unhealthy"
    );
    assert!(
        !is_session_guard_registered_for_test(sid_hang, distro),
        "unhealthy session guard must be evicted from registry"
    );

    let pid_deadline = Instant::now() + Duration::from_secs(2);
    while is_pid_alive(guard_hang.pid) && Instant::now() < pid_deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        !is_pid_alive(guard_hang.pid),
        "timed-out session guard process must be terminated"
    );
    let _ = guard_hang.monitor.join();
    drain_session_daemons_sync(sid_hang);

    // 2. Partial elapsed time in failing session guard is deducted from cold fallback budget.
    let Some((exe_slow, args_slow)) = resolve_script_runner(
        "import sys, time; sys.stdout.write('ready\\n'); sys.stdout.flush(); sys.stdin.readline(); time.sleep(0.14); sys.exit(9)",
        "[Console]::Out.Write(\"ready`n\"); [Console]::Out.Flush(); $null = [Console]::In.ReadLine(); Start-Sleep -Milliseconds 140; exit 9",
    )
    .await
    else {
        return;
    };

    let sid_deduct = 920_000_002;
    let guard_slow = spawn_mock_session_guard_for_test(sid_deduct, distro, exe_slow, args_slow);
    assert!(
        guard_slow.wait_ready_blocking(Duration::from_secs(10)),
        "slow-crash mock guard must become ready"
    );

    let total_budget = Duration::from_millis(1_000);
    let observed_rem = Arc::new(parking_lot::Mutex::new(None::<Duration>));
    let observed_slot = Arc::clone(&observed_rem);
    let err2 = probe_wsl_with_guard_then_fallback(
        Some(sid_deduct),
        Some(cached),
        r"C:\Work",
        total_budget,
        CancellationToken::new(),
        move |rem, _tok| async move {
            *observed_slot.lock() = Some(rem);
            Err(WslError::new(
                ErrorCode::WslDetectionTimeout,
                "deducted fallback",
            ))
        },
    )
    .await
    .unwrap_err();
    assert_eq!(err2.error_code, ErrorCode::WslDetectionTimeout);
    let rem = observed_rem
        .lock()
        .expect("fallback probe should receive remaining budget");
    assert!(
        rem < Duration::from_millis(920) && rem > Duration::ZERO,
        "fallback must receive strictly deducted budget, got {rem:?} out of {total_budget:?}"
    );
    assert!(!guard_slow.is_alive());
    let _ = guard_slow.monitor.join();
    drain_session_daemons_sync(sid_deduct);
}

#[tokio::test]
async fn pwsh_admission_probes_real_python_and_demotes_windowsapps_on_path() {
    let host_path = effective_process_path(false);
    if !has_windowsapps_on_path(&host_path) {
        let _ = crate::shared::require_env_test(
            "admission_tests: Microsoft\\WindowsApps not present on host PATH",
        );
        return;
    }
    let Ok(expected_py) =
        detect_python(false, Duration::from_secs(2), CancellationToken::new()).await
    else {
        let _ = crate::shared::require_env_test(
            "admission_tests: real Python unavailable for Pwsh WindowsApps demotion test",
        );
        return;
    };
    let expected_py_dir = expected_py
        .parent()
        .map(Path::to_path_buf)
        .expect("python exe has parent dir");

    let ws = StaticWorkspaceProvider::new(std::env::temp_dir());
    let mut req = sample_req("python --version", None);
    req.runtime = Runtime::Pwsh;

    let out = admit_execution(
        &req,
        &ws,
        &AuditTarget::Disabled,
        CancellationToken::new(),
        CancellationToken::new(),
    )
    .await;
    let launch = match out {
        AdmissionOutcome::Admitted(launch) => launch,
        AdmissionOutcome::Rejected(v) if v["error_code"] == "PWSH_NOT_FOUND" => {
            let _ = crate::shared::require_env_test(
                "admission_tests: PowerShell 7 unavailable (PWSH_NOT_FOUND)",
            );
            return;
        }
        AdmissionOutcome::Rejected(v) => panic!("unexpected Pwsh admission rejection: {v}"),
    };

    assert_eq!(launch.known_python_dir.as_ref(), Some(&expected_py_dir));

    let path_val = launch
        .env
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("PATH"))
        .map(|(_, v)| v.as_str())
        .expect("launch.env must contain PATH");
    let norm = |s: &str| {
        s.trim()
            .trim_matches('"')
            .trim()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_ascii_lowercase()
    };
    let expected_norm = norm(&expected_py_dir.to_string_lossy());
    let entries: Vec<&str> = path_val
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let py_pos = entries
        .iter()
        .position(|e| norm(e) == expected_norm)
        .expect("real Python directory must appear in launch.env PATH");
    let wa_pos = entries
        .iter()
        .position(|e| has_windowsapps_on_path(e))
        .expect("WindowsApps directory must appear in launch.env PATH");
    assert!(
        py_pos < wa_pos,
        "expected real Python dir ({}) before WindowsApps ({}) in PATH: {path_val}",
        expected_py_dir.display(),
        entries[wa_pos]
    );
}
