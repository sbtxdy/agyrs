//! Dual-stack (`127.0.0.1` + `::1`) loopback TCP port readiness waiter with
//! Windows Job Object / process-tree ownership verification, foreign-listener backoff,
//! and concurrent `abort_on_text` monitoring.

use crate::jobs::registry::JobRecord;
use crate::jobs::service::StreamSelection;
use crate::jobs::text_wait::{
    SearchResume, TextMatch, WaitOptions, drain_buffered_abort, wait_for_abort,
};
use crate::win32::{PortOwnerInfo, lookup_port_owner, probe_loopback_port_owners};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

const CONNECT_TIMEOUT_MS: u64 = 350;
const RETRY_DISCONNECTED_MS: u64 = 50;
const TABLE_POLL_SCHEDULE_MS: [u64; 6] = [2, 4, 8, 12, 16, 25];
const FOREIGN_BACKOFF_MIN_MS: u64 = 50;
const FOREIGN_BACKOFF_MAX_MS: u64 = 200;

/// Specification for waiting on a job-owned loopback TCP listener port.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadyPortSpec {
    pub port: u16,
    #[serde(default)]
    pub abort_on_text: Vec<String>,
    #[serde(default)]
    pub abort_on_error: bool,
    #[serde(default)]
    pub abort_stream: StreamSelection,
    #[serde(default)]
    pub case_insensitive: bool,
}

/// Outcome of waiting for a job-owned loopback TCP listener.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PortWaitOutcome {
    pub wait_reason: &'static str,
    pub port: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owned_by_job: Option<bool>,
    #[serde(rename = "match", skip_serializing_if = "Option::is_none")]
    pub matched: Option<TextMatch>,
    #[serde(flatten)]
    pub search_resume: Option<SearchResume>,
}

impl PortWaitOutcome {
    fn status(wait_reason: &'static str, port: u16) -> Self {
        Self {
            wait_reason,
            port,
            host: None,
            owner_pid: None,
            owned_by_job: None,
            matched: None,
            search_resume: None,
        }
    }

    fn aborted(port: u16, matched: TextMatch, wait_reason: &'static str) -> Self {
        Self {
            matched: Some(matched),
            ..Self::status(wait_reason, port)
        }
    }
}

/// Wait until `job` owns a loopback TCP listener on `spec.port` (checking both `127.0.0.1` and `::1`),
/// while concurrently monitoring `spec.abort_on_text` / `spec.abort_on_error`, process exit, timeout, and cancellation.
pub async fn wait_for_port(
    job: &JobRecord,
    spec: &ReadyPortSpec,
    opts: &WaitOptions,
    cancel: CancellationToken,
) -> PortWaitOutcome {
    if spec.abort_on_text.is_empty() && !spec.abort_on_error {
        return wait_for_port_only(job, spec.port, opts.wait_ms, cancel).await;
    }

    let child_cancel = cancel.child_token();
    let port_fut = wait_for_port_only(job, spec.port, opts.wait_ms, child_cancel.clone());
    let abort_fut = wait_for_abort(
        job,
        &spec.abort_on_text,
        spec.abort_on_error,
        spec.abort_stream,
        spec.case_insensitive,
        opts,
        child_cancel.clone(),
    );
    tokio::pin!(port_fut);
    tokio::pin!(abort_fut);

    enum FirstDone {
        Port(PortWaitOutcome),
        Abort(crate::jobs::text_wait::TextWaitOutcome),
    }

    let first = tokio::select! {
        p = &mut port_fut => FirstDone::Port(p),
        a = &mut abort_fut => FirstDone::Abort(a),
    };

    match first {
        FirstDone::Port(mut port_out) => {
            child_cancel.cancel();
            let abort_out = abort_fut.await;
            if let Some(fail_match) = abort_out.matched {
                return PortWaitOutcome::aborted(spec.port, fail_match, abort_out.wait_reason);
            }
            if matches!(port_out.wait_reason, "timeout" | "cancelled") {
                port_out.search_resume = abort_out.search_resume;
                return port_out;
            }
            if abort_out.wait_reason != "log_truncated"
                && matches!(port_out.wait_reason, "listening" | "exited")
                && let Some((fail_match, reason)) =
                    drain_buffered_abort_after(job, spec, opts, abort_out.search_resume.as_ref())
            {
                return PortWaitOutcome::aborted(spec.port, fail_match, reason);
            }
            port_out
        }
        FirstDone::Abort(abort_out) => {
            if let Some(fail_match) = abort_out.matched {
                child_cancel.cancel();
                let _ = port_fut.await;
                return PortWaitOutcome::aborted(spec.port, fail_match, abort_out.wait_reason);
            }
            let mut port_out = port_fut.await;
            if matches!(port_out.wait_reason, "timeout" | "cancelled") {
                port_out.search_resume = abort_out.search_resume;
                return port_out;
            }
            if abort_out.wait_reason != "log_truncated"
                && matches!(port_out.wait_reason, "listening" | "exited")
                && let Some((fail_match, reason)) =
                    drain_buffered_abort_after(job, spec, opts, abort_out.search_resume.as_ref())
            {
                return PortWaitOutcome::aborted(spec.port, fail_match, reason);
            }
            port_out
        }
    }
}

