use super::*;
use crate::jobs::service::test_support::{spawn_test_handle, system_exe};
use crate::output::{ChannelConfig, StreamEncoding};
use std::fs;

fn spawn_cmd_handle(cmd_line: &str, spill_dir: Option<PathBuf>) -> Arc<ProcessHandle> {
    spawn_test_handle(
        system_exe("cmd.exe"),
        vec!["/d".to_string(), "/c".to_string(), cmd_line.to_string()],
        false,
        spill_dir,
    )
}

fn spawn_ping_handle(seconds: u32) -> Arc<ProcessHandle> {
    spawn_test_handle(
        system_exe("ping.exe"),
        vec![
            "-n".to_string(),
            seconds.to_string(),
            "127.0.0.1".to_string(),
        ],
        true,
        None,
    )
}

fn test_limits(max_retained_jobs: usize, max_spill: u64) -> RegistryLimits {
    RegistryLimits {
        max_retained_jobs,
        max_retained_spill_bytes: max_spill,
        max_background_jobs: 2,
        max_active_processes: 3,
        audit_target: AuditTarget::Disabled,
        ..RegistryLimits::default()
    }
}

#[tokio::test]
async fn shutdown_waits_for_delayed_finish_audit_before_flushing() {
    let file = std::env::temp_dir().join(format!("agyrs-audit-drain-{}.jsonl", Uuid::new_v4()));
    let reg = JobRegistry::with_limits(RegistryLimits {
        audit_target: AuditTarget::Path(file.clone()),
        ..test_limits(8, MAX_RETAINED_SPILL_BYTES)
    });
    let (entered, recording) = tokio::sync::oneshot::channel();
    let (release, resume) = tokio::sync::oneshot::channel();
    let check = crate::output::PendingCheck {
        id: "pending".to_string(),
        finish: Box::new(move |_| {
            Box::pin(async move {
                entered.send(()).unwrap();
                resume.await.unwrap();
                "failed".to_owned()
            })
        }),
    };
    let job = reg
        .register_job_with_options(
            JobRegistration {
                mode: JobMode::Foreground,
                audit_id: Some("aud-shutdown".into()),
                runtime: Runtime::Bash,
                command: "ping".into(),
                cwd: std::env::temp_dir().to_string_lossy().into_owned(),
                handle: spawn_ping_handle(30),
                requested_timeout_ms: 0,
                queued_ms: 0,
                warnings: Vec::new(),
                spawn_error: None,
            },
            0,
            JobRegistrationOptions {
                check: Some(check),
                ..Default::default()
            },
        )
        .unwrap();
    let mut shutdown = tokio::spawn(async move {
        reg.kill_all_jobs().await;
        crate::audit::flush_audit().await;
    });
    tokio::time::timeout(Duration::from_secs(5), recording)
        .await
        .unwrap()
        .unwrap();
    assert!(job.handle.is_settled());
    assert!(job.is_running());
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut shutdown)
            .await
            .is_err()
    );
    release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), shutdown)
        .await
        .unwrap()
        .unwrap();

    let rows = crate::audit::query_audit(&file, &Default::default()).unwrap();
    fs::remove_file(file).unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].phase.as_deref(), Some("finish"));
    assert_eq!(rows[0].reason.as_deref(), Some("shutdown"));
    assert_eq!(rows[0].job_id.as_deref(), Some(job.job_id.as_str()));
}

