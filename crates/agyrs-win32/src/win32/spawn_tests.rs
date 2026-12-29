use super::*;

#[test]
fn quote_win32_arg_preserves_msys2_triggers_and_backslash_rules() {
    assert_eq!(quote_win32_arg(""), r#""""#);
    assert_eq!(quote_win32_arg("plain"), "plain");
    assert_eq!(quote_win32_arg(r"C:\Program\bin"), r"C:\Program\bin");
    assert_eq!(quote_win32_arg("hello world"), r#""hello world""#);
    assert_eq!(
        quote_win32_arg(r"C:\dir with space\"),
        r#""C:\dir with space\\""#
    );
    assert_eq!(quote_win32_arg(r#"a\"b"#), r#""a\\\"b""#);
    assert_eq!(quote_win32_arg(r#"""#), r#""\"""#);

    // Every MSYS2 build_argv metacharacter triggers quoting.
    for trigger in [
        " ", "\t", "\"", "\r", "\n", "\x0B", "\x0C", "'", "@", "*", "?", "[", "{",
    ] {
        let input = format!("a{trigger}b");
        let quoted = quote_win32_arg(&input);
        assert!(
            quoted.starts_with('"') && quoted.ends_with('"'),
            "trigger {trigger:?} should quote {input:?}, got {quoted:?}"
        );
    }
}

#[test]
fn resolve_working_directory_handles_short_extended_and_long_paths() {
    assert_eq!(resolve_working_directory(Path::new("")), "");
    assert_eq!(
        resolve_working_directory(Path::new(r"C:\short\dir")),
        r"C:\short\dir"
    );

    let already_extended = format!(r"\\?\C:\{}", "a".repeat(260));
    assert_eq!(
        resolve_working_directory(Path::new(&already_extended)),
        already_extended
    );

    let long_nonexistent = format!(r"C:\nonexistent_dir_{}\sub", "x".repeat(250));
    assert_eq!(
        resolve_working_directory(Path::new(&long_nonexistent)),
        format!(r"\\?\{long_nonexistent}")
    );

    let long_unc = format!(r"\\server\share\{}\sub", "y".repeat(250));
    assert_eq!(
        resolve_working_directory(Path::new(&long_unc)),
        format!(r"\\?\UNC\server\share\{}\sub", "y".repeat(250))
    );
}

#[test]
fn build_environment_block_sorts_case_insensitively_and_deduplicates() {
    let env = vec![
        ("zeta".to_string(), "1".to_string()),
        ("Path".to_string(), "old".to_string()),
        ("ALPHA".to_string(), "2".to_string()),
        ("PATH".to_string(), "new".to_string()),
        ("=C:".to_string(), r"C:\work".to_string()),
    ];
    let block = build_environment_block(&env).expect("valid env should encode");
    assert!(block.ends_with(&[0, 0]));
    let decoded = String::from_utf16(&block[..block.len() - 2]).unwrap();
    let items: Vec<&str> = decoded.split('\0').collect();
    assert_eq!(items, vec![r"=C:=C:\work", "ALPHA=2", "PATH=new", "zeta=1"]);

    assert!(build_environment_block(&[("".to_string(), "x".to_string())]).is_err());
    assert!(build_environment_block(&[("=".to_string(), "x".to_string())]).is_err());
    assert!(build_environment_block(&[("A=B".to_string(), "x".to_string())]).is_err());
    assert!(build_environment_block(&[("A\0B".to_string(), "x".to_string())]).is_err());
    assert!(build_environment_block(&[("中文".to_string(), "ok".to_string())]).is_ok());
}

#[test]
fn spawn_process_captures_stdout_stderr_and_stdin() {
    use std::io::{Read, Write};

    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    let cmd_exe = PathBuf::from(&root).join("System32").join("cmd.exe");

    // 1. Separate stdout + stderr, no stdin.
    let spec = SpawnSpec {
        executable: cmd_exe,
        args: vec![
            "/d".to_string(),
            "/c".to_string(),
            "echo hello-out& echo hello-err 1>&2".to_string(),
        ],
        cwd: std::env::temp_dir(),
        env: Vec::new(),
        has_stdin: false,
        merge_stderr: false,
        use_job: true,
    };
    let mut spawned = spawn_process(&spec).expect("spawn cmd should succeed");
    assert!(spawned.stdin.is_none());
    let mut out = String::new();
    let mut err = String::new();
    spawned.stdout.read_to_string(&mut out).unwrap();
    spawned
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut err)
        .unwrap();
    let code = wait_process_handle(&spawned.process_handle).unwrap();
    assert_eq!(code, 0);
    assert!(out.contains("hello-out"), "stdout was: {out:?}");
    assert!(err.contains("hello-err"), "stderr was: {err:?}");

    // 2. Merged stderr + explicit stdin via findstr.
    let findstr = PathBuf::from(&root).join("System32").join("findstr.exe");
    let stdin_spec = SpawnSpec {
        executable: findstr,
        args: vec![".*".to_string()],
        cwd: std::env::temp_dir(),
        env: Vec::new(),
        has_stdin: true,
        merge_stderr: true,
        use_job: true,
    };
    let mut child = spawn_process(&stdin_spec).expect("spawn findstr should succeed");
    assert!(child.stderr.is_none());
    {
        let mut stdin = child.stdin.take().expect("stdin pipe should be present");
        stdin.write_all(b"piped-line\r\n").unwrap();
    }
    let mut echoed = String::new();
    child.stdout.read_to_string(&mut echoed).unwrap();
    assert_eq!(wait_process_handle(&child.process_handle).unwrap(), 0);
    assert!(echoed.contains("piped-line"), "echoed was: {echoed:?}");
}

#[test]
fn managed_launch_requires_explicit_environment_and_reaps_the_tree_on_drop() {
    use crate::win32::{is_same_process_alive, process_creation_time_100ns};
    use std::time::{Duration, Instant};

    let root = std::env::var("SystemRoot").unwrap();
    let mut spec = SpawnSpec {
        executable: PathBuf::from(&root).join("System32").join("cmd.exe"),
        args: vec![
            "/d".into(),
            "/c".into(),
            "findstr.exe".into(),
            "needle".into(),
        ],
        cwd: std::env::temp_dir(),
        env: Vec::new(),
        has_stdin: true,
        merge_stderr: false,
        use_job: true,
    };
    assert_eq!(
        spec.spawn_managed().unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    spec.env.push(("SystemRoot".into(), root));
    spec.use_job = false;
    assert_eq!(
        spec.spawn_managed().unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    spec.use_job = true;
    let mut child = spec.spawn_managed().expect("managed cmd");
    let job = child.job.take().expect("kill-on-close job");
    assert_eq!(job.contains_pid(child.pid), Some(true));
    let deadline = Instant::now() + Duration::from_secs(5);
    let descendant = loop {
        if let Some(pid) = job
            .job_pids()
            .unwrap()
            .into_iter()
            .find(|pid| *pid != child.pid)
            && let Some(created) = process_creation_time_100ns(pid)
        {
            break (pid, created);
        }
        assert!(Instant::now() < deadline, "findstr did not start");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(is_same_process_alive(descendant.0, descendant.1));
    // Leave stdin open. Only closing the job can release both processes.
    drop(job);
    let deadline = Instant::now() + Duration::from_secs(5);
    while child.process_handle.try_wait_process().unwrap().is_none()
        || is_same_process_alive(descendant.0, descendant.1)
    {
        assert!(
            Instant::now() < deadline,
            "managed process outlived its job"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn spawn_waiting_findstr(private_console: bool) -> SpawnedProcess {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    let spec = SpawnSpec {
        executable: PathBuf::from(root).join("System32").join("findstr.exe"),
        args: vec!["needle".into()],
        cwd: std::env::temp_dir(),
        env: Vec::new(),
        has_stdin: true,
        merge_stderr: true,
        use_job: true,
    };
    spec.spawn(private_console).expect("launch findstr")
}

#[test]
fn private_console_allows_graceful_job_stop_with_stdin_still_open() {
    let child = spawn_waiting_findstr(true);
    let job = child.job.as_ref().expect("private console has a job");
    let outcome = job.graceful_stop(5_000).expect("send CTRL_BREAK_EVENT");
    assert_eq!(outcome, crate::win32::StopOutcome::Graceful);
    assert_eq!(job.active_processes().unwrap(), 0);
}

#[test]
fn windowless_spawn_keeps_job_membership_and_notifies_on_natural_exit() {
    let mut child = spawn_waiting_findstr(false);
    let job = child.job.as_ref().expect("windowless launch has a job");
    assert_eq!(job.contains_pid(child.pid), Some(true));
    let other = job.watch_member_exit(std::process::id(), || {}).unwrap();
    assert!(
        other.is_none(),
        "an unrelated process must never be watched"
    );
    let (send, receive) = std::sync::mpsc::channel();
    let _watch = job
        .watch_member_exit(child.pid, move || {
            let _ = send.send(());
        })
        .unwrap()
        .expect("findstr waits for stdin");
    assert!(receive.try_recv().is_err());
    drop(child.stdin.take());
    receive
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("closing stdin lets findstr exit naturally");
    assert_eq!(wait_process_handle(&child.process_handle).unwrap(), 1);
}

#[test]
fn spawn_process_does_not_inherit_unrelated_inheritable_handles() {
    use std::io::Read;

    let (unrelated_read, unrelated_write) = create_pipe_pair().unwrap();
    set_inheritable(&unrelated_write, true).unwrap();

    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    let findstr = PathBuf::from(&root).join("System32").join("findstr.exe");
    let spec = SpawnSpec {
        executable: findstr,
        args: vec![".*".to_string()],
        cwd: std::env::temp_dir(),
        env: Vec::new(),
        has_stdin: true,
        merge_stderr: true,
        use_job: true,
    };
    let mut child = spawn_process(&spec).expect("spawn findstr should succeed");

    // Close parent's copy of the unrelated inheritable write end while child is still alive.
    // If `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` worked, the reader gets immediate EOF instead of hanging.
    drop(unrelated_write);
    let mut reader = unrelated_read.into_file();
    let mut buf = Vec::new();
    let n = reader
        .read_to_end(&mut buf)
        .expect("unrelated pipe should hit EOF");
    assert_eq!(n, 0);

    // Now close child's stdin so findstr exits cleanly.
    drop(child.stdin.take());
    let mut out = Vec::new();
    let _ = child.stdout.read_to_end(&mut out);
    let _ = wait_process_handle(&child.process_handle);
}

#[test]
fn spawn_process_preserves_os_error_code_for_missing_exe_and_cwd() {
    let temp = std::env::temp_dir();
    let missing_exe = temp.join(format!("agyrs-missing-exe-{}.exe", uuid::Uuid::new_v4()));
    let missing_exe_spec = SpawnSpec {
        executable: missing_exe,
        args: Vec::new(),
        cwd: temp.clone(),
        env: Vec::new(),
        has_stdin: false,
        merge_stderr: false,
        use_job: true,
    };
    let exe_err = spawn_process(&missing_exe_spec).expect_err("missing executable must fail");
    assert_eq!(
        exe_err.raw_os_error(),
        Some(2), // ERROR_FILE_NOT_FOUND
        "expected ERROR_FILE_NOT_FOUND (2), got: {exe_err:?}"
    );

    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    let cmd_exe = PathBuf::from(&root).join("System32").join("cmd.exe");
    let missing_cwd = temp.join(format!("agyrs-missing-cwd-{}", uuid::Uuid::new_v4()));
    let missing_cwd_spec = SpawnSpec {
        executable: cmd_exe,
        args: vec!["/d".to_string(), "/c".to_string(), "echo ok".to_string()],
        cwd: missing_cwd,
        env: Vec::new(),
        has_stdin: false,
        merge_stderr: false,
        use_job: true,
    };
    let cwd_err = spawn_process(&missing_cwd_spec).expect_err("missing cwd must fail");
    assert_eq!(
        cwd_err.raw_os_error(),
        Some(267), // ERROR_DIRECTORY
        "expected ERROR_DIRECTORY (267), got: {cwd_err:?}"
    );
}

#[test]
fn spawn_process_concurrent_mixed_outcomes_do_not_leak_pipe_handles() {
    use std::io::Read;
    use std::sync::{Barrier, mpsc};
    use std::time::Duration;

    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    let findstr = PathBuf::from(&root).join("System32").join("findstr.exe");
    let temp = std::env::temp_dir();
    let missing_exe = temp.join(format!(
        "agyrs-concurrent-missing-{}.exe",
        uuid::Uuid::new_v4()
    ));

    const WORKERS: usize = 4;
    const ROUNDS: usize = 2;
    let start_barrier = Barrier::new(WORKERS);

    type PipePair = (OwnedHandle, OwnedHandle);
    type WorkerOutcome = (Vec<SpawnedProcess>, Vec<PipePair>);
    let worker_results: Vec<WorkerOutcome> = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(WORKERS);
        for worker_idx in 0..WORKERS {
            let findstr_ref = &findstr;
            let missing_ref = &missing_exe;
            let temp_ref = &temp;
            let barrier_ref = &start_barrier;
            handles.push(scope.spawn(move || {
                let mut children = Vec::with_capacity(ROUNDS);
                let mut pipes = Vec::with_capacity(ROUNDS);
                barrier_ref.wait();
                for round in 0..ROUNDS {
                    let (pipe_read, pipe_write) = create_pipe_pair().unwrap();
                    set_inheritable(&pipe_write, true).unwrap();
                    pipes.push((pipe_read, pipe_write));

                    let fail_first = (worker_idx + round) % 2 == 0;
                    let run_fail = || {
                        let fail_spec = SpawnSpec {
                            executable: missing_ref.clone(),
                            args: Vec::new(),
                            cwd: temp_ref.clone(),
                            env: Vec::new(),
                            has_stdin: true,
                            merge_stderr: false,
                            use_job: true,
                        };
                        let err = spawn_process(&fail_spec).expect_err("missing exe must fail");
                        assert_eq!(err.raw_os_error(), Some(2));
                    };
                    let run_ok = || {
                        let ok_spec = SpawnSpec {
                            executable: findstr_ref.clone(),
                            args: vec![".*".to_string()],
                            cwd: temp_ref.clone(),
                            env: Vec::new(),
                            has_stdin: true,
                            merge_stderr: false,
                            use_job: true,
                        };
                        spawn_process(&ok_spec).expect("concurrent findstr spawn should succeed")
                    };

                    if fail_first {
                        run_fail();
                        children.push(run_ok());
                    } else {
                        children.push(run_ok());
                        run_fail();
                    }
                }
                (children, pipes)
            }));
        }
        handles
            .into_iter()
            .map(|h| h.join().expect("spawn worker thread panicked"))
            .collect()
    });

    let mut live_children = Vec::with_capacity(WORKERS * ROUNDS);
    let mut temp_readers = Vec::with_capacity(WORKERS * ROUNDS);
    for (children, pipes) in worker_results {
        live_children.extend(children);
        for (pipe_read, pipe_write) in pipes {
            // Close every parent write end while all spawned `findstr` children are still alive.
            drop(pipe_write);
            temp_readers.push(pipe_read.into_file());
        }
    }

    // 1. All temporary inheritable pipe readers must observe immediate EOF within a bounded window.
    let (temp_tx, temp_rx) = mpsc::channel();
    let temp_reader_thread = std::thread::spawn(move || {
        let res = (|| -> io::Result<usize> {
            let mut total = 0usize;
            for mut reader in temp_readers {
                let mut buf = Vec::new();
                total += reader.read_to_end(&mut buf)?;
            }
            Ok(total)
        })();
        let _ = temp_tx.send(res);
    });
    let temp_eof = temp_rx.recv_timeout(Duration::from_secs(5));

    // 2. Closing child[0]'s stdin must let its stdout & stderr reach EOF while sibling children stay alive.
    let mut first_child = live_children.remove(0);
    drop(first_child.stdin.take());
    let mut first_stdout = first_child.stdout;
    let mut first_stderr = first_child
        .stderr
        .take()
        .expect("merge_stderr=false creates stderr");
    let (child0_tx, child0_rx) = mpsc::channel();
    let child0_reader_thread = std::thread::spawn(move || {
        let res = (|| -> io::Result<usize> {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let n_out = first_stdout.read_to_end(&mut out)?;
            let n_err = first_stderr.read_to_end(&mut err)?;
            Ok(n_out + n_err)
        })();
        let _ = child0_tx.send(res);
    });
    let child0_eof = child0_rx.recv_timeout(Duration::from_secs(5));

    // Clean up and reap all child processes before asserting so a failure never leaves orphan handles.
    let _ = terminate_process_handle(&first_child.process_handle, 0);
    let _ = wait_process_handle(&first_child.process_handle);
    for mut child in live_children {
        drop(child.stdin.take());
        let _ = terminate_process_handle(&child.process_handle, 0);
        let _ = wait_process_handle(&child.process_handle);
    }

    let temp_bytes = temp_eof
        .expect("timed out waiting for EOF on temporary inheritable pipes (handle leak)")
        .expect("reading temporary pipes failed");
    assert_eq!(temp_bytes, 0);
    let _ = temp_reader_thread.join();

    let child0_bytes = child0_eof
        .expect("timed out waiting for EOF on child[0] stdio pipes (cross-child handle leak)")
        .expect("reading child[0] stdio failed");
    assert_eq!(child0_bytes, 0);
    let _ = child0_reader_thread.join();
}

#[test]
fn spawn_process_enforces_win32_cmdline_utf16_limit() {
    let temp = std::env::temp_dir();
    let dummy_exe = temp.join(format!("agyrs-limit-{}.exe", uuid::Uuid::new_v4()));
    let exe_display = dummy_exe.to_string_lossy();
    let prefix_units = quote_win32_arg(&exe_display).encode_utf16().count() + 1;
    // CreateProcessW counts the final NUL. Use the OS boundary independently of our constant.
    let exact_arg_units = 32_766 - prefix_units;
    let mut spec = SpawnSpec {
        executable: dummy_exe.clone(),
        args: vec![format!("🚀{}", "a".repeat(exact_arg_units - 2))],
        cwd: temp,
        env: Vec::new(),
        has_stdin: false,
        merge_stderr: false,
        use_job: false,
    };
    assert!(SpawnSpec::win32_command_line_fits(&exe_display, &spec.args));
    let at_limit_err = spawn_process(&spec).expect_err(
        "nonexistent exe at 32766 units should pass preflight and fail in CreateProcessW",
    );
    assert_ne!(at_limit_err.kind(), io::ErrorKind::InvalidInput);

    spec.args[0].push('a');
    assert!(!SpawnSpec::win32_command_line_fits(
        &exe_display,
        &spec.args
    ));
    let over_limit_err =
        spawn_process(&spec).expect_err("32767 UTF-16 code units must be rejected");
    assert_eq!(over_limit_err.kind(), io::ErrorKind::InvalidInput);
    assert!(over_limit_err.to_string().contains("32766"));
}

#[test]
fn spawn_cmd_command_enforces_cmd_exe_cmdline_utf16_limit() {
    let temp = std::env::temp_dir();
    let dummy_cmd = temp.join(format!("agyrs-cmd-limit-{}.exe", uuid::Uuid::new_v4()));
    let cmd_display = dummy_cmd.to_string_lossy();
    let prefix_units = quote_win32_arg(&cmd_display).encode_utf16().count()
        + " /D /S /C \"\"".encode_utf16().count();
    let exact_cmd_units = MAX_CMD_EXE_CMDLINE_UTF16 - prefix_units;

    let at_limit_spec = SpawnSpec {
        executable: dummy_cmd.clone(),
        args: Vec::new(),
        cwd: temp.clone(),
        env: Vec::new(),
        has_stdin: false,
        merge_stderr: false,
        use_job: false,
    };
    let at_limit_err = spawn_cmd_command(&at_limit_spec, &"a".repeat(exact_cmd_units)).expect_err(
        "nonexistent cmd at 8191 units should pass preflight and fail in CreateProcessW",
    );
    assert_ne!(at_limit_err.kind(), io::ErrorKind::InvalidInput);

    let over_dummy_err = spawn_cmd_command(&at_limit_spec, &"a".repeat(exact_cmd_units + 1))
        .expect_err("8192 UTF-16 code units must be rejected");
    assert_eq!(over_dummy_err.kind(), io::ErrorKind::InvalidInput);
    assert!(over_dummy_err.to_string().contains("8191"));

    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    let cmd_exe = PathBuf::from(&root).join("System32").join("cmd.exe");
    let real_spec = SpawnSpec {
        executable: cmd_exe,
        args: Vec::new(),
        cwd: temp,
        env: Vec::new(),
        has_stdin: false,
        merge_stderr: false,
        use_job: false,
    };
    let over_real_err = spawn_cmd_command(&real_spec, &format!("echo {}", "a".repeat(8_192)))
        .expect_err("cmd.exe command exceeding 8191 units must be rejected");
    assert_eq!(over_real_err.kind(), io::ErrorKind::InvalidInput);
}

#[test]
fn spawn_cmd_batch_executes_shim_and_preserves_dangerous_args() {
    use std::io::Read;

    struct TempDirGuard(PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    let cmd_exe = PathBuf::from(&root).join("System32").join("cmd.exe");
    let ps_exe = PathBuf::from(&root)
        .join("System32")
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe");

    let temp_root = TempDirGuard(
        std::env::temp_dir().join(format!("agyrs-batch-test-{}", uuid::Uuid::new_v4())),
    );
    let shim_dir = temp_root.0.join("shim dir;1,2=3");
    std::fs::create_dir_all(&shim_dir).expect("create test shim dir");

    let dump_ps1 = shim_dir.join("dump.ps1");
    let ps1_body = concat!(
        "for ($i = 0; $i -lt $args.Count; $i++) {\r\n",
        "    $b = [Text.Encoding]::UTF8.GetBytes($args[$i])\r\n",
        "    $h = if ($b.Length -eq 0) { \"\" } else { [BitConverter]::ToString($b).Replace(\"-\", \"\") }\r\n",
        "    [Console]::Out.WriteLine(\"ARG[$i]=$h\")\r\n",
        "}\r\n",
    );
    std::fs::write(&dump_ps1, ps1_body).expect("write dump.ps1");

    let shim_cmd = shim_dir.join("run tool.cmd");
    let shim_body = format!(
        "@echo off\r\n\"{}\" -NoProfile -File \"%~dp0dump.ps1\" %*\r\n",
        ps_exe.display()
    );
    std::fs::write(&shim_cmd, shim_body).expect("write run tool.cmd");

    let test_args = vec![
        "plain".to_string(),
        String::new(),
        "hello world".to_string(),
        "tab\targ".to_string(),
        r"C:\dir with space\".to_string(),
        r"C:\plain_trailing\".to_string(),
        r"C:\double_trailing\\".to_string(),
        "100%".to_string(),
        "%%".to_string(),
        "%1".to_string(),
        "%PATH%".to_string(),
        "!PATH!".to_string(),
        "a&echo PWNED".to_string(),
        "a|b<c>d(e)f^g;h,i=j".to_string(),
        r"trail_pct_slash%\".to_string(),
        r"slash_pct\%".to_string(),
        "中文🚀".to_string(),
    ];

    let spec = SpawnSpec {
        executable: cmd_exe.clone(),
        args: test_args.clone(),
        cwd: temp_root.0.clone(),
        env: Vec::new(),
        has_stdin: false,
        merge_stderr: false,
        use_job: true,
    };
    let mut spawned = spawn_cmd_batch(&spec, &shim_cmd).expect("spawn_cmd_batch should succeed");
    let mut out = String::new();
    let mut err = String::new();
    spawned
        .stdout
        .read_to_string(&mut out)
        .expect("read batch stdout");
    spawned
        .stderr
        .take()
        .expect("merge_stderr=false creates stderr")
        .read_to_string(&mut err)
        .expect("read batch stderr");
    let exit_code = wait_process_handle(&spawned.process_handle).expect("wait batch process");
    assert_eq!(exit_code, 0, "stderr was: {err:?}");
    assert!(err.is_empty(), "unexpected stderr: {err:?}");
    assert!(
        !out.contains("PWNED"),
        "command injection occurred: {out:?}"
    );

    let expected_lines: Vec<String> = test_args
        .iter()
        .enumerate()
        .map(|(idx, arg)| {
            let hex: String = arg.as_bytes().iter().map(|b| format!("{b:02X}")).collect();
            format!("ARG[{idx}]={hex}")
        })
        .collect();
    let actual_lines: Vec<&str> = out.lines().collect();
    assert_eq!(actual_lines, expected_lines, "raw stdout was: {out:?}");

    // Verify exit-code propagation & rejection on invalid arg/batch_path.
    let exit_cmd = shim_dir.join("exit42.cmd");
    std::fs::write(&exit_cmd, "@echo off\r\nexit /b 42\r\n").expect("write exit42.cmd");
    let exit_spec = SpawnSpec {
        executable: cmd_exe.clone(),
        args: Vec::new(),
        cwd: temp_root.0.clone(),
        env: Vec::new(),
        has_stdin: false,
        merge_stderr: true,
        use_job: true,
    };
    let mut exit_spawned =
        spawn_cmd_batch(&exit_spec, &exit_cmd).expect("spawn exit42.cmd should succeed");
    let mut dummy_out = Vec::new();
    let _ = exit_spawned.stdout.read_to_end(&mut dummy_out);
    assert_eq!(
        wait_process_handle(&exit_spawned.process_handle).expect("wait exit42"),
        42
    );

    let bad_arg_spec = SpawnSpec {
        executable: cmd_exe,
        args: vec!["bad\"quote".to_string()],
        cwd: temp_root.0.clone(),
        env: Vec::new(),
        has_stdin: false,
        merge_stderr: true,
        use_job: false,
    };
    assert_eq!(
        spawn_cmd_batch(&bad_arg_spec, &exit_cmd)
            .expect_err("quote in batch arg must fail")
            .kind(),
        io::ErrorKind::InvalidInput
    );
}
