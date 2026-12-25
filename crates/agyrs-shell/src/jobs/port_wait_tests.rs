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

#[test]
fn unconfirmed_job_listener_keeps_the_other_foreign_owner() {
    let ours = PortOwnerInfo {
        owner_pid: Some(12),
        owned_by_job: Some(true),
    };
    let foreign = PortOwnerInfo {
        owner_pid: Some(34),
        owned_by_job: Some(false),
    };
    assert!(matches!(
        pending_probe(foreign, ours),
        DualProbeStep::Pending { v4: Some(info), v6: None, backoff: false } if info == foreign
    ));
    assert!(matches!(
        pending_probe(ours, foreign),
        DualProbeStep::Pending { v4: None, v6: Some(info), backoff: false } if info == foreign
    ));
}

fn non_listening_job() -> (JobRegistry, Arc<JobRecord>) {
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
    (reg, job)
}

async fn check_listener_release(
    reg: &JobRegistry,
    listener: std::net::TcpListener,
    owner: &Mutex<Option<PortOwnerInfo>>,
    mut first_probe: watch::Receiver<bool>,
    probe: impl Future<Output = ProbeResult>,
) {
    // The fallback reports its first probe only. Observe the state after release directly.
    let observe = async {
        first_probe.changed().await.unwrap();
        let before = *owner.lock();
        drop(listener);
        while owner.lock().is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        before
    };
    let result = tokio::select! {
        _ = probe => panic!("job ended early"),
        result = tokio::time::timeout(Duration::from_secs(5), observe) => result,
    };
    reg.kill_all_jobs().await;
    let before = result.expect("probe still reports a disconnected listener");
    assert_eq!(before.unwrap().owner_pid, Some(std::process::id()));
}

#[tokio::test]
async fn released_foreign_listener_clears_owner_during_the_same_wait() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (reg, job) = non_listening_job();
    let owners = ForeignOwners::default();
    let (tx, rx) = watch::channel(false);
    let probe = probe_dual_stack(&job, port, &owners, tx);
    check_listener_release(&reg, listener, &owners.v4, rx, probe).await;
}

#[tokio::test]
async fn fallback_forgets_disconnected_foreign_listener() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (reg, job) = non_listening_job();
    let last_owner = Mutex::new(None);
    let (tx, rx) = watch::channel(false);
    let probe = probe_single_host_fallback(
        &job,
        "127.0.0.1",
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        port,
        &last_owner,
        (Arc::new(AtomicUsize::new(1)), tx),
    );
    check_listener_release(&reg, listener, &last_owner, rx, probe).await;
}

#[tokio::test]
async fn ignores_foreign_listener_and_times_out_with_owner_diagnostics() {
    let foreign_listener =
        std::net::TcpListener::bind("127.0.0.1:0").expect("bind foreign listener");
    let port = foreign_listener.local_addr().unwrap().port();

    let (reg, job) = non_listening_job();

    let outcome = wait_for_port(
        &job,
        &ReadyPortSpec { port },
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

    let (reg, job) = non_listening_job();

    let outcome = wait_for_port(
        &job,
        &ReadyPortSpec { port },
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
        &ReadyPortSpec { port },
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
        &ReadyPortSpec { port },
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
        &ReadyPortSpec { port: v6_only_port },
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
        &ReadyPortSpec { port: shared_port },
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
