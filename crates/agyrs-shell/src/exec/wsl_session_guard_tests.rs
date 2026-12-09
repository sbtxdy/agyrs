use super::*;
use crate::exec::WslStopResult;
use crate::exec::wsl_process::ControlInit;
use crate::exec::wsl_session_stop::stop_session_bound_scope;
use std::path::PathBuf;

fn system_exe(name: &str) -> PathBuf {
    crate::env::system_tool(&[name])
}

async fn wait_for_condition(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    pred()
}

fn spawn_registered_mock_session_guard(
    session_id: u64,
    distro: &str,
    executable: PathBuf,
    args: Vec<String>,
) -> (Arc<SessionWslGuard>, u32, std::thread::JoinHandle<()>) {
    let mut spawned = spawn_process_no_console(&SpawnSpec {
        executable,
        args,
        cwd: std::env::temp_dir(),
        env: Vec::new(),
        has_stdin: true,
        merge_stderr: false,
        use_job: false,
    })
    .expect("spawn mock WSL session guard");

    if let Some(mut stderr) = spawned.stderr.take() {
        let _ = std::thread::Builder::new()
            .name("gitbash-test-wsl-sguard-err".to_string())
            .spawn(move || {
                let mut sink = [0u8; 512];
                while let Ok(n) = stderr.read(&mut sink) {
                    if n == 0 {
                        break;
                    }
                }
            });
    }

    let pid = spawned.pid;
    let key: SessionDaemonKey = (session_id, distro.to_ascii_lowercase());
    let (ended_tx, ended_rx) = watch::channel(false);
    let guard_proc = Arc::new(spawned.process_handle);
    let guard = Arc::new(SessionWslGuard {
        key: key.clone(),
        service_unit: format!("agyrs-shell-sess-test-{}.service", Uuid::new_v4().simple()),
        stdin_tx: Mutex::new(None),
        guard_proc,
        ready_state: (Mutex::new(None), Condvar::new()),
        ended_rx,
        unhealthy: AtomicBool::new(false),
        closing: AtomicBool::new(false),
        watchers: Mutex::new(HashMap::new()),
        next_seq: AtomicU64::new(1),
        pending_replies: Mutex::new(HashMap::new()),
    });
    assert!(
        guard.spawn_stdin_writer(spawned.stdin.take()),
        "spawn mock session guard stdin writer"
    );

    WSL_SESSION_DAEMONS.lock().insert(key, Arc::clone(&guard));

    let monitor_guard = Arc::clone(&guard);
    let stdout = spawned.stdout;
    let monitor = std::thread::Builder::new()
        .name("gitbash-test-wsl-sguard".to_string())
        .spawn(move || run_session_guard_monitor(monitor_guard, stdout, ended_tx))
        .expect("spawn session guard monitor thread");

    (guard, pid, monitor)
}

fn make_session_bound_control(
    guard: &Arc<SessionWslGuard>,
    executable: PathBuf,
    distro: &str,
    unit_name: &str,
) -> Arc<WslScopeControl> {
    let ctrl = WslScopeControl::from_init(ControlInit {
        executable,
        distro: distro.to_string(),
        unit_name: unit_name.to_string(),
        scope_unit: format!("{unit_name}.scope"),
        launcher_env: vec![
            (
                "SystemRoot".to_string(),
                std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string()),
            ),
            (
                "ComSpec".to_string(),
                std::env::var("ComSpec")
                    .unwrap_or_else(|_| r"C:\Windows\System32\cmd.exe".to_string()),
            ),
        ],
        session_id: Some(guard.key.0),
        session_close: None,
        opened: true,
        guard_stdin: None,
        guard_proc: None,
        session_guard: Some(Arc::clone(guard)),
        pending_child_stdin: None,
        guard_ended_rx: guard.ended_rx(),
    });
    guard.register_scope(unit_name, &ctrl);
    ctrl
}

pub(crate) struct MockSessionGuardHandle {
    guard: Arc<SessionWslGuard>,
    pub(crate) pid: u32,
    pub(crate) monitor: std::thread::JoinHandle<()>,
}

impl MockSessionGuardHandle {
    pub(crate) fn is_alive(&self) -> bool {
        self.guard.is_alive()
    }

    pub(crate) fn wait_ready_blocking(&self, timeout: Duration) -> bool {
        self.guard.wait_ready_blocking(timeout)
    }

