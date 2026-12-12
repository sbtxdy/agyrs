use super::*;
use crate::exec::{ProcessHandle, ProcessHandleArgs, Runtime};
use crate::jobs::registry::{AuditTarget, JobMode, JobRegistration, JobRegistry, RegistryLimits};
use crate::output::StreamEncoding;
use crate::win32::{SpawnSpec, spawn_process};

use crate::jobs::service::test_support::system_exe;

fn register_spawned(reg: &JobRegistry, spec: SpawnSpec, runtime: Runtime) -> Arc<JobRecord> {
    let spawned = spawn_process(&spec).expect("spawn should succeed");
    let handle = ProcessHandle::from_spawned(ProcessHandleArgs {
        spawned,
        runtime,
        cwd: spec.cwd,
        merge_stderr: spec.merge_stderr,
        stdout_encoding: StreamEncoding::Auto,
        stderr_encoding: StreamEncoding::Auto,
        strip_ansi: true,
        spill_dir: None,
        stdout_tap: None,
        stderr_tap: None,
        stdin_bytes: None,
        temp_script: None,
    })
    .unwrap();
    reg.register_job(JobRegistration {
        mode: JobMode::Background,
        audit_id: None,
        runtime,
        command: "port test".to_string(),
        cwd: r"C:\Temp".to_string(),
        handle,
        requested_timeout_ms: 0,
        queued_ms: 0,
        warnings: Vec::new(),
        spawn_error: None,
    })
    .unwrap()
}

#[tokio::test]
async fn ignores_foreign_listener_and_times_out_with_owner_diagnostics() {
    let foreign_listener =
        std::net::TcpListener::bind("127.0.0.1:0").expect("bind foreign listener");
    let port = foreign_listener.local_addr().unwrap().port();

    let reg = JobRegistry::with_limits(RegistryLimits {
        audit_target: AuditTarget::Disabled,
        ..RegistryLimits::default()
    });
    let job = register_spawned(
        &reg,
        SpawnSpec {
            executable: system_exe("ping.exe"),
            args: vec!["-n".to_string(), "30".to_string(), "127.0.0.1".to_string()],
            cwd: std::env::temp_dir(),
            env: Vec::new(),
            has_stdin: false,
            merge_stderr: true,
            use_job: true,
        },
        Runtime::Bash,
    );

    let outcome = wait_for_port(
        &job,
        &ReadyPortSpec {
            port,
            abort_on_text: Vec::new(),
            abort_on_error: false,
            abort_stream: StreamSelection::Both,
            case_insensitive: false,
        },
        &WaitOptions {
            wait_ms: 300,
            ..WaitOptions::default()
        },
        CancellationToken::new(),
    )
    .await;

    assert_eq!(
        outcome.wait_reason, "timeout",
        "foreign listener must NOT trigger listening: {outcome:?}"
    );
    assert_eq!(outcome.port, port);
    assert_eq!(outcome.owner_pid, Some(std::process::id()));
    assert_eq!(outcome.owned_by_job, Some(false));

    reg.kill_all_jobs().await;
    drop(foreign_listener);
}