fn drain_buffered_abort_after(
    job: &JobRecord,
    spec: &ReadyPortSpec,
    opts: &WaitOptions,
    resume: Option<&SearchResume>,
) -> Option<(TextMatch, &'static str)> {
    let drain_opts = WaitOptions {
        offset_bytes: resume.and_then(|sr| sr.offset_bytes).or(opts.offset_bytes),
        stderr_offset_bytes: resume
            .and_then(|sr| sr.stderr_offset_bytes)
            .or(opts.stderr_offset_bytes),
        ..*opts
    };
    drain_buffered_abort(
        job,
        &spec.abort_on_text,
        spec.abort_on_error,
        spec.abort_stream,
        spec.case_insensitive,
        &drain_opts,
    )
}

enum ProbeResult {
    Listening {
        host: &'static str,
        owner: PortOwnerInfo,
    },
    Exited,
}

enum DualProbeStep {
    Listening {
        host: &'static str,
        owner: PortOwnerInfo,
    },
    Foreign(PortOwnerInfo),
    Unbound,
    TableUnavailable,
}

fn verify_and_connect_owned(
    host: &'static str,
    ip: IpAddr,
    port: u16,
    pid: u32,
    job: Option<&crate::win32::CommandJob>,
) -> Option<PortOwnerInfo> {
    let addr = SocketAddr::new(ip, port);
    let stream =
        TcpStream::connect_timeout(&addr, Duration::from_millis(CONNECT_TIMEOUT_MS)).ok()?;
    drop(stream);
    lookup_port_owner(host, port, pid, job).ok()
}

fn probe_dual_stack_once(
    port: u16,
    pid: u32,
    job: Option<&crate::win32::CommandJob>,
) -> DualProbeStep {
    let Ok((v4, v6)) = probe_loopback_port_owners(port, pid, job) else {
        return DualProbeStep::TableUnavailable;
    };

    // Check job-owned listeners first (127.0.0.1 preferred over ::1), confirming real TCP
    // accept readiness with a fast connect now that the kernel table guarantees `LISTEN`.
    let candidates = [
        ("127.0.0.1", IpAddr::V4(Ipv4Addr::LOCALHOST), v4),
        ("::1", IpAddr::V6(Ipv6Addr::LOCALHOST), v6),
    ];
    for (host, ip, info) in candidates {
        if info.owned_by_job == Some(true)
            && let Some(confirmed) = verify_and_connect_owned(host, ip, port, pid, job)
            && confirmed.owned_by_job == Some(true)
        {
            return DualProbeStep::Listening {
                host,
                owner: confirmed,
            };
        }
    }

    // Preserve foreign-listener diagnostics for timeout reporting.
    if v4.owner_pid.is_some() {
        return DualProbeStep::Foreign(v4);
    }
    if v6.owner_pid.is_some() {
        return DualProbeStep::Foreign(v6);
    }
    DualProbeStep::Unbound
}

