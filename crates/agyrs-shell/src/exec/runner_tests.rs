use super::*;
use crate::env::{build_child_env, detect_bash, detect_pwsh, detect_python};
use crate::shared::limits::MAX_STDIN_BYTES;
use std::sync::atomic::{AtomicUsize, Ordering};

struct CountingHeartbeat {
    beats: AtomicUsize,
    finishes: AtomicUsize,
}

impl Heartbeat for CountingHeartbeat {
    fn beat(&self, _phase: &str, _detail: Option<&str>) {
        self.beats.fetch_add(1, Ordering::SeqCst);
    }
    fn finish(&self, _phase: &str, _detail: Option<&str>) {
        self.finishes.fetch_add(1, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn launch_reports_enoent_and_invalidates_missing_executable() {
    let missing_exe =
        std::env::temp_dir().join(format!("agyrs-no-such-exe-{}.exe", uuid::Uuid::new_v4()));
    let req = LaunchRequest {
        runtime: Runtime::Bash,
        executable: missing_exe,
        command: "echo hi".to_string(),
        cwd: std::env::temp_dir(),
        extra_env: Vec::new(),
        env: Vec::new(),
        stdin: None,
        login: false,
        options: ExecOptions::default(),
        reachable_exits: ReachableExits::all_mcp(),
        spill_dir: None,
        stdout_tap: None,
        stderr_tap: None,
    };
    let err = launch(req).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::SpawnFailed);
    let hint = err.hint.unwrap_or_default();
    assert!(
        hint.contains("AGYRS_SHELL_BASH") || hint.contains("unavailable"),
        "unexpected hint: {hint}"
    );
}

#[tokio::test]
async fn real_bash_executes_short_long_backslashes_early_exit_1mib_stdin_and_tree_kill() {
    let cancel = CancellationToken::new();
    let Ok(det) = detect_bash(false, Duration::from_secs(5), cancel.clone()).await else {
        let _ = crate::shared::require_env_test(
            "real_bash_executes_short_long_backslashes_early_exit_1mib_stdin_and_tree_kill: Git Bash unavailable",
        );
        return;
    };
    let child_env = build_child_env(Some(&det), None, true);

    // 1. Long >7000 byte command + consecutive backslashes
    let filler = "a".repeat(7_500);
    let long_cmd = format!(r#"v='{filler}'; printf '%s|%s' "${{#v}}" '\\server\share'"#);
    let handle = launch(LaunchRequest {
        runtime: Runtime::Bash,
        executable: det.path.clone(),
        command: long_cmd,
        cwd: std::env::temp_dir(),
        extra_env: Vec::new(),
        env: child_env.vars.clone(),
        stdin: None,
        login: false,
        options: ExecOptions::default(),
        reachable_exits: ReachableExits::all_mcp(),
        spill_dir: None,
        stdout_tap: None,
        stderr_tap: None,
    })
    .await
    .expect("long bash command should launch");
    let snap = handle.wait_settled().await;
    assert_eq!(snap.exit_code, 0);
    let out = String::from_utf8_lossy(&handle.stdout().memory_head()).into_owned();
    assert_eq!(out, r"7500|\\server\share");

    // 2. 1 MiB stdin fed to an immediately exiting process must NOT crash or hang on BrokenPipe
    let one_mib = "x".repeat(MAX_STDIN_BYTES);
    let early = launch(LaunchRequest {
        runtime: Runtime::Bash,
        executable: det.path.clone(),
        command: "exit 7".to_string(),
        cwd: std::env::temp_dir(),
        extra_env: Vec::new(),
        env: child_env.vars.clone(),
        stdin: Some(one_mib),
        login: false,
        options: ExecOptions::default(),
        reachable_exits: ReachableExits::all_mcp(),
        spill_dir: None,
        stdout_tap: None,
        stderr_tap: None,
    })
    .await
    .expect("early-exit 1 MiB stdin should launch");
    let early_snap = early.wait_settled().await;
    assert_eq!(early_snap.exit_code, 7);

    // 3. Foreground budget handoff clears default timeout, keeps explicit timeout, and stops tree on kill
    let sleeper = launch(LaunchRequest {
        runtime: Runtime::Bash,
        executable: det.path.clone(),
        command: "sleep 30 & wait".to_string(),
        cwd: std::env::temp_dir(),
        extra_env: Vec::new(),
        env: child_env.vars.clone(),
        stdin: None,
        login: false,
        options: ExecOptions::default(),
        reachable_exits: ReachableExits::all_mcp(),
        spill_dir: None,
        stdout_tap: None,
        stderr_tap: None,
    })
    .await
    .expect("sleeper bash should launch");
    sleeper.arm_timeout(Duration::from_secs(60));
    let hb = CountingHeartbeat {
        beats: AtomicUsize::new(0),
        finishes: AtomicUsize::new(0),
    };
    let outcome = run_with_foreground_budget(
        &sleeper,
        Some(Duration::from_millis(120)),
        false,
        CancellationToken::new(),
        CancellationToken::new(),
        Some(&hb),
    )
    .await;
    assert_eq!(
        outcome,
        ForegroundOutcome::HandedOff {
            timed_out: true,
            kill_failed: false
        }
    );
    assert_eq!(hb.finishes.load(Ordering::SeqCst), 1);
    assert_eq!(
        sleeper.active_timeout_ms(),
        0,
        "default timeout must clear on handoff"
    );
    assert!(sleeper.has_live_descendants());

    let stop = sleeper.stop(KillReason::Kill, 0).await;
    assert!(stop.stopped);
    assert!(!stop.kill_failed);
    let killed_snap = sleeper.wait_settled().await;
    assert_eq!(killed_snap.exit_code, -1);
    assert_eq!(killed_snap.killed_by, Some(KillReason::Kill));
    assert!(!sleeper.has_live_descendants());

    // 4. Coincident budget + execution timeout kills the process tree instead of handing off
    let bounded = launch(LaunchRequest {
        runtime: Runtime::Bash,
        executable: det.path.clone(),
        command: "sleep 30".to_string(),
        cwd: std::env::temp_dir(),
        extra_env: Vec::new(),
        env: child_env.vars,
        stdin: None,
        login: false,
        options: ExecOptions::default(),
        reachable_exits: ReachableExits::all_mcp(),
        spill_dir: None,
        stdout_tap: None,
        stderr_tap: None,
    })
    .await
    .expect("bounded bash should launch");
    bounded.arm_timeout(Duration::from_millis(150));
    let timed = run_with_foreground_budget(
        &bounded,
        Some(Duration::from_millis(150)),
        true,
        CancellationToken::new(),
        CancellationToken::new(),
        None,
    )
    .await;
    match timed {
        ForegroundOutcome::Completed(snap) => {
            assert!(snap.timed_out);
            assert_eq!(snap.killed_by, Some(KillReason::Timeout));
            assert_eq!(snap.exit_code, -1);
        }
        other => panic!("expected timeout completion, got {other:?}"),
    }
}

#[tokio::test]
async fn real_pwsh_preserves_pipeline_stdin_raw_stdin_and_clean_block_exit_codes() {
    let cancel = CancellationToken::new();
    let Ok(pwsh_path) = detect_pwsh(false, Duration::from_secs(5), cancel).await else {
        let _ = crate::shared::require_env_test(
            "real_pwsh_preserves_pipeline_stdin_raw_stdin_and_clean_block_exit_codes: PowerShell unavailable",
        );
        return;
    };
    let env = build_child_env(None, None, false).vars;

    // 1. ValueFromPipeline binds explicit stdin line-by-line
    let pipe_handle = launch(LaunchRequest {
        runtime: Runtime::Pwsh,
        executable: pwsh_path.clone(),
        command:
            "param([Parameter(ValueFromPipeline=$true)][string]$Item)\nprocess { \"GOT:$Item\" }"
                .to_string(),
        cwd: std::env::temp_dir(),
        extra_env: Vec::new(),
        env: env.clone(),
        stdin: Some("one\ntwo\n".to_string()),
        login: false,
        options: ExecOptions::default(),
        reachable_exits: ReachableExits::all_mcp(),
        spill_dir: None,
        stdout_tap: None,
        stderr_tap: None,
    })
    .await
    .expect("pwsh pipeline launch");
    let pipe_snap = pipe_handle.wait_settled().await;
    assert_eq!(pipe_snap.exit_code, 0);
    let pipe_out = String::from_utf8_lossy(&pipe_handle.stdout().memory_head()).into_owned();
    assert!(
        pipe_out.contains("GOT:one") && pipe_out.contains("GOT:two"),
        "out={pipe_out:?}"
    );

    // 2. Clean block terminating error overrides exit 0 to exit 1
    let clean_handle = launch(LaunchRequest {
        runtime: Runtime::Pwsh,
        executable: pwsh_path.clone(),
        command: "end { Write-Output 'body-ok' }\nclean { throw 'clean-boom' }".to_string(),
        cwd: std::env::temp_dir(),
        extra_env: Vec::new(),
        env: env.clone(),
        stdin: None,
        login: false,
        options: ExecOptions::default(),
        reachable_exits: ReachableExits::all_mcp(),
        spill_dir: None,
        stdout_tap: None,
        stderr_tap: None,
    })
    .await
    .expect("pwsh clean block launch");
    let clean_snap = clean_handle.wait_settled().await;
    assert_eq!(clean_snap.exit_code, 1);
    let clean_out = String::from_utf8_lossy(&clean_handle.stdout().memory_head()).into_owned();
    assert!(clean_out.contains("body-ok"), "out={clean_out:?}");

    // 3. Raw stdin via [Console]::In when pipeline binding is NOT active
    let raw_stdin_handle = launch(LaunchRequest {
        runtime: Runtime::Pwsh,
        executable: pwsh_path,
        command: "$raw = [Console]::In.ReadToEnd(); Write-Output \"RAW:$($raw.Trim())\""
            .to_string(),
        cwd: std::env::temp_dir(),
        extra_env: Vec::new(),
        env,
        stdin: Some("raw-bytes-payload\n".to_string()),
        login: false,
        options: ExecOptions::default(),
        reachable_exits: ReachableExits::all_mcp(),
        spill_dir: None,
        stdout_tap: None,
        stderr_tap: None,
    })
    .await
    .expect("pwsh raw stdin launch");
    let raw_snap = raw_stdin_handle.wait_settled().await;
    assert_eq!(raw_snap.exit_code, 0);
    let raw_out = String::from_utf8_lossy(&raw_stdin_handle.stdout().memory_head()).into_owned();
    assert!(raw_out.contains("RAW:raw-bytes-payload"), "out={raw_out:?}");
}

#[tokio::test]
async fn real_pwsh_matches_native_output_and_exit_codes() {
    let Ok(pwsh) = detect_pwsh(false, Duration::from_secs(5), CancellationToken::new()).await
    else {
        crate::shared::require_env_test(
            "real_pwsh_matches_native_output_and_exit_codes: PowerShell unavailable",
        );
        return;
    };
    let target = std::fs::canonicalize(&pwsh).expect("canonical pwsh path");
    let env = build_child_env(None, None, false).vars;
    // The wrapper moves the failing statement down in PowerShell's source excerpt.
    let line_number = regex::Regex::new(r"(?m)^ +[0-9]+ \| ").expect("source line number");
    let compare = async |script: &str, reference: Option<&str>, stdin: Option<&str>, code: i32| {
        let request = LaunchRequest {
            runtime: Runtime::Pwsh,
            executable: pwsh.clone(),
            command: script.to_owned(),
            cwd: std::env::temp_dir(),
            extra_env: Vec::new(),
            env: env.clone(),
            stdin: stdin.map(str::to_owned),
            login: false,
            options: ExecOptions::default(),
            reachable_exits: ReachableExits::all_mcp(),
            spill_dir: None,
            stdout_tap: None,
            stderr_tap: None,
        };
        let source = format!(
            "$ErrorActionPreference = 'Stop'\n[Console]::InputEncoding = [Console]::OutputEncoding = $OutputEncoding\n{}",
            reference.unwrap_or(script)
        );
        let args = [
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-OutputFormat",
            "Text",
            "-Command",
            &source,
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let native = launch_with_interpreter(
            LaunchRequest {
                runtime: Runtime::Native,
                command: pwsh.display().to_string(),
                ..request.clone()
            },
            false,
            Some((args, target.clone())),
            FailureHintSettings::default(),
        );
        let (native, wrapped) = tokio::join!(native, launch(request));
        let native = native.expect("native pwsh");
        let wrapped = wrapped.expect("wrapped pwsh");
        let (baseline, actual) = tokio::join!(native.wait_settled(), wrapped.wait_settled());
        let case = script.lines().next().expect("script");
        assert_eq!(baseline.exit_code, code, "native: {case}");
        assert_eq!(actual.exit_code, baseline.exit_code, "wrapped: {case}");
        let stdout = String::from_utf8(wrapped.stdout().memory_head()).expect("UTF-8 stdout");
        let stderr = String::from_utf8(wrapped.stderr().memory_head()).expect("UTF-8 stderr");
        let native_err =
            String::from_utf8(native.stderr().memory_head()).expect("native UTF-8 stderr");
        assert_eq!(
            stdout.as_bytes(),
            native.stdout().memory_head(),
            "stdout: {case}"
        );
        assert_eq!(
            line_number.replace_all(&stderr, "# | "),
            line_number.replace_all(&native_err, "# | "),
            "stderr: {case}"
        );
        (stdout, stderr)
    };

    let table = "1..3 | Select-Object @{Name='N'; Expression={$_}}";
    let (out, _) = compare(&format!("{table}; Write-Output done"), None, None, 0).await;
    assert!(out.contains('3') && out.contains("done"));

    // Bare -Command maps a native failure to 1. Flush before forwarding its exact code.
    let fail = "cmd.exe /d /c exit 7";
    let fail_reference = format!("{table} | Out-Default; {fail}; exit $LASTEXITCODE");
    let (out, _) = compare(&format!("{table}; {fail}"), Some(&fail_reference), None, 7).await;
    assert!(out.contains('3'));

    let pipeline = r#"param([Parameter(ValueFromPipeline=$true)][string]$Item)
process { [pscustomobject]@{ Name = $Item } }
end { Write-Output 'end-ok' }
clean { [Console]::Error.WriteLine('clean-ok') }"#;
    let reference = format!("$input | & {{ {pipeline} }}");
    let (out, err) = compare(pipeline, Some(&reference), Some("one\ntwo\n"), 0).await;
    assert!(out.contains("one") && out.contains("two") && out.contains("end-ok"));
    assert!(err.contains("clean-ok"));

    let csv = r#"$file = New-TemporaryFile
try {
    @'
Name,Count
first,1
second,2
'@ | Set-Content -LiteralPath $file
    Import-Csv -LiteralPath $file
} finally { Remove-Item -LiteralPath $file }"#;
    let (out, _) = compare(csv, None, None, 0).await;
    assert!(out.contains("first") && out.contains("second"));

    let text = "中文·×".repeat(2_500);
    let long = format!("{table}\nWrite-Output '{text}'");
    assert!(crate::exec::encode_pwsh_utf16le_base64(&long).len() > crate::exec::PWSH_INLINE_LIMIT);
    let (out, _) = compare(&long, None, None, 0).await;
    assert!(out.contains(&text));

    // Force -File while keeping the table pending when the native command fails.
    let long_failure = format!("# {text}\n{table}; {fail}");
    let (out, _) = compare(&long_failure, Some(&fail_reference), None, 7).await;
    assert!(out.contains('3'));

    compare("Write-Output before; exit 3", None, None, 3).await;
    let (_, err) = compare("throw 'pwsh-boom'", None, None, 1).await;
    assert!(err.contains("pwsh-boom"));
    let cmdlet =
        format!("{fail}\nGet-Item -LiteralPath variable:agyrsMissing -ErrorAction Continue");
    let (_, err) = compare(&cmdlet, None, None, 1).await;
    assert!(err.contains("agyrsMissing"));
}

#[tokio::test]
async fn foreground_cancel_keeps_explicit_timeout_and_shutdown_stops_immediately() {
    let cancel_probe = CancellationToken::new();
    let Ok(det) = detect_bash(false, Duration::from_secs(5), cancel_probe).await else {
        let _ = crate::shared::require_env_test(
            "foreground_cancel_keeps_explicit_timeout_and_shutdown_stops_immediately: Git Bash unavailable",
        );
        return;
    };
    let env = build_child_env(Some(&det), None, true).vars;

    // 1. Cancellation with explicit timeout keeps the timer armed and returns timed_out: false
    let h1 = launch(LaunchRequest {
        runtime: Runtime::Bash,
        executable: det.path.clone(),
        command: "sleep 30".to_string(),
        cwd: std::env::temp_dir(),
        extra_env: Vec::new(),
        env: env.clone(),
        stdin: None,
        login: false,
        options: ExecOptions::default(),
        reachable_exits: ReachableExits::all_mcp(),
        spill_dir: None,
        stdout_tap: None,
        stderr_tap: None,
    })
    .await
    .expect("bash launch for cancel test");
    h1.arm_timeout(Duration::from_secs(30));

    let req_cancel = CancellationToken::new();
    let trigger = req_cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        trigger.cancel();
    });
    let out1 = run_with_foreground_budget(
        &h1,
        Some(Duration::from_secs(10)),
        true,
        req_cancel,
        CancellationToken::new(),
        None,
    )
    .await;
    assert_eq!(
        out1,
        ForegroundOutcome::HandedOff {
            timed_out: false,
            kill_failed: false
        }
    );
    assert!(
        h1.active_timeout_ms() > 0,
        "explicit timeout must survive handoff"
    );
    let _ = h1.stop(KillReason::Kill, 0).await;

    // 2. Session shutdown stops immediately with KillReason::Shutdown
    let h2 = launch(LaunchRequest {
        runtime: Runtime::Bash,
        executable: det.path,
        command: "sleep 30".to_string(),
        cwd: std::env::temp_dir(),
        extra_env: Vec::new(),
        env,
        stdin: None,
        login: false,
        options: ExecOptions::default(),
        reachable_exits: ReachableExits::all_mcp(),
        spill_dir: None,
        stdout_tap: None,
        stderr_tap: None,
    })
    .await
    .expect("bash launch for shutdown test");
    let shutdown = CancellationToken::new();
    let trigger_shutdown = shutdown.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        trigger_shutdown.cancel();
    });
    let out2 = run_with_foreground_budget(
        &h2,
        Some(Duration::from_secs(10)),
        false,
        CancellationToken::new(),
        shutdown,
        None,
    )
    .await;
    match out2 {
        ForegroundOutcome::Completed(snap) => {
            assert_eq!(snap.killed_by, Some(KillReason::Shutdown));
            assert_eq!(snap.exit_code, -1);
            assert!(!snap.timed_out);
        }
        other => panic!("expected shutdown completion, got {other:?}"),
    }
}