#[tokio::test]
async fn short_wait_ms_completes_first_probe_for_foreign_owner_diagnostics() {
    let foreign_listener =
        std::net::TcpListener::bind("127.0.0.1:0").expect("bind foreign listener");
    let port = foreign_listener.local_addr().unwrap().port();

    let reg = JobRegistry::with_limits(RegistryLimits {
        audit_target: AuditTarget::Disabled,
        ..RegistryLimits::default()
    });
    let job = register_spawned(
        &reg,
        SpawnSpec {
            executable: system_exe("ping.exe"),
            args: vec!["-n".to_string(), "30".to_string(), "127.0.0.1".to_string()],
            cwd: std::env::temp_dir(),
            env: Vec::new(),
            has_stdin: false,
            merge_stderr: true,
            use_job: true,
        },
        Runtime::Bash,
    );

    let outcome = wait_for_port(
        &job,
        &ReadyPortSpec {
            port,
            abort_on_text: Vec::new(),
            abort_on_error: false,
            abort_stream: StreamSelection::Both,
            case_insensitive: false,
        },
        &WaitOptions {
            wait_ms: 1,
            ..WaitOptions::default()
        },
        CancellationToken::new(),
    )
    .await;

    assert_eq!(outcome.wait_reason, "timeout", "outcome={outcome:?}");
    assert_eq!(outcome.port, port);
    assert_eq!(outcome.owner_pid, Some(std::process::id()));
    assert_eq!(outcome.owned_by_job, Some(false));

    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let cancel_out = wait_for_port(
        &job,
        &ReadyPortSpec {
            port,
            abort_on_text: Vec::new(),
            abort_on_error: false,
            abort_stream: StreamSelection::Both,
            case_insensitive: false,
        },
        &WaitOptions {
            wait_ms: 1,
            ..WaitOptions::default()
        },
        cancelled,
    )
    .await;
    assert_eq!(cancel_out.wait_reason, "cancelled");

    reg.kill_all_jobs().await;
    drop(foreign_listener);
}

#[tokio::test]
async fn detects_owned_tcp_listener_inside_command_job() {
    // Reserve a free ephemeral port, release it immediately, then let a child PowerShell
    // process inside the CommandJob bind that exact port.
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);

    let ps_exe = system_exe(r"WindowsPowerShell\v1.0\powershell.exe");
    if !ps_exe.is_file() {
        let _ = crate::shared::require_env_test(
            "detects_owned_tcp_listener_inside_command_job: Windows PowerShell unavailable",
        );
        return;
    }
    let script = format!(
        "$l = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, {port}); \
         $l.Start(); Start-Sleep -Seconds 15; $l.Stop()"
    );

    let reg = JobRegistry::with_limits(RegistryLimits {
        audit_target: AuditTarget::Disabled,
        ..RegistryLimits::default()
    });
    let job = register_spawned(
        &reg,
        SpawnSpec {
            executable: ps_exe,
            args: vec![
                "-NoProfile".to_string(),
                "-NonInteractive".to_string(),
                "-Command".to_string(),
                script,
            ],
            cwd: std::env::temp_dir(),
            env: Vec::new(),
            has_stdin: false,
            merge_stderr: true,
            use_job: true,
        },
        Runtime::Pwsh,
    );

    let outcome = wait_for_port(
        &job,
        &ReadyPortSpec {
            port,
            abort_on_text: vec!["Exception".to_string()],
            abort_on_error: false,
            abort_stream: StreamSelection::Both,
            case_insensitive: true,
        },
        &WaitOptions {
            wait_ms: 8_000,
            ..WaitOptions::default()
        },
        CancellationToken::new(),
    )
    .await;

    assert_eq!(
        outcome.wait_reason, "listening",
        "unexpected outcome: {outcome:?}"
    );
    assert_eq!(outcome.host.as_deref(), Some("127.0.0.1"));
    assert_eq!(outcome.port, port);
    assert_eq!(outcome.owned_by_job, Some(true));
    assert!(outcome.owner_pid.is_some());

    reg.kill_all_jobs().await;
}

#[tokio::test]
async fn port_wait_aborts_immediately_on_abort_on_text() {
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let unused_port = probe.local_addr().unwrap().port();
    drop(probe);

    let reg = JobRegistry::with_limits(RegistryLimits {
        audit_target: AuditTarget::Disabled,
        ..RegistryLimits::default()
    });
    let job = register_spawned(
        &reg,
        SpawnSpec {
            executable: system_exe("cmd.exe"),
            args: vec![
                "/d".to_string(),
                "/c".to_string(),
                "echo EADDRINUSE 1>&2 & ping -n 20 127.0.0.1 >nul".to_string(),
            ],
            cwd: std::env::temp_dir(),
            env: Vec::new(),
            has_stdin: false,
            merge_stderr: false,
            use_job: true,
        },
        Runtime::Bash,
    );

    let outcome = wait_for_port(
        &job,
        &ReadyPortSpec {
            port: unused_port,
            abort_on_text: vec!["EADDRINUSE".to_string()],
            abort_on_error: false,
            abort_stream: StreamSelection::Stderr,
            case_insensitive: false,
        },
        &WaitOptions {
            wait_ms: 5_000,
            ..WaitOptions::default()
        },
        CancellationToken::new(),
    )
    .await;

    assert_eq!(outcome.wait_reason, "aborted_on_text");
    assert_eq!(outcome.port, unused_port);
    let m = outcome.matched.expect("abort match");
    assert_eq!(m.stream, "stderr");
    assert_eq!(m.text, "EADDRINUSE");

    reg.kill_all_jobs().await;
}

