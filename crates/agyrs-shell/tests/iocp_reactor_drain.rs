//! Isolated integration tests verifying that the process-global Win32 IOCP reactor
//! drains to completely idle (`active_pipes == 0`, `active_jobs == 0`, `!worker_running`)
//! without racing unrelated concurrent tests in the same process.

use agyrs_shell::env::system_tool;
use agyrs_shell::exec::{ExecOptions, KillReason, LaunchRequest, Runtime, launch};
use agyrs_shell::shared::tools::ReachableExits;
use agyrs_win32::win32::{IocpReactorStats, iocp_reactor_stats};
use std::time::{Duration, Instant};

static REACTOR_SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn make_pwsh_request(command: String) -> LaunchRequest {
    LaunchRequest {
        runtime: Runtime::Pwsh,
        executable: system_tool(&["WindowsPowerShell", "v1.0", "powershell.exe"]),
        command,
        cwd: std::env::temp_dir(),
        env: Vec::new(),
        extra_env: Vec::new(),
        stdin: None,
        login: false,
        options: ExecOptions::default(),
        reachable_exits: ReachableExits::all_mcp(),
        spill_dir: None,
        stdout_tap: None,
        stderr_tap: None,
        runtime_secret_values: std::sync::Arc::default(),
    }
}

async fn wait_for_reactor_idle(timeout: Duration) -> IocpReactorStats {
    let deadline = Instant::now() + timeout;
    loop {
        let stats = iocp_reactor_stats();
        if !stats.worker_running && stats.active_pipes == 0 && stats.active_jobs == 0 {
            return stats;
        }
        assert!(
            Instant::now() < deadline,
            "IOCP reactor did not drain to idle within {timeout:?}: {stats:?}"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

#[tokio::test]
async fn stray_grandchild_settles_and_drains_global_iocp_reactor_to_idle() {
    let _serial = REACTOR_SERIAL.lock().await;
    let _ = wait_for_reactor_idle(Duration::from_secs(3)).await;

    let ping_exe = system_tool(&["ping.exe"]);
    let command = format!(
        r#"& "$env:SystemRoot\System32\cmd.exe" /d /c 'start "" /b "{}" -n 30 127.0.0.1'"#,
        ping_exe.display()
    );
    let handle = launch(make_pwsh_request(command))
        .await
        .expect("launch powershell spawning background ping");

    let snap = tokio::time::timeout(Duration::from_secs(10), handle.wait_settled())
        .await
        .expect("parent powershell must settle without waiting for background ping");
    assert_eq!(snap.exit_code, 0);
    assert_eq!(snap.killed_by, None);
    assert!(
        handle.has_live_descendants(),
        "natural-exit background grandchild must remain alive after IOCP release"
    );

    let idle = wait_for_reactor_idle(Duration::from_secs(3)).await;
    assert_eq!(
        idle,
        IocpReactorStats {
            active_pipes: 0,
            active_jobs: 0,
            worker_running: false,
        }
    );

    let stop = handle.stop(KillReason::Kill, 0).await;
    assert!(stop.stopped);
    assert!(!handle.has_live_descendants());

    let idle_after_stop = wait_for_reactor_idle(Duration::from_secs(3)).await;
    assert_eq!(
        idle_after_stop,
        IocpReactorStats {
            active_pipes: 0,
            active_jobs: 0,
            worker_running: false,
        }
    );
}

#[tokio::test]
async fn concurrent_launched_handles_drain_global_iocp_reactor_to_idle() {
    let _serial = REACTOR_SERIAL.lock().await;
    let _ = wait_for_reactor_idle(Duration::from_secs(3)).await;

    let mut tasks = Vec::with_capacity(8);
    for i in 0..8usize {
        tasks.push(tokio::spawn(async move {
            let handle = launch(make_pwsh_request("hostname.exe".to_string()))
                .await
                .unwrap_or_else(|e| panic!("launch #{i} failed: {e}"));
            let snap = tokio::time::timeout(Duration::from_secs(10), handle.wait_settled())
                .await
                .unwrap_or_else(|_| panic!("handle #{i} timed out"));
            (i, snap, handle)
        }));
    }

    for task in tasks {
        let (i, snap, handle) = task.await.unwrap();
        assert_eq!(snap.exit_code, 0, "handle #{i} failed");
        assert_eq!(snap.killed_by, None);
        let out = String::from_utf8_lossy(&handle.stdout().memory_head()).into_owned();
        assert!(
            !out.trim().is_empty(),
            "handle #{i} produced empty stdout: {out:?}"
        );
    }

    let idle = wait_for_reactor_idle(Duration::from_secs(3)).await;
    assert_eq!(
        idle,
        IocpReactorStats {
            active_pipes: 0,
            active_jobs: 0,
            worker_running: false,
        }
    );
}