async fn probe_single_host_fallback(
    job: &JobRecord,
    host: &'static str,
    ip: IpAddr,
    port: u16,
    last_owner: Arc<Mutex<Option<PortOwnerInfo>>>,
    fallback_first: (Arc<AtomicUsize>, watch::Sender<bool>),
) -> ProbeResult {
    let addr = SocketAddr::new(ip, port);
    let mut foreign_backoff_ms = FOREIGN_BACKOFF_MIN_MS;
    let mut reported_first = false;

    loop {
        if !job.is_running() {
            return ProbeResult::Exited;
        }

        let handle = Arc::clone(&job.handle);
        let pid = job.pid();
        let probe_res = tokio::task::spawn_blocking(move || {
            let stream =
                TcpStream::connect_timeout(&addr, Duration::from_millis(CONNECT_TIMEOUT_MS))
                    .ok()?;
            drop(stream);
            lookup_port_owner(host, port, pid, handle.command_job()).ok()
        })
        .await
        .ok()
        .flatten();

        if let Some(owner) = probe_res {
            {
                let mut slot = last_owner.lock();
                *slot = Some(owner);
            }

            if !job.is_running() {
                return ProbeResult::Exited;
            }
            if owner.owned_by_job == Some(true) {
                return ProbeResult::Listening { host, owner };
            }

            if !reported_first {
                reported_first = true;
                if fallback_first.0.fetch_sub(1, Ordering::AcqRel) == 1 {
                    let _ = fallback_first.1.send(true);
                }
            }
            let wait = Duration::from_millis(foreign_backoff_ms);
            foreign_backoff_ms = (foreign_backoff_ms.saturating_mul(2)).min(FOREIGN_BACKOFF_MAX_MS);
            tokio::time::sleep(wait).await;
        } else {
            if !reported_first {
                reported_first = true;
                if fallback_first.0.fetch_sub(1, Ordering::AcqRel) == 1 {
                    let _ = fallback_first.1.send(true);
                }
            }
            foreign_backoff_ms = FOREIGN_BACKOFF_MIN_MS;
            tokio::time::sleep(Duration::from_millis(RETRY_DISCONNECTED_MS)).await;
        }
    }
}