#[tokio::test]
async fn verifies_ipv6_loopback_ownership_alone_and_alongside_foreign_ipv4_listener() {
    // Skip cleanly if this host cannot bind IPv6 loopback or lacks Windows PowerShell.
    let Ok(v6_probe) = std::net::TcpListener::bind("[::1]:0") else {
        let _ = crate::shared::require_env_test(
            "verifies_ipv6_loopback_ownership_alone_and_alongside_foreign_ipv4_listener: IPv6 loopback [::1] unavailable",
        );
        return;
    };
    let v6_only_port = v6_probe.local_addr().unwrap().port();
    drop(v6_probe);

    let ps_exe = system_exe(r"WindowsPowerShell\v1.0\powershell.exe");
    if !ps_exe.is_file() {
        let _ = crate::shared::require_env_test(
            "verifies_ipv6_loopback_ownership_alone_and_alongside_foreign_ipv4_listener: Windows PowerShell unavailable",
        );
        return;
    }

    let reg = JobRegistry::with_limits(RegistryLimits {
        audit_target: AuditTarget::Disabled,
        ..RegistryLimits::default()
    });

    // 1. Standalone `::1` job-owned listener.
    let script_v6 = format!(
        "$l = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::IPv6Loopback, {v6_only_port}); \
         $l.Start(); Start-Sleep -Seconds 15; $l.Stop()"
    );
    let job_v6 = register_spawned(
        &reg,
        SpawnSpec {
            executable: ps_exe.clone(),
            args: vec![
                "-NoProfile".to_string(),
                "-NonInteractive".to_string(),
                "-Command".to_string(),
                script_v6,
            ],
            cwd: std::env::temp_dir(),
            env: Vec::new(),
            has_stdin: false,
            merge_stderr: true,
            use_job: true,
        },
        Runtime::Pwsh,
    );

    let out_v6 = wait_for_port(
        &job_v6,
        &ReadyPortSpec {
            port: v6_only_port,
            abort_on_text: vec!["Exception".to_string()],
            abort_on_error: false,
            abort_stream: StreamSelection::Both,
            case_insensitive: true,
        },
        &WaitOptions {
            wait_ms: 8_000,
            ..WaitOptions::default()
        },
        CancellationToken::new(),
    )
    .await;
    assert_eq!(
        out_v6.wait_reason, "listening",
        "unexpected ::1 outcome: {out_v6:?}"
    );
    assert_eq!(out_v6.host.as_deref(), Some("::1"));
    assert_eq!(out_v6.port, v6_only_port);
    assert_eq!(out_v6.owned_by_job, Some(true));
    assert!(out_v6.owner_pid.is_some());

    // 2. Foreign `127.0.0.1` listener (held by this test process) coexisting with job-owned `::1`
    //    listener on the exact same port: must NOT false-match 127.0.0.1 and must resolve via `::1`.
    let mut pair = None;
    for _ in 0..32 {
        let v4 = std::net::TcpListener::bind("127.0.0.1:0")
            .expect("bind 127.0.0.1 ephemeral port for dual-stack ownership test");
        let port = v4.local_addr().unwrap().port();
        if let Ok(v6_check) =
            std::net::TcpListener::bind(SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port))
        {
            drop(v6_check);
            pair = Some((v4, port));
            break;
        }
    }
    let (foreign_v4, shared_port) =
        pair.expect("must allocate a free port bindable on both 127.0.0.1 and [::1]");
    let script_dual = format!(
        "$l = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::IPv6Loopback, {shared_port}); \
         $l.Start(); Start-Sleep -Seconds 15; $l.Stop()"
    );
    let job_dual = register_spawned(
        &reg,
        SpawnSpec {
            executable: ps_exe,
            args: vec![
                "-NoProfile".to_string(),
                "-NonInteractive".to_string(),
                "-Command".to_string(),
                script_dual,
            ],
            cwd: std::env::temp_dir(),
            env: Vec::new(),
            has_stdin: false,
            merge_stderr: true,
            use_job: true,
        },
        Runtime::Pwsh,
    );

    let out_dual = wait_for_port(
        &job_dual,
        &ReadyPortSpec {
            port: shared_port,
            abort_on_text: vec!["Exception".to_string()],
            abort_on_error: false,
            abort_stream: StreamSelection::Both,
            case_insensitive: true,
        },
        &WaitOptions {
            wait_ms: 8_000,
            ..WaitOptions::default()
        },
        CancellationToken::new(),
    )
    .await;
    assert_eq!(
        out_dual.wait_reason, "listening",
        "expected ::1 job listener to win despite foreign 127.0.0.1 listener: {out_dual:?}"
    );
    assert_eq!(out_dual.host.as_deref(), Some("::1"));
    assert_eq!(out_dual.port, shared_port);
    assert_eq!(out_dual.owned_by_job, Some(true));
    assert!(out_dual.owner_pid.is_some());
    assert_ne!(out_dual.owner_pid, Some(std::process::id()));

    drop(foreign_v4);

    reg.kill_all_jobs().await;
}