    pub(crate) fn bind_control(
        &self,
        executable: PathBuf,
        distro: &str,
        unit_name: &str,
    ) -> Arc<WslScopeControl> {
        make_session_bound_control(&self.guard, executable, distro, unit_name)
    }
}

pub(crate) fn spawn_mock_session_guard_for_test(
    session_id: u64,
    distro: &str,
    executable: PathBuf,
    args: Vec<String>,
) -> MockSessionGuardHandle {
    let (guard, pid, monitor) =
        spawn_registered_mock_session_guard(session_id, distro, executable, args);
    MockSessionGuardHandle {
        guard,
        pid,
        monitor,
    }
}

pub(crate) fn is_session_guard_registered_for_test(session_id: u64, distro: &str) -> bool {
    let key: SessionDaemonKey = (session_id, distro.to_ascii_lowercase());
    WSL_SESSION_DAEMONS.lock().contains_key(&key)
}

#[tokio::test]
async fn session_guard_rpc_protocol_handles_cwd_state_grace_stop_and_watchers() {
    let ps_exe = system_exe(r"WindowsPowerShell\v1.0\powershell.exe");
    if !ps_exe.is_file() {
        let _ = crate::shared::require_env_test(
            "session_guard_rpc_protocol_handles_cwd_state_grace_stop_and_watchers: Windows PowerShell unavailable",
        );
        return;
    }

    let script = r#"
[Console]::Out.Write("ready`n"); [Console]::Out.Flush()
while ($null -ne ($line = [Console]::In.ReadLine())) {
  $parts = $line.Split(' ', 3)
  switch ($parts[0]) {
    'CWD' {
      $seq = $parts[1]
      $raw = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($parts[2]))
      if ($raw -eq '/valid/link') {
        $out = [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes('/real/target'))
        [Console]::Out.Write("REPLY $seq 0 $out`n")
      } else {
        [Console]::Out.Write("REPLY $seq 1`n")
      }
    }
    'STATE' { [Console]::Out.Write("REPLY $($parts[1]) 0 active`n") }
    'GRACE' { [Console]::Out.Write("REPLY $($parts[1]) 0`n") }
    'STOP'  { [Console]::Out.Write("REPLY $($parts[1]) 0 inactive`n") }
    'WATCH' {
      $u = $parts[1]
      [Console]::Out.Write("RETAINED $u`n"); [Console]::Out.Flush()
      Start-Sleep -Milliseconds 120
      [Console]::Out.Write("STOPPED $u`n")
    }
  }
  [Console]::Out.Flush()
}
"#;

    let session_id = 910_000_001;
    let distro = "MockSessionDistro";
    let (guard, _pid, monitor) = spawn_registered_mock_session_guard(
        session_id,
        distro,
        ps_exe,
        vec![
            "-NoProfile".to_string(),
            "-NonInteractive".to_string(),
            "-Command".to_string(),
            script.to_string(),
        ],
    );

    assert!(
        guard.wait_ready_blocking(Duration::from_secs(8)),
        "mock session guard must report ready"
    );

    // Warm CWD verification hits the live daemon for both valid and invalid paths.
    let valid_cwd = probe_wsl_cwd_via_session_guard(
        session_id,
        "mocksessiondistro",
        "/valid/link",
        Duration::from_secs(3),
    )
    .await;
    assert_eq!(valid_cwd, Some(Ok("/real/target".to_string())));

    let missing_cwd =
        probe_wsl_cwd_via_session_guard(session_id, distro, "/missing/dir", Duration::from_secs(3))
            .await;
    assert_eq!(missing_cwd, Some(Err(())));

    // STATE / GRACE / STOP RPCs round-trip cleanly over the single pipe.
    assert_eq!(
        guard
            .query_active_state("agyrs-shell-u1", Duration::from_secs(3))
            .await
            .as_deref(),
        Some("active")
    );
    assert_eq!(
        guard
            .send_grace("agyrs-shell-u1", Duration::from_secs(3))
            .await,
        Some(true)
    );
    assert_eq!(
        guard
            .stop_scope("agyrs-shell-u1", Duration::from_secs(3))
            .await
            .as_deref(),
        Some("inactive")
    );

    // WATCH transitions WslScopeControl from retained live members to confirmed stopped.
    let ctrl = make_session_bound_control(
        &guard,
        PathBuf::from(r"C:\__agyrs_shell_nonexistent_wsl__.exe"),
        distro,
        "agyrs-shell-watch-u1",
    );
    ctrl.notify_shell_exited();
    assert!(
        wait_for_condition(Duration::from_secs(5), || {
            ctrl.has_live_wsl_members() == Some(true)
        })
        .await,
        "RETAINED must surface live members"
    );
    assert!(!ctrl.is_confirmed_stopped());

    assert!(
        wait_for_condition(Duration::from_secs(5), || ctrl.is_confirmed_stopped()).await,
        "STOPPED must confirm scope stopped"
    );
    assert_eq!(ctrl.has_live_wsl_members(), Some(false));

    drain_session_daemons(session_id).await;
    monitor
        .join()
        .expect("session guard monitor must exit cleanly");
    assert!(!guard.is_alive());
    assert_eq!(
        probe_wsl_cwd_via_session_guard(session_id, distro, "/valid/link", Duration::from_secs(1))
            .await,
        None,
        "drained daemon must be removed from registry"
    );
}