#[tokio::test]
async fn real_python_executes_inline_and_long_script_with_utf8_and_stdin() {
    let cancel = CancellationToken::new();
    let Ok(py_path) = detect_python(false, Duration::from_secs(5), cancel).await else {
        let _ = crate::shared::require_env_test(
            "real_python_executes_inline_and_long_script_with_utf8_and_stdin: Python unavailable",
        );
        return;
    };
    let env = build_child_env(None, py_path.parent(), false).vars;

    let long_pad = "p".repeat(7_200);
    let script = format!(
        "import sys\ndata = sys.stdin.read()\npad = '{long_pad}'\nprint(f'len={{len(pad)}}|in={{data.strip()}}|zh=你好')"
    );
    let handle = launch(LaunchRequest {
        runtime: Runtime::Python,
        executable: py_path,
        command: script,
        cwd: std::env::temp_dir(),
        extra_env: Vec::new(),
        env,
        stdin: Some("hello-py\n".to_string()),
        login: false,
        options: ExecOptions::default(),
        reachable_exits: ReachableExits::all_mcp(),
        spill_dir: None,
        stdout_tap: None,
        stderr_tap: None,
    })
    .await
    .expect("python launch");
    let snap = handle.wait_settled().await;
    assert_eq!(snap.exit_code, 0);
    let out = String::from_utf8_lossy(&handle.stdout().memory_head()).into_owned();
    assert!(
        out.contains("len=7200|in=hello-py|zh=你好"),
        "unexpected python stdout: {out:?}"
    );
}

