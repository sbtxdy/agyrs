use super::*;
use serde_json::json;

#[test]
fn doctor_tools_matches_canonical_order() {
    assert_eq!(
        DOCTOR_TOOLS,
        [
            "git",
            "node",
            "npm",
            "pwsh.exe",
            "powershell.exe",
            "python",
            "python3",
            "find",
            "sort",
            "rg",
            "fd",
            "jq",
            "make",
            "curl",
            "ssh",
        ]
    );
}

#[test]
fn compacts_healthy_doctor_and_preserves_anomalies_and_failures() {
    let healthy = json!({
        "ok": true,
        "probe_exit_code": 0,
        "server": { "pid": 100, "started_at": "2026-01-01T00:00:00.000Z", "entry": "agyrs.exe", "package_version": "0.1.0" },
        "windows": { "job_object": { "ok": true }, "long_paths_enabled": true },
        "candidates": [
            { "label": "C:\\Program Files\\Git\\usr\\bin\\bash.exe", "resolved": "C:\\Program Files\\Git\\usr\\bin\\bash.exe", "incomplete": false },
            { "label": "C:\\msys64\\usr\\bin\\bash.exe", "resolved": null, "incomplete": false }
        ],
        "incomplete": false,
        "cwd": "D:\\repo",
        "bash_version": "5.2.37",
        "legacy_fallback_encoding": "gb18030",
        "home_encoding": { "shell_home": "/c/Users/dev", "windows_path": "C:/Users/dev", "directory_exists": true, "matches_userprofile": true },
        "scrubbed_credentials": [],
        "native_tools": { "git": "C:/Program Files/Git/cmd/git.exe" },
        "available_tools": ["git", "node"],
        "warnings": [],
        "audit_directory": { "path": "C:\\audit", "writable": true },
        "search_path": { "host": "C:\\Windows", "bash": "/usr/bin" }
    });

    let compacted = compact_doctor_value(healthy);
    let obj = compacted.as_object().unwrap();
    assert_eq!(obj["ok"], json!(true));
    assert_eq!(obj["available_tools"], json!(["git", "node"]));
    assert_eq!(obj["legacy_fallback_encoding"], json!("gb18030"));
    assert!(obj.contains_key("server"));
    assert!(obj.contains_key("warnings"));
    assert!(!obj.contains_key("search_path"));
    assert!(!obj.contains_key("native_tools"));
    assert!(!obj.contains_key("candidates"));
    assert!(!obj.contains_key("incomplete"));
    assert!(!obj.contains_key("probe_exit_code"));
    assert!(!obj.contains_key("scrubbed_credentials"));
    assert!(!obj.contains_key("audit_directory"));
    assert!(!obj.contains_key("home_encoding"));
    assert!(!obj.contains_key("windows"));

    // Anomalies & incomplete scan must be preserved.
    let anomalous = json!({
        "ok": true,
        "probe_exit_code": 0,
        "server": { "pid": 100 },
        "windows": { "job_object": { "ok": false, "error": "access denied" } },
        "candidates": [
            { "label": "hit", "resolved": "C:\\Git\\bash.exe", "incomplete": false },
            { "label": "miss", "resolved": null, "incomplete": false },
            { "label": "slow", "resolved": null, "incomplete": true }
        ],
        "incomplete": true,
        "legacy_fallback_encoding": "utf-8",
        "home_encoding": { "directory_exists": false, "matches_userprofile": false },
        "scrubbed_credentials": ["OPENAI_API_KEY"],
        "native_tools": { "git": "git" },
        "available_tools": ["git"],
        "warnings": ["something"],
        "audit_directory": { "path": "C:\\audit", "writable": false, "error": "EACCES" },
        "search_path": { "host": "A", "bash": "B" }
    });
    let compacted_anom = compact_doctor_value(anomalous);
    let aobj = compacted_anom.as_object().unwrap();
    assert!(!aobj.contains_key("search_path"));
    assert!(!aobj.contains_key("native_tools"));
    assert_eq!(aobj["incomplete"], json!(true));
    assert_eq!(aobj["candidates"].as_array().unwrap().len(), 2);
    assert!(aobj.contains_key("windows"));
    assert!(aobj.contains_key("home_encoding"));
    assert!(aobj.contains_key("audit_directory"));
    assert_eq!(aobj["scrubbed_credentials"], json!(["OPENAI_API_KEY"]));

    // Disabled or unconfigured LongPathsEnabled must preserve `windows` in compact mode.
    for lp_val in [json!(false), json!(null)] {
        let long_path_anomalous = json!({
            "ok": true,
            "server": { "pid": 100 },
            "windows": { "job_object": { "ok": true }, "long_paths_enabled": lp_val },
            "available_tools": ["git"],
            "warnings": ["Windows LongPathsEnabled registry policy is not enabled"]
        });
        let lp_compacted = compact_doctor_value(long_path_anomalous);
        assert_eq!(lp_compacted["windows"]["long_paths_enabled"], lp_val);
    }

    // Failed reports keep full details intact.
    let failed = json!({
        "ok": false,
        "error_code": "BASH_PROBE_FAILED",
        "search_path": { "host": "A", "bash": null },
        "native_tools": {},
        "candidates": [{ "label": "x", "resolved": null, "incomplete": false }],
        "incomplete": false
    });
    assert_eq!(compact_doctor_value(failed.clone()), failed);
}

