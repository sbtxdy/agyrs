use super::*;

impl WslScopeControl {
    /// Construct a standalone test controller without launching WSL, for cross-module
    /// registry lifecycle and eviction tests.
    pub(crate) fn for_registry_test(
        guard_proc: crate::win32::OwnedHandle,
        opened: bool,
        confirmed_stopped: bool,
    ) -> (Arc<Self>, watch::Sender<bool>) {
        let (guard_ended_tx, guard_ended_rx) = watch::channel(confirmed_stopped);
        let (exit_watch_tx, exit_watch_rx) = watch::channel(confirmed_stopped);
        let control = Arc::new(Self {
            executable: PathBuf::from(r"C:\__agyrs_shell_nonexistent_wsl__.exe"),
            distro: "TestDistro".to_string(),
            unit_name: format!("agyrs-shell-test-{}", Uuid::new_v4().simple()),
            scope_unit: "agyrs-shell-test.scope".to_string(),
            launcher_env: Vec::new(),
            session_id: None,
            session_close: None,
            opened: AtomicBool::new(opened),
            closing: Arc::new(AtomicBool::new(false)),
            shell_exited: AtomicBool::new(false),
            retained: AtomicBool::new(false),
            confirmed_stopped: AtomicBool::new(confirmed_stopped),
            last_stop_result: Mutex::new(None),
            guard_stdin: Arc::new(Mutex::new(None)),
            guard_proc: Some(Arc::new(guard_proc)),
            session_guard: None,
            pending_child_stdin: Mutex::new(None),
            guard_ended_rx,
            exit_watch_tx,
            exit_watch_rx,
            stop_lock: tokio::sync::Mutex::new(()),
        });
        (control, guard_ended_tx)
    }

    pub(crate) fn mark_confirmed_stopped_for_test(&self) {
        self.retained.store(false, Ordering::Release);
        self.confirmed_stopped.store(true, Ordering::Release);
    }

    pub(crate) fn mark_retained_for_test(&self) {
        self.retained.store(true, Ordering::Release);
    }
}

#[cfg(windows)]
fn system_exe(name: &str) -> PathBuf {
    crate::env::system_tool(&[name])
}

#[cfg(windows)]
async fn resolve_mock_guard_command(
    py_script: &str,
    ps_script: &str,
) -> Option<(PathBuf, Vec<String>, Duration)> {
    // Prefer lightweight Python when available so parallel CI tests do not stall on four
    // concurrent .NET Framework `powershell.exe` cold starts; fall back to PowerShell otherwise.
    if let Ok(py_exe) =
        crate::env::detect_python(false, Duration::from_secs(5), CancellationToken::new()).await
    {
        return Some((
            py_exe,
            vec!["-u".to_string(), "-c".to_string(), py_script.to_string()],
            Duration::from_secs(10),
        ));
    }
    let ps_exe = system_exe(r"WindowsPowerShell\v1.0\powershell.exe");
    if ps_exe.is_file() {
        return Some((
            ps_exe,
            vec![
                "-NoProfile".to_string(),
                "-NonInteractive".to_string(),
                "-Command".to_string(),
                ps_script.to_string(),
            ],
            Duration::from_secs(20),
        ));
    }
    let _ = crate::shared::require_env_test(
        "wsl_process_tests: neither Python nor Windows PowerShell available for mock guard",
    );
    None
}

#[cfg(windows)]
struct MockGuard {
    control: Arc<WslScopeControl>,
    pid: u32,
    monitor: std::thread::JoinHandle<()>,
    stderr: Arc<Mutex<Vec<u8>>>,
}