async fn probe_dual_stack(
    job: &JobRecord,
    port: u16,
    last_owner: Arc<Mutex<Option<PortOwnerInfo>>>,
    first_probe_tx: watch::Sender<bool>,
) -> ProbeResult {
    let mut poll_step = 0usize;
    let mut foreign_backoff_ms = FOREIGN_BACKOFF_MIN_MS;

    loop {
        if !job.is_running() {
            return ProbeResult::Exited;
        }

        let handle = Arc::clone(&job.handle);
        let pid = job.pid();
        let step = tokio::task::spawn_blocking(move || {
            probe_dual_stack_once(port, pid, handle.command_job())
        })
        .await
        .unwrap_or(DualProbeStep::TableUnavailable);

        if !job.is_running() {
            return ProbeResult::Exited;
        }

        match step {
            DualProbeStep::Listening { host, owner } => {
                let mut slot = last_owner.lock();
                *slot = Some(owner);
                return ProbeResult::Listening { host, owner };
            }
            DualProbeStep::Foreign(owner) => {
                {
                    let mut slot = last_owner.lock();
                    *slot = Some(owner);
                }
                let _ = first_probe_tx.send(true);
                poll_step = 0;
                let wait = Duration::from_millis(foreign_backoff_ms);
                foreign_backoff_ms =
                    (foreign_backoff_ms.saturating_mul(2)).min(FOREIGN_BACKOFF_MAX_MS);
                tokio::time::sleep(wait).await;
            }
            DualProbeStep::Unbound => {
                let _ = first_probe_tx.send(true);
                foreign_backoff_ms = FOREIGN_BACKOFF_MIN_MS;
                let wait_ms =
                    TABLE_POLL_SCHEDULE_MS[poll_step.min(TABLE_POLL_SCHEDULE_MS.len() - 1)];
                poll_step = poll_step.saturating_add(1);
                tokio::time::sleep(Duration::from_millis(wait_ms)).await;
            }
            DualProbeStep::TableUnavailable => {
                let pending = Arc::new(AtomicUsize::new(2));
                let probe_v4 = probe_single_host_fallback(
                    job,
                    "127.0.0.1",
                    IpAddr::V4(Ipv4Addr::LOCALHOST),
                    port,
                    Arc::clone(&last_owner),
                    (Arc::clone(&pending), first_probe_tx.clone()),
                );
                let probe_v6 = probe_single_host_fallback(
                    job,
                    "::1",
                    IpAddr::V6(Ipv6Addr::LOCALHOST),
                    port,
                    Arc::clone(&last_owner),
                    (pending, first_probe_tx),
                );
                return tokio::select! {
                    biased;
                    res = probe_v4 => res,
                    res = probe_v6 => res,
                };
            }
        }
    }
}

async fn wait_for_port_only(
    job: &JobRecord,
    port: u16,
    wait_ms: u64,
    cancel: CancellationToken,
) -> PortWaitOutcome {
    if cancel.is_cancelled() {
        return PortWaitOutcome::status("cancelled", port);
    }
    if !job.is_running() {
        return PortWaitOutcome::status("exited", port);
    }

    let last_owner: Arc<Mutex<Option<PortOwnerInfo>>> = Arc::new(Mutex::new(None));
    let mut finished_rx = job.subscribe_finished();
    let deadline = Instant::now() + Duration::from_millis(wait_ms);
    let sleep = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline));
    tokio::pin!(sleep);

    let (first_probe_tx, mut first_probe_rx) = watch::channel(false);
    let probe = probe_dual_stack(job, port, Arc::clone(&last_owner), first_probe_tx);
    tokio::pin!(probe);

    let mut timed_out_waiting_probe = false;
    let first_outcome = tokio::select! {
        biased;
        () = cancel.cancelled() => ("cancelled", None, None),
        _ = finished_rx.wait_for(|done| *done) => ("exited", None, None),
        res = &mut probe => match res {
            ProbeResult::Listening { host, owner } => {
                ("listening", Some(host), Some(owner))
            }
            ProbeResult::Exited => ("exited", None, None),
        },
        () = &mut sleep => {
            if *first_probe_rx.borrow() {
                ("timeout", None, None)
            } else {
                timed_out_waiting_probe = true;
                ("timeout", None, None)
            }
        }
    };
    let outcome = if timed_out_waiting_probe {
        tokio::select! {
            biased;
            () = cancel.cancelled() => ("cancelled", None, None),
            _ = finished_rx.wait_for(|done| *done) => ("exited", None, None),
            res = &mut probe => match res {
                ProbeResult::Listening { host, owner } => {
                    ("listening", Some(host), Some(owner))
                }
                ProbeResult::Exited => ("exited", None, None),
            },
            _ = first_probe_rx.wait_for(|done| *done) => ("timeout", None, None),
        }
    } else {
        first_outcome
    };

    let owner_info = outcome.2.or_else(|| *last_owner.lock());

    PortWaitOutcome {
        host: outcome.1.map(str::to_string),
        owner_pid: owner_info.and_then(|o| o.owner_pid),
        owned_by_job: owner_info.and_then(|o| o.owned_by_job),
        ..PortWaitOutcome::status(outcome.0, port)
    }
}