#[tokio::test]
async fn exited_branch_drains_large_buffered_output_to_catch_trailing_abort_on_text() {
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let unused_port = probe.local_addr().unwrap().port();
    drop(probe);

    let ps_exe = system_exe(r"WindowsPowerShell\v1.0\powershell.exe");
    if !ps_exe.is_file() {
        let _ = crate::shared::require_env_test(
            "exited_branch_drains_large_buffered_output_to_catch_trailing_abort_on_text: Windows PowerShell unavailable",
        );
        return;
    }

    let reg = JobRegistry::with_limits(RegistryLimits {
        audit_target: AuditTarget::Disabled,
        ..RegistryLimits::default()
    });
    // Emit >300 KiB followed by `FATAL_EXIT_ABORT` and immediately `exit 1`.
    let script = "[Console]::Out.Write(('x' * 320000) + 'FATAL_EXIT_ABORT' + [char]10); \
                  [Console]::Out.Flush(); exit 1";
    let job = register_spawned(
        &reg,
        SpawnSpec {
            executable: ps_exe,
            args: vec![
                "-NoProfile".to_string(),
                "-NonInteractive".to_string(),
                "-Command".to_string(),
                script.to_string(),
            ],
            cwd: std::env::temp_dir(),
            env: Vec::new(),
            has_stdin: false,
            merge_stderr: false,
            use_job: true,
        },
        Runtime::Pwsh,
    );

    let spec = ReadyPortSpec {
        port: unused_port,
        abort_on_text: vec!["FATAL_EXIT_ABORT".to_string()],
        abort_on_error: false,
        abort_stream: StreamSelection::Both,
        case_insensitive: false,
    };
    let opts = WaitOptions {
        wait_ms: 8_000,
        ..WaitOptions::default()
    };

    // 1. Live race while process writes >300 KiB and exits 1.
    let live_out = wait_for_port(&job, &spec, &opts, CancellationToken::new()).await;
    assert_eq!(
        live_out.wait_reason, "aborted_on_text",
        "exited process with trailing FATAL must abort instead of returning plain exited: {live_out:?}"
    );
    let live_match = live_out.matched.expect("live abort match");
    assert_eq!(live_match.stream, "stdout");
    assert_eq!(live_match.text, "FATAL_EXIT_ABORT");

    // 2. Deterministic post-exit race: `wait_for_port_only` returns `"exited"` on first poll while
    //    `wait_for_abort_literals` yields across 64 KiB pages, forcing `drain_buffered_abort_after`.
    job.wait_finished().await;
    assert_eq!(job.exit_code(), Some(1));
    assert!(
        job.handle.stdout().readable_bytes() >= 320_016,
        "expected >= 320 KiB buffered stdout, got {}",
        job.handle.stdout().readable_bytes()
    );
    for _ in 0..3 {
        let post_out = wait_for_port(&job, &spec, &opts, CancellationToken::new()).await;
        assert_eq!(
            post_out.wait_reason, "aborted_on_text",
            "post-exit drain must catch buffered abort_on_text: {post_out:?}"
        );
        let m = post_out.matched.expect("post-exit abort match");
        assert_eq!(m.stream, "stdout");
        assert_eq!(m.text, "FATAL_EXIT_ABORT");
    }

    reg.kill_all_jobs().await;
}