#[tokio::test]
async fn enforces_background_and_active_quotas_while_allowing_foreground_handoff() {
    let reg = JobRegistry::with_limits(test_limits(8, MAX_RETAINED_SPILL_BYTES));

    let h1 = spawn_ping_handle(30);
    let j1 = reg
        .register_job(JobRegistration {
            mode: JobMode::Background,
            audit_id: Some("a1".to_string()),
            runtime: Runtime::Bash,
            command: "ping 1".to_string(),
            cwd: r"C:\Temp".to_string(),
            handle: h1,
            requested_timeout_ms: 0,
            queued_ms: 0,
            warnings: Vec::new(),
            spawn_error: None,
        })
        .expect("first background job should succeed");

    let h2 = spawn_ping_handle(30);
    let _j2 = reg
        .register_job(JobRegistration {
            mode: JobMode::Background,
            audit_id: Some("a2".to_string()),
            runtime: Runtime::Bash,
            command: "ping 1".to_string(),
            cwd: r"C:\Temp".to_string(),
            handle: h2,
            requested_timeout_ms: 0,
            queued_ms: 0,
            warnings: Vec::new(),
            spawn_error: None,
        })
        .expect("second background job should succeed");

    assert!(j1.warnings.is_empty());
    assert_eq!(
        _j2.warnings.as_slice(),
        &[format!(
            "A matching background job is already running: {}",
            j1.job_id
        )]
    );

    assert_eq!(reg.running_background(), 2);
    assert_eq!(reg.running_total(), 2);
    assert_eq!(reg.active_total(), 2);
    assert_eq!(reg.running_pids().len(), 2);
    assert_eq!(
        reg.job_id_for_pid(j1.pid()).as_deref(),
        Some(j1.job_id.as_str())
    );
    assert_eq!(reg.job_id_for_pid(std::process::id()), None);

    // Third background job exceeds `max_background_jobs = 2`.
    let h3 = spawn_ping_handle(30);
    let rejected = reg.register_job(JobRegistration {
        mode: JobMode::Background,
        audit_id: None,
        runtime: Runtime::Bash,
        command: "ping 3".to_string(),
        cwd: r"C:\Temp".to_string(),
        handle: Arc::clone(&h3),
        requested_timeout_ms: 0,
        queued_ms: 0,
        warnings: Vec::new(),
        spawn_error: None,
    });
    assert_eq!(rejected.unwrap_err(), ErrorCode::TooManyJobs);

    // Foreground handoff with the same handle is NOT blocked by background cap.
    let fg = reg
        .register_job_with_options(
            JobRegistration {
                mode: JobMode::Foreground,
                audit_id: Some("fg1".to_string()),
                runtime: Runtime::Bash,
                command: "ping 1".to_string(),
                cwd: r"C:\Temp".to_string(),
                handle: h3,
                requested_timeout_ms: 0,
                queued_ms: 0,
                warnings: Vec::new(),
                spawn_error: None,
            },
            0,
            JobRegistrationOptions {
                login: true,
                ..Default::default()
            },
        )
        .expect("foreground handoff must bypass background cap");
    assert!(
        fg.warnings.is_empty(),
        "login Bash is a different invocation"
    );
    assert_eq!(fg.mode, JobMode::Foreground);
    assert_eq!(reg.running_background(), 2);
    assert_eq!(reg.running_total(), 3);
    assert_eq!(reg.active_total(), 3);

    // Stop j1 and verify quota frees up.
    let _ = j1.handle.stop(KillReason::Kill, 0).await;
    j1.wait_finished().await;
    assert_eq!(j1.status(), JobStatus::Killed);
    assert_eq!(reg.running_background(), 1);

    reg.kill_all_jobs().await;
    assert_eq!(reg.running_total(), 0);
    assert_eq!(reg.running_pids().len(), 0);
}

#[tokio::test]
async fn evicts_oldest_retained_jobs_logs_and_enforces_spill_budget() {
    let spill_dir = std::env::temp_dir().join(format!("agyrs-reg-evict-{}", Uuid::new_v4()));
    fs::create_dir_all(&spill_dir).unwrap();

    let reg = JobRegistry::with_limits(test_limits(2, 120));

    // 1. Register 3 foreground logs exceeding both count (2) and spill budget (120 bytes).
    let make_spilled_channel = |tag: u8, size: usize| {
        let ch = OutputChannel::with_config(ChannelConfig {
            encoding: StreamEncoding::Auto,
            strip_ansi: true,
            memory_cap: 16,
            tail_capacity: 16,
            spill_cap: 1024,
            spill_dir: Some(spill_dir.clone()),
            raw_tap: None,
        });
        ch.push(&vec![tag; size]);
        ch.finish();
        ch
    };

    let l1 = reg.register_log(RetainedLogRegistration {
        audit_id: Some("l1".to_string()),
        runtime: Runtime::Bash,
        cwd: r"C:\Temp".to_string(),
        merge_stderr: false,
        stdout: make_spilled_channel(b'A', 80),
        stderr: OutputChannel::new(StreamEncoding::Auto, true),
        exit_code: 0,
        failed: false,
        timed_out: false,
        killed_by: None,
    });
    let l1_spill = l1.stdout.spill_path().expect("l1 should spill");
    assert!(l1_spill.exists());

    let l2 = reg.register_log(RetainedLogRegistration {
        audit_id: Some("l2".to_string()),
        runtime: Runtime::Bash,
        cwd: r"C:\Temp".to_string(),
        merge_stderr: false,
        stdout: make_spilled_channel(b'B', 80),
        stderr: OutputChannel::new(StreamEncoding::Auto, true),
        exit_code: 0,
        failed: false,
        timed_out: false,
        killed_by: None,
    });
    // Combined 160 > 120 spill budget -> l1 evicted and its spill file removed!
    assert!(reg.get_log(&l1.log_id).is_none());
    assert!(!l1_spill.exists(), "evicted log spill file must be deleted");
    assert!(reg.get_log(&l2.log_id).is_some());

    // 2. Register 3 fast finished jobs -> max_retained_jobs=2 evicts oldest completed job.
    let mut finished_ids = Vec::new();
    for i in 0..3 {
        let handle = spawn_cmd_handle(&format!("echo done-{i}"), None);
        let job = reg
            .register_job(JobRegistration {
                mode: JobMode::Background,
                audit_id: Some(format!("j{i}")),
                runtime: Runtime::Bash,
                command: format!("echo done-{i}"),
                cwd: r"C:\Temp".to_string(),
                handle,
                requested_timeout_ms: 0,
                queued_ms: 0,
                warnings: Vec::new(),
                spawn_error: None,
            })
            .unwrap();
        job.wait_finished().await;
        assert_eq!(job.status(), JobStatus::Exited);
        assert_eq!(job.exit_code(), Some(0));
        finished_ids.push(job.job_id.clone());
    }

    assert!(reg.get_job(&finished_ids[0]).is_none());
    assert!(reg.get_job(&finished_ids[1]).is_some());
    assert!(reg.get_job(&finished_ids[2]).is_some());

    let _ = fs::remove_dir_all(&spill_dir);
}