#[cfg(test)]
mod buffered_abort_tests {
    use super::*;
    use crate::exec::{ProcessHandle, ProcessHandleArgs, Runtime};
    use crate::jobs::registry::{
        AuditTarget, JobMode, JobRegistration, JobRegistry, RegistryLimits,
    };
    use crate::output::StreamEncoding;
    use crate::win32::{SpawnSpec, spawn_process};

    fn spawn_bg_job(
        reg: &JobRegistry,
        executable: std::path::PathBuf,
        args: Vec<String>,
        command: &str,
        timeout_ms: u64,
    ) -> Arc<JobRecord> {
        let cwd = std::env::temp_dir();
        let spawned = spawn_process(&SpawnSpec {
            executable,
            args,
            cwd: cwd.clone(),
            env: Vec::new(),
            has_stdin: false,
            merge_stderr: false,
            use_job: true,
        })
        .expect("spawn test process");
        let handle = ProcessHandle::from_spawned(ProcessHandleArgs {
            spawned,
            runtime: Runtime::Pwsh,
            cwd: cwd.clone(),
            merge_stderr: false,
            stdout_encoding: StreamEncoding::Auto,
            stderr_encoding: StreamEncoding::Auto,
            strip_ansi: true,
            spill_dir: None,
            stdout_tap: None,
            stderr_tap: None,
            stdin_bytes: None,
            temp_script: None,
            runtime_secret_values: Arc::default(),
        })
        .expect("wrap handle");
        reg.register_job(JobRegistration {
            mode: JobMode::Background,
            audit_id: None,
            runtime: Runtime::Pwsh,
            command: command.to_string(),
            cwd: cwd.display().to_string(),
            handle,
            requested_timeout_ms: timeout_ms,
            queued_ms: 0,
            warnings: Vec::new(),
            spawn_error: None,
        })
        .expect("register job")
    }