const SPLIT_MARKER: &str = "FATAL_AFTER_RESUME";

proptest::proptest! {
    #![proptest_config(proptest::test_runner::Config::with_cases(8))]

    #[test]
    fn port_abort_resumes_split_marker_on_both_streams(
        split in 1usize..SPLIT_MARKER.len(),
        prefix in "[a-z]{32,96}",
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(check_split_abort(split, &prefix));
    }
}

async fn check_split_abort(split: usize, prefix: &str) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let reg = JobRegistry::with_limits(RegistryLimits {
        audit_target: AuditTarget::Disabled,
        ..RegistryLimits::default()
    });
    // Keep the process quiet so its own output cannot interleave with the split marker.
    let job = register_spawned(
        &reg,
        SpawnSpec {
            executable: system_exe("cmd.exe"),
            args: vec!["/d".into(), "/c".into(), "ping -n 30 127.0.0.1 >nul".into()],
            cwd: std::env::temp_dir(),
            env: Vec::new(),
            has_stdin: false,
            merge_stderr: false,
            use_job: true,
        },
        Runtime::Bash,
    );
    let marker = SPLIT_MARKER;
    let spec = ReadyPortSpec {
        port: listener.local_addr().unwrap().port(),
        abort_on_text: vec![marker.into()],
        abort_on_error: false,
        abort_stream: StreamSelection::Both,
        case_insensitive: false,
    };
    let stdout = job.handle.stdout();
    let stderr = job.handle.stderr();
    for (stream, channel) in [("stdout", stdout), ("stderr", stderr)] {
        for reason in ["timeout", "cancelled"] {
            let mut opts = WaitOptions {
                offset_bytes: Some(stdout.readable_bytes()),
                stderr_offset_bytes: Some(stderr.readable_bytes()),
                wait_ms: if reason == "timeout" { 0 } else { 2_000 },
                ..WaitOptions::default()
            };
            let start = channel.readable_bytes();
            let line = format!("{prefix} {marker}: bind failed\n");
            let at = line.find(marker).unwrap();
            let (before, after) = line.split_at(at + split);
            channel.push(before.as_bytes());
            let cancel = CancellationToken::new();
            let (first, ()) = tokio::join!(
                biased;
                wait_for_port(&job, &spec, &opts, cancel.clone()),
                async {
                    if reason == "cancelled" {
                        cancel.cancel();
                    }
                }
            );
            assert_eq!(first.wait_reason, reason);
            let resume = first.search_resume.expect("missing resume cursors");
            let out = resume.offset_bytes.unwrap();
            let err = resume.stderr_offset_bytes.unwrap();
            let cursor = if stream == "stdout" { out } else { err };
            assert!(cursor > start && cursor <= start + at as u64);
            opts.offset_bytes = Some(out);
            opts.stderr_offset_bytes = Some(err);
            opts.wait_ms = 500;
            channel.push(after.as_bytes());
            let resumed = wait_for_port(&job, &spec, &opts, CancellationToken::new()).await;
            assert_eq!(resumed.wait_reason, "aborted_on_text");
            let hit = resumed.matched.unwrap();
            assert_eq!(hit.stream, stream);
            assert_eq!(hit.text, marker);
            assert_eq!(hit.next_offset, start + (at + marker.len()) as u64);
        }
    }
    reg.kill_all_jobs().await;
}