#[tokio::test]
async fn retains_evicted_control_when_windows_job_descendants_outlive_shell() {
    let reg = JobRegistry::with_limits(test_limits(1, MAX_RETAINED_SPILL_BYTES));

    // Direct cmd.exe spawns a detached-stdio ping child in the same CommandJob and exits immediately.
    let orphan_handle = spawn_cmd_handle("start /b ping -n 30 127.0.0.1 >nul 2>&1", None);
    let orphan_job = reg
        .register_job(JobRegistration {
            mode: JobMode::Background,
            audit_id: Some("orphan".to_string()),
            runtime: Runtime::Bash,
            command: "start /b ping".to_string(),
            cwd: r"C:\Temp".to_string(),
            handle: orphan_handle,
            requested_timeout_ms: 0,
            queued_ms: 0,
            warnings: Vec::new(),
            spawn_error: None,
        })
        .unwrap();
    orphan_job.wait_finished().await;
    assert_eq!(orphan_job.status(), JobStatus::Exited);
    assert_eq!(orphan_job.exit_code(), Some(0));
    assert!(
        orphan_job.has_retained_descendants(),
        "surviving ping child must mark retained_descendants"
    );
    assert_eq!(reg.running_total(), 0);
    assert_eq!(
        reg.active_total(),
        1,
        "completed job with live descendant counts as 1 in active_total"
    );

    // Push another completed job to evict `orphan_job` from max_retained_jobs = 1 history.
    let filler_handle = spawn_cmd_handle("echo filler", None);
    let filler_job = reg
        .register_job(JobRegistration {
            mode: JobMode::Background,
            audit_id: Some("filler".to_string()),
            runtime: Runtime::Bash,
            command: "echo filler".to_string(),
            cwd: r"C:\Temp".to_string(),
            handle: filler_handle,
            requested_timeout_ms: 0,
            queued_ms: 0,
            warnings: Vec::new(),
            spawn_error: None,
        })
        .unwrap();
    filler_job.wait_finished().await;

    assert!(
        orphan_job.is_evicted_control(),
        "evicted job with live descendants must move to evicted_controls"
    );
    assert_eq!(reg.evicted_control_count(), 1);
    assert!(
        reg.get_job(&orphan_job.job_id).is_some(),
        "evicted control must remain addressable by job_id"
    );
    assert_eq!(reg.active_total(), 1);

    let request = crate::jobs::ReadJobRequest {
        job_id: Some(orphan_job.job_id.clone()),
        wait_ms: Some(100),
        include_output: Some(false),
        ..Default::default()
    };
    for include_output in [false, true] {
        let result = crate::jobs::read_job(
            &crate::jobs::ReadJobRequest {
                include_output: Some(include_output),
                ..request.clone()
            },
            &reg,
            CancellationToken::new(),
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(result["status"], "exited", "{result}");
        assert_eq!(result["exit_code"], 0);
        assert_eq!(result["output_evicted"], true);
        assert_eq!(result["retained_descendants"], true);
        assert!(result.get("stdout").is_none());
        assert!(result["cursor"].is_null());
    }

    // Session shutdown stops the evicted descendant tree and clears evicted_controls.
    reg.kill_all_jobs().await;
    assert_eq!(reg.evicted_control_count(), 0);
    assert_eq!(reg.active_total(), 0);
    assert!(!orphan_job.handle.has_live_descendants());
    let missing = crate::jobs::read_job(&request, &reg, CancellationToken::new(), None, None)
        .await
        .unwrap();
    assert_eq!(missing["error_code"], "JOB_NOT_FOUND");
    assert_eq!(missing["status_known"], false);
}