#[tokio::test]
async fn session_guard_crash_unblocks_rpcs_preserves_unconfirmed_watchers_and_falls_back() {
    let ps_exe = system_exe(r"WindowsPowerShell\v1.0\powershell.exe");
    if !ps_exe.is_file() {
        let _ = crate::shared::require_env_test(
            "session_guard_crash_unblocks_rpcs_preserves_unconfirmed_watchers_and_falls_back: Windows PowerShell unavailable",
        );
        return;
    }

    // Mock session guard crashes immediately upon receiving its first RPC line without replying.
    let crash_script = r#"
[Console]::Out.Write("ready`n"); [Console]::Out.Flush()
$null = [Console]::In.ReadLine()
exit 9
"#;

    let session_id = 910_000_002;
    let distro = "MockCrashDistro";
    let (guard, _pid, monitor) = spawn_registered_mock_session_guard(
        session_id,
        distro,
        ps_exe,
        vec![
            "-NoProfile".to_string(),
            "-NonInteractive".to_string(),
            "-Command".to_string(),
            crash_script.to_string(),
        ],
    );
    assert!(
        guard.wait_ready_blocking(Duration::from_secs(8)),
        "mock crash guard must reach ready state"
    );

    // Fake `wsl.exe` batch wrapper simulating direct `systemctl --user show/stop` fallback.
    let tmp_dir =
        std::env::temp_dir().join(format!("gbm-sguard-fallback-{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let flag_file = tmp_dir.join("stopped.flag");
    let fake_wsl = tmp_dir.join("fake_wsl.cmd");
    let cmd_body = "@echo off\r\n\
         set \"FLAG=%~dp0stopped.flag\"\r\n\
         :loop\r\n\
         if \"%~1\"==\"\" goto check\r\n\
         if \"%~1\"==\"stop\" (\r\n\
           echo stopped>\"%FLAG%\"\r\n\
           exit /b 0\r\n\
         )\r\n\
         shift /1\r\n\
         goto loop\r\n\
         :check\r\n\
         if exist \"%FLAG%\" (\r\n\
           echo inactive\r\n\
         ) else (\r\n\
           echo active\r\n\
         )\r\n\
         exit /b 0\r\n";
    std::fs::write(&fake_wsl, cmd_body).unwrap();

    let ctrl = make_session_bound_control(&guard, fake_wsl.clone(), distro, "agyrs-shell-crash-u1");

    // In-flight CWD RPC must unblock promptly as `None` (caller falls back to cold probe) when daemon crashes.
    let started = Instant::now();
    let rpc_res =
        probe_wsl_cwd_via_session_guard(session_id, distro, "/any/dir", Duration::from_secs(10))
            .await;
    assert_eq!(
        rpc_res, None,
        "crashed daemon must fail RPC cleanly as None"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "crashed daemon must unblock pending RPC immediately instead of hanging until timeout"
    );

    monitor.join().expect("crash monitor thread must finish");
    assert!(!guard.is_alive());
    assert!(
        !ctrl.is_confirmed_stopped(),
        "daemon crash must NOT falsely mark watched scope confirmed_stopped"
    );
    assert_eq!(
        ctrl.has_live_wsl_members(),
        None,
        "after daemon crash, unconfirmed scope liveness must report None"
    );

    // Dead daemon is purged from registry so subsequent warm CWD probes return None immediately.
    assert_eq!(
        probe_wsl_cwd_via_session_guard(session_id, distro, "/any/dir", Duration::from_secs(1))
            .await,
        None
    );

    // `stop_session_bound_scope` must fall back to direct `wsl.exe` commands (`query_or_fallback` + `stop_or_fallback`).
    let stop_res = stop_session_bound_scope(&ctrl, &guard, 0, true).await;
    assert_eq!(
        stop_res,
        WslStopResult {
            confirmed: Some(true),
            method: Some("forced"),
        }
    );
    assert!(
        flag_file.exists(),
        "fallback direct stop must have invoked fake_wsl stop"
    );
    assert!(ctrl.is_confirmed_stopped());

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[tokio::test]
async fn acquire_session_guard_handles_cancel_missing_exe_and_sync_drain_kills_hung_daemon() {
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(
        acquire_session_guard(
            910_000_003,
            Path::new(r"C:\__agyrs_shell_nonexistent_wsl__.exe"),
            "Ubuntu",
            &[],
            Some(&cancelled),
        )
        .is_none(),
        "pre-cancelled session must skip spawning guard"
    );

    assert!(
        acquire_session_guard(
            910_000_004,
            Path::new(r"C:\__agyrs_shell_nonexistent_wsl__.exe"),
            "Ubuntu",
            &[],
            None,
        )
        .is_none(),
        "missing wsl executable must return None so caller falls back to per-job guard"
    );

    // Hung daemon ignoring stdin EOF (`ping.exe -n 30`) must be force-terminated by `drain_session_daemons_sync`.
    let session_id = 910_000_005;
    let distro = "MockHungDistro";
    let (_guard, hung_pid, monitor) = spawn_registered_mock_session_guard(
        session_id,
        distro,
        system_exe("ping.exe"),
        vec!["-n".to_string(), "30".to_string(), "127.0.0.1".to_string()],
    );
    assert!(crate::win32::is_pid_alive(hung_pid));

    drain_session_daemons_sync(session_id);
    monitor
        .join()
        .expect("monitor thread must finish after forced sync drain");
    assert!(
        !crate::win32::is_pid_alive(hung_pid),
        "hung session guard pid {hung_pid} must be terminated on sync drain"
    );
}

#[tokio::test]
async fn wsl_short_cwd_budget_with_active_sibling_does_not_evict_shared_guard() {
    let ps_exe = system_exe(r"WindowsPowerShell\v1.0\powershell.exe");
    if !ps_exe.is_file() {
        let _ = crate::shared::require_env_test(
            "wsl_short_cwd_budget_with_active_sibling_does_not_evict_shared_guard: Windows PowerShell unavailable",
        );
        return;
    }

    let script = r#"
[Console]::Out.Write("ready`n"); [Console]::Out.Flush()
while ($null -ne ($line = [Console]::In.ReadLine())) {
  $parts = $line.Split(' ', 3)
  if ($parts[0] -eq 'CWD') {
    $seq = $parts[1]
    $raw = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($parts[2]))
    if ($raw -eq '/slow/cwd') {
      Start-Sleep -Milliseconds 300
    }
    $out = [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes('/real/cwd'))
    [Console]::Out.Write("REPLY $seq 0 $out`n")
    [Console]::Out.Flush()
  }
}
"#;

    let session_id = 910_000_006;
    let distro = "MockShortCwdSiblingDistro";
    let mock = spawn_mock_session_guard_for_test(
        session_id,
        distro,
        ps_exe,
        vec![
            "-NoProfile".to_string(),
            "-NonInteractive".to_string(),
            "-Command".to_string(),
            script.to_string(),
        ],
    );
    assert!(
        mock.wait_ready_blocking(Duration::from_secs(8)),
        "mock session guard must become ready"
    );

    let sibling = mock.bind_control(
        PathBuf::from(r"C:\__agyrs_nonexistent_fake_wsl__.exe"),
        distro,
        "agyrs-shell-cwd-sibling",
    );

    let short_res =
        probe_wsl_cwd_via_session_guard(session_id, distro, "/slow/cwd", Duration::from_millis(80))
            .await;
    assert_eq!(short_res, None);
    assert!(
        mock.is_alive(),
        "short CWD timeout with an active sibling must not mark shared guard unhealthy"
    );
    assert!(is_session_guard_registered_for_test(session_id, distro));
    assert!(
        !sibling.is_session_aborted(),
        "active sibling scope must not be aborted on short CWD budget timeout"
    );

    let recovered =
        probe_wsl_cwd_via_session_guard(session_id, distro, "/fast/cwd", Duration::from_secs(8))
            .await;
    assert_eq!(recovered, Some(Ok("/real/cwd".to_string())));

    drop(sibling);
    drain_session_daemons(session_id).await;
    mock.monitor
        .join()
        .expect("mock session guard monitor must exit cleanly");
}

#[tokio::test]
async fn session_guard_py_uses_sub_5s_timeouts_cwd_isolation_and_thread_locks() {
    fn parse_py_float(src: &str, name: &str) -> f64 {
        let prefix = format!("{name} = ");
        src.lines()
            .find_map(|line| line.trim().strip_prefix(&prefix))
            .and_then(|val| val.trim().parse::<f64>().ok())
            .unwrap_or_else(|| panic!("missing float constant {name} in SESSION_GUARD_PY"))
    }

    fn extract_call_args(after_open: &str) -> &str {
        let mut depth = 1usize;
        for (idx, ch) in after_open.char_indices() {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        return &after_open[..idx];
                    }
                }
                _ => {}
            }
        }
        after_open
    }

    let query_timeout = parse_py_float(SESSION_GUARD_PY, "SYSTEMCTL_QUERY_TIMEOUT_SECS");
    let stop_timeout = parse_py_float(SESSION_GUARD_PY, "STOP_TOTAL_TIMEOUT_SECS");
    let control_secs = WSL_CONTROL_TIMEOUT.as_secs_f64();
    assert!(
        query_timeout > 0.0 && query_timeout < control_secs,
        "SYSTEMCTL_QUERY_TIMEOUT_SECS ({query_timeout}) must be < {control_secs}"
    );
    assert!(
        stop_timeout > 0.0 && stop_timeout < control_secs,
        "STOP_TOTAL_TIMEOUT_SECS ({stop_timeout}) must be < {control_secs}"
    );
    assert!(query_timeout <= stop_timeout);

    let run_calls: Vec<&str> = SESSION_GUARD_PY.split("subprocess.run(").skip(1).collect();
    assert!(!run_calls.is_empty());
    for call in run_calls {
        let call_args = extract_call_args(call);
        assert!(
            call_args.contains("cwd=\"/\""),
            "subprocess.run call missing cwd=\"/\": {call_args}"
        );
    }

    for required in [
        "threading",
        "emit_lock = threading.Lock()",
        "watched_lock = threading.Lock()",
        "poll_lock = threading.Lock()",
        "rpc_slots = threading.BoundedSemaphore(16)",
        "daemon=True",
    ] {
        assert!(
            SESSION_GUARD_PY.contains(required),
            "SESSION_GUARD_PY missing required concurrency guard: {required}"
        );
    }

    if let Ok(py_exe) =
        crate::env::detect_python(false, Duration::from_secs(2), CancellationToken::new()).await
    {
        let output = tokio::task::spawn_blocking(move || {
            use std::io::Write;
            use std::os::windows::process::CommandExt;

            let mut cmd = std::process::Command::new(py_exe);
            cmd.args([
                "-I",
                "-S",
                "-c",
                "import ast, sys, threading; ast.parse(sys.stdin.read())",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .creation_flags(crate::win32::CREATE_NO_WINDOW);
            let mut child = cmd.spawn().expect("spawn host python for ast.parse check");
            if let Some(mut stdin) = child.stdin.take() {
                stdin
                    .write_all(SESSION_GUARD_PY.as_bytes())
                    .expect("write SESSION_GUARD_PY to python stdin");
            }
            child
                .wait_with_output()
                .expect("wait_with_output for python ast.parse")
        })
        .await
        .expect("python ast.parse task panicked");
        assert!(
            output.status.success(),
            "python -I -S validation failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    } else {
        let _ = crate::shared::require_env_test(
            "wsl_session_guard_tests: Python unavailable for SESSION_GUARD_PY ast.parse check",
        );
    }
}