#[tokio::test]
async fn first_done_abort_timeout_race_preserves_search_resume_and_allows_resumed_abort() {
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let unused_port = probe.local_addr().unwrap().port();
    drop(probe);

    let reg = JobRegistry::with_limits(RegistryLimits {
        audit_target: AuditTarget::Disabled,
        ..RegistryLimits::default()
    });
    let job = register_spawned(
        &reg,
        SpawnSpec {
            executable: system_exe("ping.exe"),
            args: vec!["-n".to_string(), "30".to_string(), "127.0.0.1".to_string()],
            cwd: std::env::temp_dir(),
            env: Vec::new(),
            has_stdin: false,
            merge_stderr: false,
            use_job: true,
        },
        Runtime::Bash,
    );

    let out_seed = "startup-ok-line-0123456789\n".repeat(12);
    let err_seed = "stderr-ok-line-0123456789\n".repeat(8);
    job.handle.stdout().push(out_seed.as_bytes());
    job.handle.stderr().push(err_seed.as_bytes());
    let stdout_len = job.handle.stdout().readable_bytes();
    let stderr_len = job.handle.stderr().readable_bytes();

    let spec = ReadyPortSpec {
        port: unused_port,
        abort_on_text: vec!["FATAL_AFTER_RESUME".to_string()],
        abort_on_error: false,
        abort_stream: StreamSelection::Both,
        case_insensitive: false,
    };

    // 1. Zero-budget boundary timeout (`abort_fut` finishes with timeout on first scan while
    //    `port_fut` settles on its timer/probes) + short concurrent timeout window.
    let mut last_resume = None;
    for wait_ms in [0u64, 60u64] {
        let out = wait_for_port(
            &job,
            &spec,
            &WaitOptions {
                wait_ms,
                ..WaitOptions::default()
            },
            CancellationToken::new(),
        )
        .await;
        assert_eq!(
            out.wait_reason, "timeout",
            "wait_ms={wait_ms} outcome={out:?}"
        );
        assert!(out.matched.is_none());
        let sr = out
            .search_resume
            .expect("timeout with abort_on_text must preserve search_resume");
        let cur_stdout_len = job.handle.stdout().readable_bytes();
        let cur_stderr_len = job.handle.stderr().readable_bytes();
        assert!(
            sr.offset_bytes
                .is_some_and(|off| off > 0 && off <= cur_stdout_len),
            "unexpected stdout resume offset: {sr:?} (stdout_len={cur_stdout_len}, initial={stdout_len})"
        );
        assert!(
            sr.stderr_offset_bytes
                .is_some_and(|off| off > 0 && off <= cur_stderr_len),
            "unexpected stderr resume offset: {sr:?} (stderr_len={cur_stderr_len}, initial={stderr_len})"
        );
        last_resume = Some(sr);
    }

    // 2. Pre-cancelled token preserves search_resume cleanly without hanging.
    let pre_cancel = CancellationToken::new();
    pre_cancel.cancel();
    let cancelled = wait_for_port(
        &job,
        &spec,
        &WaitOptions {
            wait_ms: 2_000,
            ..WaitOptions::default()
        },
        pre_cancel,
    )
    .await;
    assert_eq!(cancelled.wait_reason, "cancelled");
    assert!(cancelled.search_resume.is_some());

    // 3. Resuming from the preserved `search_resume` catches a newly arrived abort marker.
    let sr = last_resume.unwrap();
    job.handle.stdout().push(b"FATAL_AFTER_RESUME\n");
    let resumed = wait_for_port(
        &job,
        &spec,
        &WaitOptions {
            offset_bytes: sr.offset_bytes,
            stderr_offset_bytes: sr.stderr_offset_bytes,
            wait_ms: 2_000,
            ..WaitOptions::default()
        },
        CancellationToken::new(),
    )
    .await;
    assert_eq!(resumed.wait_reason, "aborted_on_text");
    let m = resumed.matched.expect("resumed abort match");
    assert_eq!(m.stream, "stdout");
    assert_eq!(m.text, "FATAL_AFTER_RESUME");

    reg.kill_all_jobs().await;
}
