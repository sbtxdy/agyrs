use super::*;
use crate::exec::ProcessHandleArgs;
use crate::jobs::service::test_support::{spawn_test_handle, system_exe};
use crate::output::{ChannelConfig, StreamEncoding};
use crate::win32::{SpawnSpec, spawn_process};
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
async fn enforces_background_and_active_quotas_while_allowing_foreground_handoff() {
    let reg = JobRegistry::with_limits(test_limits(8, MAX_RETAINED_SPILL_BYTES));

    let h1 = spawn_ping_handle(30);
    let j1 = reg
        .register_job(JobRegistration {
            mode: JobMode::Background,
            audit_id: Some("a1".to_string()),
            runtime: Runtime::Bash,
            distro: None,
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
            distro: None,
            command: "ping 2".to_string(),
            cwd: r"C:\Temp".to_string(),
            handle: h2,
            requested_timeout_ms: 0,
            queued_ms: 0,
            warnings: Vec::new(),
            spawn_error: None,
        })
        .expect("second background job should succeed");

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
        distro: None,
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
        .register_job(JobRegistration {
            mode: JobMode::Foreground,
            audit_id: Some("fg1".to_string()),
            runtime: Runtime::Bash,
            distro: None,
            command: "ping fg".to_string(),
            cwd: r"C:\Temp".to_string(),
            handle: h3,
            requested_timeout_ms: 0,
            queued_ms: 0,
            warnings: Vec::new(),
            spawn_error: None,
        })
        .expect("foreground handoff must bypass background cap");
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
    let spill_dir = std::env::temp_dir().join(format!("gitbash-reg-evict-{}", Uuid::new_v4()));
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
                distro: None,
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
            distro: None,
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
            distro: None,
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

    // Session shutdown stops the evicted descendant tree and clears evicted_controls.
    reg.kill_all_jobs().await;
    assert_eq!(reg.evicted_control_count(), 0);
    assert_eq!(reg.active_total(), 0);
    assert!(!orphan_job.handle.has_live_descendants());
}

fn spawn_mock_wsl_handle(
    cmd_line: &str,
    confirmed_stopped: bool,
) -> (
    Arc<ProcessHandle>,
    Arc<crate::exec::WslScopeControl>,
    tokio::sync::watch::Sender<bool>,
) {
    let guard_proc = spawn_process(&SpawnSpec {
        executable: system_exe("cmd.exe"),
        args: vec!["/d".to_string(), "/c".to_string(), "exit /b 0".to_string()],
        cwd: std::env::temp_dir(),
        env: Vec::new(),
        has_stdin: false,
        merge_stderr: false,
        use_job: false,
    })
    .expect("spawn dummy guard process")
    .process_handle;
    let (wsl, guard_ended_tx) =
        crate::exec::WslScopeControl::for_registry_test(guard_proc, true, confirmed_stopped);

    let spawned = spawn_process(&SpawnSpec {
        executable: system_exe("cmd.exe"),
        args: vec!["/d".to_string(), "/c".to_string(), cmd_line.to_string()],
        cwd: std::env::temp_dir(),
        env: Vec::new(),
        has_stdin: false,
        merge_stderr: false,
        use_job: true,
    })
    .expect("spawn mock WSL shell process");
    let handle = ProcessHandle::from_spawned(ProcessHandleArgs {
        spawned,
        runtime: Runtime::Wsl,
        cwd: std::env::temp_dir(),
        merge_stderr: false,
        stdout_encoding: StreamEncoding::Auto,
        stderr_encoding: StreamEncoding::Auto,
        strip_ansi: true,
        spill_dir: None,
        stdout_tap: None,
        stderr_tap: None,
        stdin_bytes: None,
        temp_script: None,
        wsl: Some(Arc::clone(&wsl)),
    })
    .unwrap();
    (handle, wsl, guard_ended_tx)
}