#[test]
fn formats_registry_path_warning_for_zero_small_and_overflow_lists() {
    assert_eq!(format_registry_path_warning(&[]), None);

    let one = format_registry_path_warning(&[r"C:\Program Files\LLVM\bin".to_string()])
        .expect("single missing entry should produce a warning");
    assert!(one.contains("1 Windows registry Path entry"));
    assert!(one.contains(r"C:\Program Files\LLVM\bin"));
    assert!(!one.contains("(+"));
    assert!(one.contains("child processes append them automatically"));
    assert!(one.contains("restarting the host client"));

    let three = format_registry_path_warning(&[
        r"C:\A".to_string(),
        r"C:\B".to_string(),
        r"C:\C".to_string(),
    ])
    .expect("three missing entries should produce a warning");
    assert!(three.contains("3 Windows registry Path entries"));
    assert!(three.contains(r"C:\A, C:\B, C:\C"));
    assert!(!three.contains("(+"));

    let five = format_registry_path_warning(&[
        r"C:\A".to_string(),
        r"C:\B".to_string(),
        r"C:\C".to_string(),
        r"C:\D".to_string(),
        r"C:\E".to_string(),
    ])
    .expect("five missing entries should produce a warning");
    assert!(five.contains("5 Windows registry Path entries"));
    assert!(five.contains(r"C:\A, C:\B, C:\C, ... (+2 more)"));
    assert!(!five.contains(r"C:\D"));
    assert!(!five.contains(r"C:\E"));
}

#[cfg(windows)]
#[tokio::test]
async fn diagnoses_real_host_bash_which_and_invalid_cwd() {
    let report = diagnose_host(
        DoctorQuery {
            cwd: None,
            which: Some("git".to_string()),
            which_shell: Some(WhichShell::Bash),
            one_shot: false,
        },
        None,
        CancellationToken::new(),
    )
    .await;
    assert!(report.ok, "expected healthy host doctor: {report:?}");
    assert!(report.bash_version.is_some());
    assert!(report.legacy_fallback_encoding.is_some());
    assert!(
        report
            .available_tools
            .as_ref()
            .is_some_and(|tools| tools.iter().any(|t| t == "git"))
    );
    let job_ok = report
        .windows
        .as_ref()
        .and_then(|w| w.job_object.as_ref())
        .is_some_and(|j| j.ok);
    assert!(job_ok, "expected Windows Job Object check to succeed");
    let which = report.which.as_ref().expect("expected which lookup");
    assert_eq!(which.kind.as_deref(), Some("file"));
    assert!(which.selected_path.is_some());

    let compacted = compact_doctor_value(serde_json::to_value(&report).unwrap());
    let obj = compacted.as_object().unwrap();
    assert!(!obj.contains_key("search_path"));
    assert!(!obj.contains_key("native_tools"));
    assert!(obj.contains_key("available_tools"));
    assert!(obj.contains_key("legacy_fallback_encoding"));
    assert!(obj.contains_key("server"));

    let missing_dir = std::env::temp_dir()
        .join(format!("gitbash-diag-no-such-dir-{}", uuid::Uuid::new_v4()))
        .to_string_lossy()
        .into_owned();
    let bad_cwd = diagnose_host(
        DoctorQuery {
            cwd: Some(missing_dir),
            which: None,
            which_shell: None,
            one_shot: false,
        },
        None,
        CancellationToken::new(),
    )
    .await;
    assert!(!bad_cwd.ok);
    assert_eq!(bad_cwd.error_code, Some(ErrorCode::InvalidCwd));
    assert!(bad_cwd.hint.is_some());
}