#[cfg(windows)]
impl MockGuard {
    fn stderr_text(&self) -> String {
        let bytes = self.stderr.lock();
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

#[cfg(windows)]
fn spawn_monitored_mock_guard(
    executable: PathBuf,
    args: Vec<String>,
    opened_initially: bool,
) -> MockGuard {
    let mut guard = spawn_process_no_console(&SpawnSpec {
        executable,
        args,
        cwd: std::env::temp_dir(),
        env: Vec::new(),
        has_stdin: true,
        merge_stderr: false,
        use_job: false,
    })
    .expect("spawn mock WSL guard process");

    let stderr_buf = Arc::new(Mutex::new(Vec::new()));
    if let Some(mut guard_stderr) = guard.stderr.take() {
        let stderr_capture = Arc::clone(&stderr_buf);
        let _ = std::thread::Builder::new()
            .name("gitbash-test-wsl-guard-err".to_string())
            .spawn(move || {
                let mut sink = [0u8; 512];
                while let Ok(n) = guard_stderr.read(&mut sink) {
                    if n == 0 {
                        break;
                    }
                    let mut buf = stderr_capture.lock();
                    if buf.len() < 4096 {
                        let keep = n.min(4096 - buf.len());
                        buf.extend_from_slice(&sink[..keep]);
                    }
                }
            });
    }

    let pid = guard.pid;
    let (guard_ended_tx, guard_ended_rx) = watch::channel(false);
    let (exit_watch_tx, exit_watch_rx) = watch::channel(false);
    let guard_proc = Arc::new(guard.process_handle);
    let control = Arc::new(WslScopeControl {
        executable: PathBuf::from(r"C:\__agyrs_shell_nonexistent_wsl__.exe"),
        distro: "TestDistro".to_string(),
        unit_name: format!("agyrs-shell-mock-{}", Uuid::new_v4().simple()),
        scope_unit: "agyrs-shell-mock.scope".to_string(),
        launcher_env: Vec::new(),
        session_id: None,
        session_close: None,
        opened: AtomicBool::new(opened_initially),
        closing: Arc::new(AtomicBool::new(false)),
        shell_exited: AtomicBool::new(false),
        retained: AtomicBool::new(false),
        confirmed_stopped: AtomicBool::new(false),
        last_stop_result: Mutex::new(None),
        guard_stdin: Arc::new(Mutex::new(guard.stdin.take())),
        guard_proc: Some(Arc::clone(&guard_proc)),
        session_guard: None,
        pending_child_stdin: Mutex::new(None),
        guard_ended_rx,
        exit_watch_tx,
        exit_watch_rx,
        stop_lock: tokio::sync::Mutex::new(()),
    });

    let monitor_ctrl = Arc::clone(&control);
    let monitor_proc = Arc::clone(&guard_proc);
    let monitor = std::thread::Builder::new()
        .name("gitbash-test-wsl-guard".to_string())
        .spawn(move || {
            run_wsl_guard_monitor(
                monitor_ctrl,
                guard.stdout,
                monitor_proc,
                Vec::new(),
                None,
                guard_ended_tx,
            );
        })
        .expect("spawn guard monitor thread");

    MockGuard {
        control,
        pid,
        monitor,
        stderr: stderr_buf,
    }
}

#[cfg(windows)]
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

#[test]
fn guard_scripts_and_unit_constants_match_contract() {
    assert!(GUARD_SCRIPT.contains("printf 'ready\\n'"));
    assert!(GUARD_SCRIPT.contains("printf 'retained\\n'"));
    assert!(LAUNCH_GATE.contains("[[ \"$gate\" == run ]]"));
    assert!(GRACEFUL_SIGNAL_SCRIPT.contains("/run/user/$UID/$1/grace"));
    assert!(GRACEFUL_SIGNAL_SCRIPT.contains("--signal=SIGTERM"));
    assert!(WSL_COMMAND_PY.contains("os.WEXITSTATUS"));
}

#[tokio::test]
async fn drain_wsl_guards_is_noop_when_session_has_no_guards() {
    drain_wsl_guards(999_999_991).await;
}

#[cfg(windows)]
#[tokio::test]
async fn guard_clean_exit_zero_after_finished_marks_confirmed_stopped() {
    let py_script = "import sys; sys.stdout.buffer.write(b'ready\\n'); sys.stdout.buffer.flush(); \
                     s = sys.stdin.readline().strip(); sys.exit(0 if s == 'finished' else 2)";
    let ps_script = "[Console]::Out.Write('ready' + [char]10); [Console]::Out.Flush(); \
                     $s = [Console]::In.ReadLine(); if ($s -eq 'finished') { exit 0 } else { exit 2 }";
    let Some((exe, args, timeout)) = resolve_mock_guard_command(py_script, ps_script).await else {
        return;
    };
    let guard = spawn_monitored_mock_guard(exe, args, false);

    assert!(
        wait_for_condition(timeout, || guard.control.opened.load(Ordering::Acquire)).await,
        "mock guard must emit ready\\n and open the launch gate; stderr={:?}",
        guard.stderr_text()
    );
    assert!(!guard.control.is_confirmed_stopped());
    assert_eq!(guard.control.has_live_wsl_members(), Some(false));

    guard.control.notify_shell_exited();
    assert!(
        guard.control.wait_guard_ended(timeout).await,
        "mock guard must exit cleanly after receiving finished\\n; stderr={:?}",
        guard.stderr_text()
    );
    guard
        .monitor
        .join()
        .expect("monitor thread must finish cleanly");

    assert!(
        guard.control.is_confirmed_stopped(),
        "clean exit 0 after finished\\n must mark confirmed_stopped"
    );
    assert_eq!(guard.control.has_live_wsl_members(), Some(false));
}

#[cfg(windows)]
#[tokio::test]
async fn guard_retained_signal_reports_live_members_and_never_confirms_stopped() {
    let py_script = concat!(
        "import sys\n",
        "sys.stdout.buffer.write(b'ready\\n')\n",
        "sys.stdout.buffer.flush()\n",
        "if sys.stdin.readline().strip() == 'finished':\n",
        "    sys.stdout.buffer.write(b'retained\\n')\n",
        "    sys.stdout.buffer.flush()\n",
        "    sys.stdin.readline()\n",
        "sys.exit(0)\n",
    );
    let ps_script = "[Console]::Out.Write('ready' + [char]10); [Console]::Out.Flush(); \
                     $s = [Console]::In.ReadLine(); \
                     if ($s -eq 'finished') { \
                       [Console]::Out.Write('retained' + [char]10); [Console]::Out.Flush(); \
                       $null = [Console]::In.ReadLine(); \
                     }; exit 0";
    let Some((exe, args, timeout)) = resolve_mock_guard_command(py_script, ps_script).await else {
        return;
    };
    let guard = spawn_monitored_mock_guard(exe, args, false);

    assert!(
        wait_for_condition(timeout, || guard.control.opened.load(Ordering::Acquire)).await,
        "mock guard must open gate; stderr={:?}",
        guard.stderr_text()
    );
    guard.control.notify_shell_exited();

    assert!(
        wait_for_condition(timeout, || guard.control.has_live_wsl_members()
            == Some(true))
        .await,
        "retained\\n must set has_live_wsl_members() == Some(true); stderr={:?}",
        guard.stderr_text()
    );
    assert!(!guard.control.is_confirmed_stopped());

    // Closing the guard without verified stop leaves the scope unconfirmed (`None`).
    guard.control.close_guard();
    assert!(guard.control.wait_guard_ended(timeout).await);
    guard.monitor.join().expect("monitor thread must finish");

    assert!(!guard.control.is_confirmed_stopped());
    assert_eq!(guard.control.has_live_wsl_members(), None);
}

#[cfg(windows)]
#[tokio::test]
async fn guard_retained_then_natural_exit_zero_marks_confirmed_stopped() {
    // Simulate a short-lived background descendant: guard emits `retained\n`, waits briefly
    // without `close_guard()`, then exits 0 once systemd `is-active` turns false.
    let py_script = concat!(
        "import sys, time\n",
        "sys.stdout.buffer.write(b'ready\\n')\n",
        "sys.stdout.buffer.flush()\n",
        "if sys.stdin.readline().strip() == 'finished':\n",
        "    sys.stdout.buffer.write(b'retained\\n')\n",
        "    sys.stdout.buffer.flush()\n",
        "    time.sleep(0.15)\n",
        "    sys.exit(0)\n",
        "sys.exit(1)\n",
    );
    let ps_script = "[Console]::Out.Write('ready' + [char]10); [Console]::Out.Flush(); \
                     $s = [Console]::In.ReadLine(); \
                     if ($s -eq 'finished') { \
                       [Console]::Out.Write('retained' + [char]10); [Console]::Out.Flush(); \
                       Start-Sleep -Milliseconds 150; \
                       exit 0; \
                     }; exit 1";
    let Some((exe, args, timeout)) = resolve_mock_guard_command(py_script, ps_script).await else {
        return;
    };
    let guard = spawn_monitored_mock_guard(exe, args, false);

    assert!(
        wait_for_condition(timeout, || guard.control.opened.load(Ordering::Acquire)).await,
        "mock guard must open gate; stderr={:?}",
        guard.stderr_text()
    );
    guard.control.notify_shell_exited();

    assert!(
        wait_for_condition(timeout, || guard.control.has_live_wsl_members()
            == Some(true))
        .await,
        "retained\\n must initially report live members; stderr={:?}",
        guard.stderr_text()
    );
    assert!(!guard.control.is_confirmed_stopped());

    // Without calling `close_guard()`, natural exit 0 must confirm stopped.
    assert!(guard.control.wait_guard_ended(timeout).await);
    guard.monitor.join().expect("monitor thread must finish");

    assert!(guard.control.is_confirmed_stopped());
    assert_eq!(guard.control.has_live_wsl_members(), Some(false));
}

#[cfg(windows)]
#[tokio::test]
async fn guard_nonzero_exit_remains_unconfirmed_with_unknown_members() {
    let py_script = "import sys; sys.stdout.buffer.write(b'ready\\n'); sys.stdout.buffer.flush(); \
                     sys.stdin.readline(); sys.exit(7)";
    let ps_script = "[Console]::Out.Write('ready' + [char]10); [Console]::Out.Flush(); \
                     $null = [Console]::In.ReadLine(); exit 7";
    let Some((exe, args, timeout)) = resolve_mock_guard_command(py_script, ps_script).await else {
        return;
    };
    let guard = spawn_monitored_mock_guard(exe, args, false);

    assert!(
        wait_for_condition(timeout, || guard.control.opened.load(Ordering::Acquire)).await,
        "mock guard must open gate; stderr={:?}",
        guard.stderr_text()
    );
    guard.control.notify_shell_exited();
    assert!(guard.control.wait_guard_ended(timeout).await);
    guard.monitor.join().expect("monitor thread must finish");

    assert!(!guard.control.is_confirmed_stopped());
    assert_eq!(guard.control.has_live_wsl_members(), None);
}

#[cfg(windows)]
#[tokio::test]
async fn stop_wsl_scope_force_terminates_hung_guard_ignoring_stdin_eof() {
    // `ping.exe` ignores stdin EOF for ~29s, forcing `stop_wsl_scope_with_exit` to escalate to
    // `terminate_process_handle(&self.guard_proc, 1)` after `WSL_GUARD_RELEASE_TIMEOUT`.
    let guard = spawn_monitored_mock_guard(
        system_exe("ping.exe"),
        vec!["-n".to_string(), "30".to_string(), "127.0.0.1".to_string()],
        true,
    );
    let (control, guard_pid, monitor) = (guard.control, guard.pid, guard.monitor);
    assert!(crate::win32::is_pid_alive(guard_pid));

    let started = Instant::now();
    let res = control.stop_wsl_scope_with_exit(0, false).await;
    let elapsed = started.elapsed();

    assert!(
        elapsed >= Duration::from_millis(2_500) && elapsed < Duration::from_secs(12),
        "expected release timeout + forced guard termination, elapsed={elapsed:?}"
    );
    assert_eq!(
        res,
        WslStopResult {
            confirmed: None,
            method: None,
        }
    );
    assert!(
        control.wait_guard_ended(Duration::from_secs(2)).await,
        "forced guard termination must finish monitor"
    );
    monitor
        .join()
        .expect("monitor thread must exit after forced kill");
    assert!(
        !crate::win32::is_pid_alive(guard_pid),
        "hung guard process pid {guard_pid} must be terminated"
    );
    assert!(!control.is_confirmed_stopped());
}
