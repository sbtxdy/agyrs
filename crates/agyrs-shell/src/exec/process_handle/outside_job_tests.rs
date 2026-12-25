//! A real child inherits both pipe writers before its launcher joins the command Job.
use super::tests::TempDirGuard;
use super::*;
use crate::win32::{SpawnSpec, spawn_process};
use std::fs;
use std::io::{Read, Write};
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio, exit};

const ROLE: &str = "AGYRS_TEST_PIPE_HOLDER";
const WATCHDOG: Duration = Duration::from_secs(15);

fn fixture(role: &str) -> ! {
    std::thread::spawn(|| {
        std::thread::sleep(WATCHDOG);
        exit(91);
    });
    if let Some(mode) = role.strip_prefix("launch-") {
        let mut holder = Command::new(std::env::current_exe().unwrap())
            .args(std::env::args_os().skip(1))
            .env(ROLE, mode)
            .creation_flags(crate::win32::CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        std::io::stdin().read_exact(&mut [0]).unwrap();
        assert!(holder.try_wait().unwrap().is_none());
        println!("DIRECT_LAST_OUT");
        eprintln!("DIRECT_LAST_ERR");
        exit(37);
    }

    println!("HOLDER_READY");
    fs::write("holder.pid.tmp", std::process::id().to_string()).unwrap();
    fs::rename("holder.pid.tmp", "holder.pid").unwrap();
    while !Path::new("release").exists() {
        if role == "writing" {
            // Keep running after the reader closes so the test can verify survival.
            let _ = writeln!(std::io::stdout(), "PULSE");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    fs::write("released", std::process::id().to_string()).unwrap();
    exit(0);
}

async fn until(ready: impl Fn() -> bool) {
    while !ready() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn exercise(mode: &str) -> Duration {
    let dir =
        TempDirGuard(std::env::temp_dir().join(format!("agyrs-drain-{}", uuid::Uuid::new_v4())));
    fs::create_dir(&dir.0).unwrap();
    let test = concat!(
        module_path!(),
        "::outside_job_pipe_holders_obey_drain_budgets"
    );
    let mut spawned = spawn_process(&SpawnSpec {
        executable: std::env::current_exe().unwrap(),
        args: vec![
            "--exact".into(),
            test.split_once("::").unwrap().1.into(),
            "--nocapture".into(),
        ],
        cwd: dir.0.clone(),
        env: vec![(ROLE.into(), format!("launch-{mode}"))],
        has_stdin: true,
        merge_stderr: false,
        use_job: false,
    })
    .unwrap();
    let mut gate = spawned.stdin.take().unwrap();
    let ready = dir.0.join("holder.pid");
    until(|| ready.exists()).await;
    let holder: u32 = fs::read_to_string(ready).unwrap().parse().unwrap();
    let created = crate::win32::process_creation_time_100ns(holder).unwrap();
    // Assignment is deliberately late. Existing children stay outside this Job.
    let job = CommandJob::create().unwrap();
    job.assign_process_handle(&spawned.process_handle).unwrap();
    assert_eq!(job.contains_pid(spawned.pid), Some(true));
    assert_eq!(job.contains_pid(holder), Some(false));
    spawned.job = Some(job);

    let handle = ProcessHandle::from_spawned(ProcessHandleArgs {
        spawned,
        runtime: Runtime::Bash,
        cwd: dir.0.clone(),
        merge_stderr: false,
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
    gate.write_all(&[1]).unwrap();
    drop(gate);
    until(|| handle.is_exited()).await;
    let started = Instant::now();
    until(|| handle.pipe_guards.lock().is_empty()).await;
    let drain = started.elapsed();
    let cleanup = Instant::now();
    let snap = handle.wait_settled().await;
    eprintln!(
        "outside Job {mode}: drain {drain:?}, cleanup {:?}",
        cleanup.elapsed()
    );
    assert_eq!(snap.exit_code, 37);
    assert_eq!(snap.killed_by, None);
    assert!(!snap.timed_out && !snap.kill_failed);
    assert_eq!(handle.command_job().unwrap().active_processes().unwrap(), 0);
    assert!(handle.job_watch.lock().is_none());
    assert_eq!(handle.streams_remaining.load(Ordering::Acquire), 0);
    assert_eq!(handle.blocking_pushes_in_flight.load(Ordering::Acquire), 0);
    let out = String::from_utf8(handle.stdout().memory_head()).unwrap();
    let err = String::from_utf8(handle.stderr().memory_head()).unwrap();
    assert!(
        out.contains("HOLDER_READY") && out.contains("DIRECT_LAST_OUT"),
        "{out}"
    );
    assert!(err.contains("DIRECT_LAST_ERR"), "{err}");
    let (_, late) = out.split_once("DIRECT_LAST_OUT").unwrap();
    assert_eq!(late.contains("PULSE"), mode == "writing");
    assert!(!handle.stdout().reached_eof() && !handle.stderr().reached_eof());

    // An acknowledgement after settlement proves the untracked process is still alive.
    fs::write(dir.0.join("release"), []).unwrap();
    until(|| !crate::win32::is_same_process_alive(holder, created)).await;
    assert_eq!(
        fs::read_to_string(dir.0.join("released")).unwrap(),
        holder.to_string()
    );
    drain
}

#[tokio::test]
async fn outside_job_pipe_holders_obey_drain_budgets() {
    if let Ok(role) = std::env::var(ROLE) {
        fixture(&role);
    }
    for (mode, budget_ms) in [
        ("writing", EXIT_DRAIN_HARD_CAP_MS),
        ("silent", EXIT_DRAIN_MS),
    ] {
        let elapsed = tokio::time::timeout(Duration::from_secs(8), exercise(mode))
            .await
            .unwrap_or_else(|_| panic!("{mode} pipe holder did not settle"));
        assert!(
            elapsed >= Duration::from_millis(budget_ms - 100)
                && elapsed < Duration::from_millis(budget_ms + 500),
            "{mode} drain took {elapsed:?} with {budget_ms} ms budget"
        );
    }
}