#[tokio::test]
async fn native_spawn_runs_explicit_argv_and_rejects_missing_cached_exe() {
    let dir = std::env::temp_dir().join(format!("agyrs-direct-run-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let sys32 = crate::env::system32_dir();
    let where_exe = sys32.join("where.exe");
    let copied_name = "agyrs_direct_probe.exe";
    let copied_exe = dir.join(copied_name);
    std::fs::copy(&where_exe, &copied_exe).expect("copy where.exe");

    let mut env = build_child_env(None, None, true).vars;
    for (k, v) in &mut env {
        if k.eq_ignore_ascii_case("PATH") {
            *v = format!("{};{v}", dir.display());
        }
    }

    // Verify PYTHONIOENCODING=utf-8 is populated by build_child_env.
    assert!(
        env.iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("PYTHONIOENCODING") && v == "utf-8")
    );

    let target = std::fs::canonicalize(&copied_exe).expect("canonical copied executable");

    // Explicit program + args launches the admitted executable directly.
    let handle = launch_with_interpreter(
        LaunchRequest {
            runtime: Runtime::Native,
            executable: copied_exe.clone(),
            command: copied_exe.display().to_string(),
            cwd: std::env::temp_dir(),
            extra_env: Vec::new(),
            env: env.clone(),
            stdin: None,
            login: false,
            options: ExecOptions::default(),
            reachable_exits: ReachableExits::all_mcp(),
            spill_dir: None,
            stdout_tap: None,
            stderr_tap: None,
        },
        false,
        Some((vec!["where.exe".to_string()], target.clone())),
        FailureHintSettings::default(),
    )
    .await
    .expect("native spawn should succeed without launching bash");
    let snap = handle.wait_settled().await;
    assert_eq!(snap.exit_code, 0);
    let out = String::from_utf8_lossy(&handle.stdout().memory_head()).into_owned();
    assert!(
        out.to_ascii_lowercase().contains("where.exe"),
        "out={out:?}"
    );

    // A missing admitted executable invalidates the cache and fails closed.
    std::fs::remove_file(&copied_exe).expect("remove copied exe");
    let missing = launch_with_interpreter(
        LaunchRequest {
            runtime: Runtime::Native,
            executable: copied_exe,
            command: format!("{copied_name} --missing"),
            cwd: std::env::temp_dir(),
            extra_env: Vec::new(),
            env,
            stdin: None,
            login: false,
            options: ExecOptions::default(),
            reachable_exits: ReachableExits::all_mcp(),
            spill_dir: None,
            stdout_tap: None,
            stderr_tap: None,
        },
        false,
        Some((vec!["--missing".to_string()], target)),
        FailureHintSettings::default(),
    )
    .await;
    assert!(missing.is_err(), "missing admitted executable must fail");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn run_with_foreground_budget_abortable_kills_process_tree_without_handoff() {
    let cancel_probe = CancellationToken::new();
    let Ok(det) = detect_bash(false, Duration::from_secs(5), cancel_probe).await else {
        let _ = crate::shared::require_env_test(
            "run_with_foreground_budget_abortable_kills_process_tree_without_handoff: Git Bash unavailable",
        );
        return;
    };
    let env = build_child_env(Some(&det), None, true).vars;
    let handle = launch(LaunchRequest {
        runtime: Runtime::Bash,
        executable: det.path,
        command: "sleep 30".to_string(),
        cwd: std::env::temp_dir(),
        extra_env: Vec::new(),
        env,
        stdin: None,
        login: false,
        options: ExecOptions::default(),
        reachable_exits: ReachableExits::all_mcp(),
        spill_dir: None,
        stdout_tap: None,
        stderr_tap: None,
    })
    .await
    .expect("bash launch for abortable test");

    let abort = CancellationToken::new();
    let trigger_abort = abort.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        trigger_abort.cancel();
    });

    let started = std::time::Instant::now();
    let outcome = run_with_foreground_budget_abortable(
        &handle,
        Some(Duration::from_secs(30)),
        false,
        CancellationToken::new(),
        CancellationToken::new(),
        None,
        Some(abort),
    )
    .await;

    assert!(
        started.elapsed() < Duration::from_secs(5),
        "abort should stop quickly, elapsed={:?}",
        started.elapsed()
    );
    match outcome {
        ForegroundOutcome::Completed(snap) => {
            assert_eq!(snap.killed_by, Some(KillReason::Kill));
            assert_eq!(snap.exit_code, -1);
            assert!(!snap.timed_out);
        }
        other => panic!("expected Completed on abort, got {other:?}"),
    }
    assert!(handle.is_exited());
}