#[cfg(windows)]
#[tokio::test]
async fn diagnose_host_degrades_gracefully_without_git_bash() {
    let cwd_path = std::env::temp_dir();
    let cwd_display = cwd_path.to_string_lossy().into_owned();
    let cancel = CancellationToken::new();
    let mut warnings = Vec::new();

    let detect = BashDetectOutcome::NotFound {
        candidates: vec![BashCandidate {
            label: r"C:\Program Files\Git\usr\bin\bash.exe".to_string(),
            resolved: None,
            incomplete: false,
        }],
        env_value: Some(r"C:\missing\bash.exe".to_string()),
        env_directory: false,
        git_path: None,
    };

    let child_env = prepare_child_env(&detect, &[], &cwd_display, &cancel)
        .await
        .expect("prepare_child_env should succeed without bash");
    let (probe_res, independent_res) = tokio::join!(
        run_bash_probe(
            BashProbeRunRequest {
                bash_path: detect.bash_path(),
                git_path: None,
                cwd_path: &cwd_path,
                cwd_display: &cwd_display,
                which: None,
                one_shot: false,
                env_vars: child_env.vars,
            },
            &mut warnings,
            &cancel,
        ),
        run_independent_host_checks(&cwd_display, &cancel),
    );
    let probe = probe_res.expect("degraded bash probe should return empty outcome");
    let independent =
        independent_res.expect("independent host checks should still run without bash");
    let post = finalize_post_probe_checks(
        &probe.native_tools,
        &child_env.info.host_path_env,
        independent,
        &cwd_display,
        &mut warnings,
        &cancel,
    )
    .await
    .expect("post probe checks should succeed");

    let report = assemble_host_report(detect, cwd_display, child_env.info, probe, post, warnings);

    assert!(!report.ok);
    assert_eq!(report.error_code, Some(ErrorCode::BashNotFound));
    let hint = report
        .hint
        .as_deref()
        .expect("BASH_NOT_FOUND must include actionable hint");
    assert!(
        hint.contains("Git Bash") || hint.contains("AGYRS_SHELL_BASH"),
        "unexpected hint: {hint}"
    );
    assert!(report.bash_path.is_none());
    assert!(report.bash_version.is_none());
    assert!(report.legacy_fallback_encoding.is_some());
    assert!(report.audit_directory.is_some());
    assert!(
        report
            .windows
            .as_ref()
            .and_then(|w| w.job_object.as_ref())
            .is_some_and(|j| j.ok),
        "Windows Job Object diagnostic must still complete without Git Bash"
    );
    assert!(
        report
            .search_path
            .as_ref()
            .is_some_and(|s| s.bash.is_none())
    );
    assert!(!report.report.is_empty());

    // Compact mode must leave failed degraded report completely intact.
    let val = serde_json::to_value(&report).unwrap();
    assert_eq!(compact_doctor_value(val.clone()), val);
}

#[test]
fn detects_host_path_unix_tools_shadowing_with_order_and_dedup() {
    use super::super::doctor_probes::detect_path_shadowing_warnings;

    let clean_path = r"C:\Windows\System32;C:\Program Files\Git\cmd;C:\Users\dev\.cargo\bin";
    assert!(
        detect_path_shadowing_warnings(clean_path, |_, _| true).is_empty(),
        "clean Git\\cmd PATH must produce zero warnings"
    );

    // Git\usr\bin before System32 (with trailing-slash duplicate) emits one warning covering link/find/sort.
    let shadowed_before =
        r"C:\Program Files\Git\usr\bin;C:\Program Files\Git\usr\bin\;C:\Windows\System32";
    let warnings_before = detect_path_shadowing_warnings(shadowed_before, |_, exe| {
        matches!(exe, "link.exe" | "find.exe" | "sort.exe")
    });
    assert_eq!(warnings_before.len(), 1, "warnings={warnings_before:?}");
    assert!(
        warnings_before[0].contains("Git\\usr\\bin")
            && warnings_before[0].contains("link.exe")
            && warnings_before[0].contains("find.exe")
            && warnings_before[0].contains("sort.exe"),
        "unexpected pre-System32 warning: {}",
        warnings_before[0]
    );

    // Scoop Git usr\bin AFTER System32 detects via cygpath.exe and only warns on link.exe (not find/sort).
    let scoop_after = r"C:\Windows\System32;C:\Users\dev\scoop\apps\git\current\usr\bin";
    let warnings_after = detect_path_shadowing_warnings(scoop_after, |_, exe| {
        matches!(exe, "cygpath.exe" | "link.exe" | "find.exe" | "sort.exe")
    });
    assert_eq!(warnings_after.len(), 1, "warnings={warnings_after:?}");
    assert!(
        warnings_after[0].contains("scoop\\apps\\git\\current\\usr\\bin")
            && warnings_after[0].contains("link.exe")
            && !warnings_after[0].contains("find.exe")
            && !warnings_after[0].contains("sort.exe"),
        "unexpected post-System32 Scoop warning: {}",
        warnings_after[0]
    );
}