#[tokio::test]
async fn naturally_exited_wsl_jobs_do_not_leak_evicted_controls_or_exhaust_quota() {
    // Small quota: max_retained_jobs = 2, max_active_processes = 3.
    let reg = JobRegistry::with_limits(test_limits(2, MAX_RETAINED_SPILL_BYTES));

    let register_wsl = |idx: usize, handle: Arc<ProcessHandle>| {
        reg.register_job(JobRegistration {
            mode: JobMode::Background,
            audit_id: Some(format!("wsl-{idx}")),
            runtime: Runtime::Wsl,
            distro: Some("TestDistro".to_string()),
            command: format!("echo wsl-{idx}"),
            cwd: "/tmp".to_string(),
            handle,
            requested_timeout_ms: 0,
            queued_ms: 0,
            warnings: Vec::new(),
            spawn_error: None,
        })
    };

    // 1. Race case: job 0 is evicted while guard has not yet settled (`confirmed_stopped == false`),
    //    so it conservatively enters `evicted_controls`, then settles 5ms later and is lazily pruned.
    let (h0, wsl0, tx0) = spawn_mock_wsl_handle("echo wsl-0", false);
    let j0 = register_wsl(0, h0).expect("wsl job 0 should register");
    j0.wait_finished().await;

    let (h1, wsl1, tx1) = spawn_mock_wsl_handle("echo wsl-1", true);
    let j1 = register_wsl(1, h1).expect("wsl job 1 should register");
    j1.wait_finished().await;

    let (h2, wsl2, tx2) = spawn_mock_wsl_handle("echo wsl-2", true);
    let j2 = register_wsl(2, h2).expect("wsl job 2 should register");
    j2.wait_finished().await;

    assert!(
        j0.is_evicted_control(),
        "unsettled evicted WSL job must temporarily enter evicted_controls"
    );
    assert_eq!(reg.evicted_control_count(), 1);
    assert_eq!(reg.active_job_count(false), 1);

    // Guard finishes cleanly with exit 0 -> sets `confirmed_stopped = true`.
    wsl0.mark_confirmed_stopped_for_test();
    let _ = tx0.send(true);

    assert_eq!(
        reg.evicted_control_count(),
        0,
        "confirmed-stopped evicted WSL job must be lazily pruned"
    );
    assert_eq!(reg.active_job_count(false), 0);
    assert_eq!(reg.active_total(), 0);
    assert!(reg.get_job(&j0.job_id).is_none());
    drop((wsl1, tx1, wsl2, tx2));

    // 1b. Fill `evicted_controls` all the way to `max_active_processes = 3`, confirm admission is
    //     blocked while unsettled, then settle all 3 guards and verify direct `register_job`
    //     lazily prunes them without any intervening query call.
    let mut race_evicted = Vec::new();
    for idx in 10..13 {
        let (handle, wsl, tx) = spawn_mock_wsl_handle(&format!("echo race-{idx}"), false);
        let job = register_wsl(idx, handle).expect("race wsl job should register");
        job.wait_finished().await;
        race_evicted.push((job, wsl, tx));
    }
    for idx in 13..15 {
        let (handle, _wsl, _tx) = spawn_mock_wsl_handle(&format!("echo flush-{idx}"), true);
        let job = register_wsl(idx, handle).expect("flush job should evict unsettled jobs");
        job.wait_finished().await;
    }
    assert_eq!(reg.evicted_control_count(), 3);
    let (h_blocked, _w_blocked, _t_blocked) = spawn_mock_wsl_handle("echo blocked", true);
    assert_eq!(
        register_wsl(15, h_blocked).unwrap_err(),
        ErrorCode::TooManyJobs
    );

    for (_, wsl, tx) in &race_evicted {
        wsl.mark_confirmed_stopped_for_test();
        let _ = tx.send(true);
    }
    // Directly invoke `register_job` (no prior count/list query) to verify admission prunes.
    let (h_admitted, _w_admitted, _t_admitted) = spawn_mock_wsl_handle("echo admitted", true);
    let admitted = register_wsl(16, h_admitted)
        .expect("check_background_admission must lazily prune confirmed-stopped evicted_controls");
    admitted.wait_finished().await;
    assert_eq!(reg.evicted_control_count(), 0);
    drop(race_evicted);

    // 2. Evict many naturally-exited WSL jobs (far exceeding `max_active_processes = 3`),
    //    mixing already-confirmed and late-confirmed guards; admission must never hit TOO_MANY_JOBS.
    let mut pending_guards = Vec::new();
    for idx in 3..10 {
        let already_confirmed = idx % 2 == 1;
        let (handle, wsl, tx) =
            spawn_mock_wsl_handle(&format!("echo wsl-{idx}"), already_confirmed);
        let job = register_wsl(idx, handle)
            .unwrap_or_else(|err| panic!("wsl job {idx} must not fail admission: {err:?}"));
        job.wait_finished().await;
        assert_eq!(job.status(), JobStatus::Exited);
        if !already_confirmed {
            // Confirm stop right after settlement (after potential eviction of an older job).
            wsl.mark_confirmed_stopped_for_test();
            let _ = tx.send(true);
        }
        pending_guards.push((wsl, tx));
    }

    assert_eq!(reg.evicted_control_count(), 0);
    assert_eq!(reg.active_job_count(false), 0);
    assert_eq!(reg.active_total(), 0);
    assert_eq!(reg.list_snapshot(false).active_total, 0);

    // Follow-up background job admission succeeds cleanly.
    let (h_next, wsl_next, tx_next) = spawn_mock_wsl_handle("echo final", true);
    let next_job =
        register_wsl(99, h_next).expect("follow-up admission must not report TOO_MANY_JOBS");
    next_job.wait_finished().await;
    assert_eq!(reg.evicted_control_count(), 0);
    assert_eq!(reg.active_job_count(false), 0);
    drop((pending_guards, wsl_next, tx_next));

    // 3. Unconfirmed guard failure (`guard_ended == true`, `confirmed_stopped == false`) MUST stay
    //    retained in `evicted_controls` rather than being erroneously pruned.
    let (h_bad, _wsl_bad, tx_bad) = spawn_mock_wsl_handle("echo bad-guard", false);
    let j_bad = register_wsl(100, h_bad).unwrap();
    j_bad.wait_finished().await;
    let _ = tx_bad.send(true);
    for idx in 101..=102 {
        let (h_fill, _w, _t) = spawn_mock_wsl_handle("echo fill", true);
        let jf = register_wsl(idx, h_fill).unwrap();
        jf.wait_finished().await;
    }
    assert_eq!(
        reg.evicted_control_count(),
        1,
        "unconfirmed guard exit must keep evicted control retained"
    );
    assert_eq!(reg.active_job_count(false), 1);
    assert!(reg.get_job(&j_bad.job_id).is_some());
    assert!(reg.discard_evicted_job(&j_bad.job_id));
    assert!(!j_bad.is_evicted_control());
    assert_eq!(reg.evicted_control_count(), 0);

    // 4. Late-arriving `retained\n` after settlement must still be counted in `active_total()`
    //    until the guard confirms stop.
    let (h_late, wsl_late, tx_late) = spawn_mock_wsl_handle("echo late-retained", false);
    let j_late = register_wsl(200, h_late).unwrap();
    j_late.wait_finished().await;
    assert_eq!(reg.active_total(), 0);
    wsl_late.mark_retained_for_test();
    assert_eq!(reg.active_total(), 1);
    wsl_late.mark_confirmed_stopped_for_test();
    let _ = tx_late.send(true);
    assert_eq!(reg.active_total(), 0);
}