#[tokio::test]
async fn run_with_foreground_budget_abortable_prefers_cancel_handoff_over_abort_when_both_set() {
    let cancel_probe = CancellationToken::new();
    let Ok(det) = detect_bash(false, Duration::from_secs(5), cancel_probe).await else {
        let _ = crate::shared::require_env_test(
            "run_with_foreground_budget_abortable_prefers_cancel_handoff_over_abort_when_both_set: Git Bash unavailable",
        );
        return;
    };
    let env = build_child_env(Some(&det), None, true).vars;
    let handle = launch(LaunchRequest {
        runtime: Runtime::Bash,
        executable: det.path,
        command: "sleep 30".to_string(),
        cwd: std::env::temp_dir(),
        extra_env: Vec::new(),
        env,
        stdin: None,
        login: false,
        options: ExecOptions::default(),
        reachable_exits: ReachableExits::all_mcp(),
        spill_dir: None,
        stdout_tap: None,
        stderr_tap: None,
    })
    .await
    .expect("bash launch for cancel vs abort precedence test");

    let cancel = CancellationToken::new();
    let abort = CancellationToken::new();
    cancel.cancel();
    abort.cancel();

    let outcome = run_with_foreground_budget_abortable(
        &handle,
        Some(Duration::from_secs(10)),
        false,
        cancel,
        CancellationToken::new(),
        None,
        Some(abort),
    )
    .await;

    assert_eq!(
        outcome,
        ForegroundOutcome::HandedOff {
            timed_out: false,
            kill_failed: false,
        }
    );
    let _ = handle.stop(KillReason::Kill, 0).await;
}