    #[tokio::test]
    async fn listening_port_drains_buffered_abort_on_text_deterministically() {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let ps_exe = crate::env::system_tool(&[r"WindowsPowerShell\v1.0\powershell.exe"]);
        if !ps_exe.is_file() {
            let _ = crate::shared::require_env_test(
                "listening_port_drains_buffered_abort_on_text_deterministically: Windows PowerShell unavailable",
            );
            return;
        }
        // Emit >300 KiB single line ending in FATAL_PORT_ABORT and immediately bind the port.
        // Multiple 64 KiB pages force abort_fut to yield while port_fut observes listening first.
        let script = format!(
            "[Console]::Out.Write(('x' * 300000) + \"FATAL_PORT_ABORT`n\"); [Console]::Out.Flush(); \
             $l = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, {port}); \
             $l.Start(); Start-Sleep -Seconds 15; $l.Stop()"
        );
        let reg = JobRegistry::with_limits(RegistryLimits {
            audit_target: AuditTarget::Disabled,
            ..RegistryLimits::default()
        });
        let job = spawn_bg_job(
            &reg,
            ps_exe,
            vec![
                "-NoProfile".to_string(),
                "-NonInteractive".to_string(),
                "-Command".to_string(),
                script,
            ],
            "port buffered abort test",
            0,
        );

        // Wait until BOTH the port is accepting connections AND all >300 KiB stdout bytes are buffered.
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
        let ready_deadline = Instant::now() + Duration::from_secs(10);
        let mut listening = false;
        while Instant::now() < ready_deadline {
            if !listening && TcpStream::connect_timeout(&addr, Duration::from_millis(100)).is_ok() {
                listening = true;
            }
            if listening && job.handle.stdout().readable_bytes() >= 300_016 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(listening, "child listener did not bind in time");
        assert!(
            job.handle.stdout().readable_bytes() >= 300_016,
            "expected >300 KiB buffered stdout, got {}",
            job.handle.stdout().readable_bytes()
        );

        let spec = ReadyPortSpec {
            port,
            abort_on_text: vec!["FATAL_PORT_ABORT".to_string()],
            abort_on_error: false,
            abort_stream: StreamSelection::Both,
            case_insensitive: false,
        };
        let opts = WaitOptions {
            wait_ms: 5_000,
            ..WaitOptions::default()
        };
        for _ in 0..5 {
            let outcome = wait_for_port(&job, &spec, &opts, CancellationToken::new()).await;
            assert_eq!(
                outcome.wait_reason, "aborted_on_text",
                "listening must not swallow buffered abort_on_text: {outcome:?}"
            );
            let m = outcome.matched.expect("abort match");
            assert_eq!(m.stream, "stdout");
            assert_eq!(m.text, "FATAL_PORT_ABORT");
        }

        // Also verify pre-buffered stderr abort when port is already listening.
        job.handle.stderr().push(b"FATAL_STDERR_BIND\n");
        let stderr_spec = ReadyPortSpec {
            port,
            abort_on_text: vec!["FATAL_STDERR_BIND".to_string()],
            abort_on_error: false,
            abort_stream: StreamSelection::Stderr,
            case_insensitive: false,
        };
        let drain_hit = drain_buffered_abort_after(&job, &stderr_spec, &opts, None);
        assert_eq!(
            drain_hit.as_ref().map(|(m, _)| m.text.as_str()),
            Some("FATAL_STDERR_BIND")
        );
        let outcome2 = wait_for_port(&job, &stderr_spec, &opts, CancellationToken::new()).await;
        assert_eq!(outcome2.wait_reason, "aborted_on_text");
        assert_eq!(outcome2.matched.unwrap().stream, "stderr");

        reg.kill_all_jobs().await;
    }

    #[tokio::test]
    async fn port_wait_waits_for_job_finalization_on_fast_crash() {
        use crate::jobs::registry::JobStatus;
        use crate::jobs::service::{PayloadRenderOptions, job_payload};

        let cmd_exe = crate::env::system_tool(&["cmd.exe"]);
        assert!(cmd_exe.is_file(), "cmd.exe must exist");
        let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("bind probe port");
        let port = probe.local_addr().expect("local addr").port();
        drop(probe);

        let reg = JobRegistry::with_limits(RegistryLimits {
            audit_target: AuditTarget::Disabled,
            ..RegistryLimits::default()
        });
        for attempt in 0..3 {
            let job = spawn_bg_job(
                &reg,
                cmd_exe.clone(),
                vec![
                    "/d".into(),
                    "/c".into(),
                    format!("echo CRASH_STDERR_LINE_{attempt} 1>&2 & exit /b 42"),
                ],
                "fast crash",
                10_000,
            );

            let spec = ReadyPortSpec {
                port,
                abort_on_text: Vec::new(),
                abort_on_error: false,
                abort_stream: StreamSelection::Both,
                case_insensitive: false,
            };
            let outcome = wait_for_port(
                &job,
                &spec,
                &WaitOptions {
                    wait_ms: 5_000,
                    ..WaitOptions::default()
                },
                CancellationToken::new(),
            )
            .await;
            assert_eq!(outcome.wait_reason, "exited", "attempt={attempt}");
            assert!(!job.is_running(), "job must be finalized before exited");
            assert_eq!(job.state_snapshot().status, JobStatus::Exited);
            assert_eq!(job.exit_code(), Some(42));
            let payload = job_payload(&job, &PayloadRenderOptions::default());
            assert_eq!(payload["still_running"], false);
            assert_eq!(payload["exit_code"], 42);
            assert!(
                payload["stderr"]
                    .as_str()
                    .unwrap_or("")
                    .contains(&format!("CRASH_STDERR_LINE_{attempt}")),
                "fast crash stderr must be drained before port_wait returns: {payload:?}"
            );
        }
        reg.kill_all_jobs().await;
    }
}

#[cfg(test)]
#[path = "port_wait_tests.rs"]
mod tests;
