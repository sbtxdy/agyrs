use super::*;
use crate::shared::win_path::is_msys_drive_path;
use uuid::Uuid;

fn sample_req(command: &str, cwd: Option<&str>) -> AdmissionRequest {
    AdmissionRequest {
        command: command.to_string(),
        native_args: None,
        runtime: Runtime::Bash,
        cwd: cwd.map(str::to_string),
        timeout_ms: None,
        run_in_background: false,
        audit_id: "audit-test-1".to_string(),
        batch_deadline: None,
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

    for (bad, expected_abs) in [("D:subdir", r"D:\subdir"), (r"c:foo\bar", r"C:\foo\bar")] {
        let out = admit_execution(
            &sample_req("echo ok", Some(bad)),
            &ws,
            &AuditTarget::Disabled,
            CancellationToken::new(),
            CancellationToken::new(),
        )
        .await;
        match out {
            AdmissionOutcome::Rejected(v) => {
                assert_eq!(v["error_code"], "INVALID_CWD", "input={bad:?} out={v}");
                assert!(v["stderr"].as_str().unwrap().contains("drive-relative"));
                assert!(v["hint"].as_str().unwrap().contains(expected_abs));
            }
            AdmissionOutcome::Admitted(_) => panic!("expected INVALID_CWD for {bad:?}"),
        }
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
        std::env::temp_dir().join(format!("agyrs-admit-audit-{}.jsonl", Uuid::new_v4()));
    let missing = std::env::temp_dir().join(format!("agyrs-no-such-dir-{}", Uuid::new_v4()));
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

#[tokio::test]
async fn admit_execution_with_policy_blocks_high_risk_and_allows_quoted_echo() {
    let base = std::env::temp_dir().join(format!("agyrs-admit-pol-{}", uuid::Uuid::new_v4()));
    let ro = base.join("ro");
    std::fs::create_dir_all(&ro).expect("mkdir ro");
    let ws = StaticWorkspaceProvider::new(base.clone());

    for cmd in [
        "git clean -fd",
        "echo evil > ro/secret.txt",
        "pwsh -ExecutionPolicy Bypass -Command 'git push origin main'",
        "pwsh -EncodedCommand not-valid-base64!!!",
    ] {
        let req = sample_req(cmd, None);
        let out = super::admit_execution_with_policy(
            &req,
            &ws,
            &AuditTarget::Disabled,
            std::slice::from_ref(&ro),
            CancellationToken::new(),
            CancellationToken::new(),
        )
        .await;
        match out {
            AdmissionOutcome::Rejected(val) => {
                assert_eq!(val["error_code"], "HOST_APPROVAL_REQUIRED", "{val}");
                let hint = val["hint"].as_str().unwrap_or("");
                assert!(hint.contains("Blocked high-risk command"), "{hint}");
                assert!(hint.contains("run_command"), "{hint}");
            }
            AdmissionOutcome::Admitted(_) => panic!("expected HOST_APPROVAL_REQUIRED for {cmd}"),
        }
    }

    let safe = sample_req("echo \"git push\"", None);
    let safe_out = super::admit_execution_with_policy(
        &safe,
        &ws,
        &AuditTarget::Disabled,
        std::slice::from_ref(&ro),
        CancellationToken::new(),
        CancellationToken::new(),
    )
    .await;
    if let AdmissionOutcome::Rejected(val) = safe_out {
        assert_ne!(val["error_code"], "HOST_APPROVAL_REQUIRED", "{val}");
    }

    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
async fn ambiguous_reason_overrides_omitted_cwd_stderr_without_changing_other_cases() {
    let reason = "Multiple workspaces are active on this shared MCP server (D:\\a, D:\\b); pass an explicit absolute 'cwd'.";
    let ws = StaticWorkspaceProvider::with_default(WorkspaceDefault {
        path: std::env::temp_dir(),
        fallback_reason: Some(reason.to_string()),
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
            assert_eq!(v["stderr"], reason);
        }
        AdmissionOutcome::Admitted(_) => panic!("expected CWD_REQUIRED"),
    }

    let relative = admit_execution(
        &sample_req("echo ok", Some("rel/sub")),
        &ws,
        &AuditTarget::Disabled,
        CancellationToken::new(),
        CancellationToken::new(),
    )
    .await;
    match relative {
        AdmissionOutcome::Rejected(v) => {
            assert_eq!(v["error_code"], "CWD_REQUIRED");
            assert_eq!(
                v["stderr"],
                "The supplied cwd requires a workspace base: rel/sub"
            );
        }
        AdmissionOutcome::Admitted(_) => panic!("expected CWD_REQUIRED"),
    }

    let ws_require_cwd = StaticWorkspaceProvider::with_default(WorkspaceDefault {
        path: std::env::temp_dir(),
        fallback_reason: Some("The client supplied no workspace roots.".to_string()),
        configured: false,
        cwd_required: true,
        warn_fallback: false,
        freshly_verified: false,
    });
    let req_cwd_out = admit_execution(
        &sample_req("echo ok", None),
        &ws_require_cwd,
        &AuditTarget::Disabled,
        CancellationToken::new(),
        CancellationToken::new(),
    )
    .await;
    match req_cwd_out {
        AdmissionOutcome::Rejected(v) => {
            assert_eq!(v["error_code"], "CWD_REQUIRED");
            assert_eq!(
                v["stderr"],
                "No client workspace root is available and AGYRS_SHELL_REQUIRE_CWD=1 requires an explicit cwd."
            );
        }
        AdmissionOutcome::Admitted(_) => panic!("expected CWD_REQUIRED"),
    }
}
