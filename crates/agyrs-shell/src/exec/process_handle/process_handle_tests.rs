use super::*;
use crate::win32::{SpawnSpec, spawn_process};

#[test]
fn exit_snapshot_deserializes_legacy_rfc3339_timestamp() {
    let snapshot: ExitSnapshot = serde_json::from_str(
        r#"{"exit_code":0,"timed_out":false,"killed_by":null,"kill_failed":false,"duration_ms":17,"ended_at":"2026-10-01T08:15:30.123456789+00:00"}"#,
    )
    .expect("deserialize legacy RFC3339 exit snapshot");

    assert_eq!(
        snapshot.ended_at.to_string(),
        "2026-10-01T08:15:30.123456789Z"
    );
}

#[tokio::test]
async fn handle_captures_output_drains_and_cleans_up_script() {
    let cmd_exe = crate::env::system_tool(&["cmd.exe"]);
    let temp_script = crate::output::write_command_script("sh", "echo test.").expect("temp script");
    assert!(temp_script.exists());

    let spec = SpawnSpec {
        executable: cmd_exe,
        args: vec![
            "/d".to_string(),
            "/c".to_string(),
            "echo alpha& echo beta 1>&2".to_string(),
        ],
        cwd: std::env::temp_dir(),
        env: Vec::new(),
        has_stdin: false,
        merge_stderr: false,
        use_job: true,
    };
    let spawned = spawn_process(&spec).unwrap();
    let handle = ProcessHandle::from_spawned(ProcessHandleArgs {
        spawned,
        runtime: Runtime::Bash,
        cwd: std::env::temp_dir(),
        merge_stderr: false,
        stdout_encoding: StreamEncoding::Auto,
        stderr_encoding: StreamEncoding::Auto,
        strip_ansi: true,
        spill_dir: None,
        stdout_tap: None,
        stderr_tap: None,
        stdin_bytes: None,
        temp_script: Some(temp_script.clone()),
    })
    .unwrap();

    let snap = handle.wait_settled().await;
    assert_eq!(snap.exit_code, 0);
    assert!(!snap.timed_out);
    assert_eq!(snap.killed_by, None);
    assert!(!snap.kill_failed);
    assert!(!temp_script.exists());

    let out = String::from_utf8_lossy(&handle.stdout().memory_head()).into_owned();
    let err = String::from_utf8_lossy(&handle.stderr().memory_head()).into_owned();
    assert!(out.contains("alpha"), "stdout={out:?}");
    assert!(err.contains("beta"), "stderr={err:?}");
}

#[tokio::test]
async fn handle_stops_long_running_tree_and_records_kill_reason() {
    let ping_exe = crate::env::system_tool(&["ping.exe"]);
    let spec = SpawnSpec {
        executable: ping_exe,
        args: vec!["-n".to_string(), "30".to_string(), "127.0.0.1".to_string()],
        cwd: std::env::temp_dir(),
        env: Vec::new(),
        has_stdin: false,
        merge_stderr: true,
        use_job: true,
    };
    let spawned = spawn_process(&spec).unwrap();
    let handle = ProcessHandle::from_spawned(ProcessHandleArgs {
        spawned,
        runtime: Runtime::Bash,
        cwd: std::env::temp_dir(),
        merge_stderr: true,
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

    assert!(handle.has_live_descendants());
    let stop = handle.stop(KillReason::Kill, 0).await;
    assert!(stop.stopped);
    assert!(!stop.kill_failed);
    assert_eq!(stop.method, Some("forced"));

    let snap = handle.wait_settled().await;
    assert_eq!(snap.exit_code, -1);
    assert_eq!(snap.killed_by, Some(KillReason::Kill));
    assert!(!handle.has_live_descendants());
}

fn make_drain_test_handle(streams: usize) -> Arc<ProcessHandle> {
    make_drain_test_handle_with(streams, None, 0)
}

fn make_drain_test_handle_with(
    streams: usize,
    job: Option<CommandJob>,
    readers_pending: usize,
) -> Arc<ProcessHandle> {
    let (done_tx, done_rx) = watch::channel(None);
    let (kill_fail_tx, kill_fail_rx) = watch::channel(0);
    let (stop_in_flight_tx, stop_in_flight_rx) = watch::channel(false);
    Arc::new(ProcessHandle {
        pid: 0,
        runtime: Runtime::Bash,
        failure_hints: FailureHintSettings::default(),
        cwd: std::env::temp_dir(),
        merge_stderr: false,
        stdout: OutputChannel::new(StreamEncoding::Auto, true),
        stderr: OutputChannel::new(StreamEncoding::Auto, true),
        started_at: Timestamp::now(),
        started_instant: Instant::now(),
        job,
        pipe_guards: Mutex::new(Vec::new()),
        job_watch: Mutex::new(None),
        temp_script: Mutex::new(None),
        state: Mutex::new(HandleState {
            lifecycle: LifecycleState::Draining,
            direct_exited: true,
            raw_exit_code: Some(0),
            killed_by: None,
            kill_failed: false,
            kill_pending: false,
            kill_queued: 0,
            kill_attempt: 0,
            stop_method: None,
            requested_timeout_ms: 0,
            active_timeout_ms: 0,
            timeout_gen: 0,
            settled_snapshot: None,
        }),
        timeout_task: Mutex::new(None),
        streams_remaining: AtomicUsize::new(streams),
        readers_pending: AtomicUsize::new(readers_pending),
        blocking_pushes_in_flight: AtomicUsize::new(0),
        streams_done_notify: Notify::new(),
        blocking_pushes_done: Notify::new(),
        done_tx,
        done_rx,
        kill_fail_tx,
        kill_fail_rx,
        stop_in_flight_tx,
        stop_in_flight_rx,
        stop_gate: stop::StopGate::default(),
    })
}

#[tokio::test]
async fn timeout_after_launcher_exit_only_escalates_an_explicit_tree_stop() {
    for stopping in [false, true] {
        let handle = make_drain_test_handle(1);
        if stopping {
            handle.prepare_stop();
        }
        handle.arm_timeout(Duration::from_millis(1));
        let timer = handle.timeout_task.lock().take().unwrap();
        timer.await.unwrap();
        // The timer reserves a stop before spawning its worker. A natural exit
        // leaves surviving descendants alone, but an active stop covers the tree.
        let expected = if stopping { 2 } else { 0 };
        assert_eq!(handle.state.lock().kill_queued, expected);
    }
}

#[tokio::test]
async fn wait_for_streams_drain_captures_late_pipe_bytes_without_lost_wakeup() {
    use std::sync::atomic::AtomicBool;

    // 1. Concurrent `note_stream_eof` racing `wait_for_streams_drain` must never lose wakeup.
    let race_start = Instant::now();
    for _ in 0..64 {
        let h = make_drain_test_handle(1);
        let h_eof = Arc::clone(&h);
        let eof_task = tokio::spawn(async move {
            tokio::task::yield_now().await;
            h_eof.note_stream_eof();
        });
        h.wait_for_streams_drain(
            Duration::from_millis(EXIT_DRAIN_MS),
            Duration::from_millis(EXIT_DRAIN_HARD_CAP_MS),
        )
        .await;
        eof_task.await.unwrap();
        assert_eq!(h.streams_remaining.load(Ordering::Acquire), 0);
    }
    assert!(
        race_start.elapsed() < Duration::from_millis(250),
        "lost wakeup hit drain timeout across 64 races: {:?}",
        race_start.elapsed()
    );

    // 2. Active late output exceeding single 250ms tick keeps draining up to hard cap.
    let h_late = make_drain_test_handle(1);
    let h_writer = Arc::clone(&h_late);
    let writer = tokio::spawn(async move {
        for chunk in [b"late-chunk-1\n".as_slice(), b"late-chunk-2\n".as_slice()] {
            tokio::time::sleep(Duration::from_millis(120)).await;
            h_writer.stdout().push(chunk);
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
        h_writer.stdout().push(b"FINAL_LATE_MARKER\n");
        h_writer.stdout().finish();
        h_writer.note_stream_eof();
    });
    h_late
        .wait_for_streams_drain(
            Duration::from_millis(EXIT_DRAIN_MS),
            Duration::from_millis(EXIT_DRAIN_HARD_CAP_MS),
        )
        .await;
    assert!(h_late.stdout().reached_eof(), "drain returned before EOF");
    writer.await.unwrap();
    let captured = String::from_utf8_lossy(&h_late.stdout().memory_head()).into_owned();
    assert!(
        captured.contains("FINAL_LATE_MARKER"),
        "drain cut off late output prematurely: {captured:?}"
    );

    // 3. Idle stream exits on single idle tick; nonstop stream stops at bounded hard cap.
    let h_idle = make_drain_test_handle(1);
    let idle_start = Instant::now();
    h_idle
        .wait_for_streams_drain(Duration::from_millis(60), Duration::from_millis(400))
        .await;
    assert!(
        idle_start.elapsed() < Duration::from_millis(250),
        "idle drain waited too long: {:?}",
        idle_start.elapsed()
    );

    let h_cap = make_drain_test_handle(1);
    let stop_dribble = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop_dribble);
    let h_dribble = Arc::clone(&h_cap);
    let dribbler = tokio::spawn(async move {
        while !stop_flag.load(Ordering::Acquire) {
            h_dribble.stdout().push(b"x");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    let cap_start = Instant::now();
    h_cap
        .wait_for_streams_drain(Duration::from_millis(60), Duration::from_millis(180))
        .await;
    let cap_elapsed = cap_start.elapsed();
    stop_dribble.store(true, Ordering::Release);
    dribbler.await.unwrap();
    assert!(
        cap_elapsed >= Duration::from_millis(140) && cap_elapsed < Duration::from_millis(450),
        "hard cap must bound continuous pipe activity cleanly: {cap_elapsed:?}"
    );
}

#[tokio::test]
async fn wait_for_streams_drain_captures_delayed_reader_when_job_tree_empty_or_reader_unstarted() {
    // 1. An empty Job can still have an external pipe writer. Allow a delayed reader
    //    to deliver the launcher's final bytes beyond this shortened idle budget.
    let empty_job = CommandJob::create().expect("empty CommandJob");
    assert_eq!(empty_job.active_processes().unwrap(), 0);
    let h_empty = make_drain_test_handle_with(1, Some(empty_job), 0);
    let h_writer = Arc::clone(&h_empty);
    let writer = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(120)).await;
        h_writer.stdout().push(b"DELAYED_STDOUT_EMPTY_JOB\n");
        h_writer.stdout().finish();
        h_writer.note_stream_eof();
    });
    let started = Instant::now();
    h_empty
        .wait_for_streams_drain(Duration::from_millis(40), Duration::from_millis(1_000))
        .await;
    let elapsed = started.elapsed();
    assert!(h_empty.stdout().reached_eof(), "drain returned before EOF");
    writer.await.unwrap();
    let captured = String::from_utf8_lossy(&h_empty.stdout().memory_head()).into_owned();
    assert_eq!(captured, "DELAYED_STDOUT_EMPTY_JOB\n");
    assert!(
        elapsed < Duration::from_millis(600),
        "empty-job drain should finish promptly on EOF, took {elapsed:?}"
    );

    // 2. Without a Job Object, an unstarted reader thread still delays idle cutoff until it starts.
    let h_unstarted = make_drain_test_handle_with(1, None, 1);
    let h_reader = Arc::clone(&h_unstarted);
    let reader = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(120)).await;
        h_reader.note_reader_started();
        h_reader.stdout().push(b"DELAYED_READER_START\n");
        h_reader.stdout().finish();
        h_reader.note_stream_eof();
    });
    h_unstarted
        .wait_for_streams_drain(Duration::from_millis(40), Duration::from_millis(1_000))
        .await;
    assert!(
        h_unstarted.stdout().reached_eof(),
        "drain returned before EOF"
    );
    reader.await.unwrap();
    let captured_unstarted =
        String::from_utf8_lossy(&h_unstarted.stdout().memory_head()).into_owned();
    assert_eq!(captured_unstarted, "DELAYED_READER_START\n");
}

#[tokio::test]
async fn handle_captures_raw_tap_and_releases_iocp_registrations() {
    let cmd_exe = crate::env::system_tool(&["cmd.exe"]);
    let tapped = Arc::new(Mutex::new(Vec::<u8>::new()));
    let tap_sink = Arc::clone(&tapped);
    let spec = SpawnSpec {
        executable: cmd_exe,
        args: vec![
            "/d".to_string(),
            "/c".to_string(),
            "echo tap-one& echo tap-two".to_string(),
        ],
        cwd: std::env::temp_dir(),
        env: Vec::new(),
        has_stdin: false,
        merge_stderr: true,
        use_job: true,
    };
    let spawned = spawn_process(&spec).unwrap();
    let handle = ProcessHandle::from_spawned(ProcessHandleArgs {
        spawned,
        runtime: Runtime::Bash,
        cwd: std::env::temp_dir(),
        merge_stderr: true,
        stdout_encoding: StreamEncoding::Auto,
        stderr_encoding: StreamEncoding::Auto,
        strip_ansi: true,
        spill_dir: None,
        stdout_tap: Some(RawByteTap::new(move |chunk| {
            tap_sink.lock().extend_from_slice(chunk);
        })),
        stderr_tap: None,
        stdin_bytes: None,
        temp_script: None,
    })
    .unwrap();

    let snap = handle.wait_settled().await;
    assert_eq!(snap.exit_code, 0);
    assert!(handle.pipe_guards.lock().is_empty());
    assert!(handle.job_watch.lock().is_none());

    let tap_text = String::from_utf8_lossy(&tapped.lock()).into_owned();
    assert!(tap_text.contains("tap-one"), "tap_text={tap_text:?}");
    assert!(tap_text.contains("tap-two"), "tap_text={tap_text:?}");
    let head_text = String::from_utf8_lossy(&handle.stdout().memory_head()).into_owned();
    assert_eq!(head_text, tap_text);
}

#[tokio::test]
async fn handle_falls_back_to_wait_thread_when_job_is_disabled() {
    let cmd_exe = crate::env::system_tool(&["cmd.exe"]);
    let spec = SpawnSpec {
        executable: cmd_exe,
        args: vec![
            "/d".to_string(),
            "/c".to_string(),
            "echo no-job-ok& exit 3".to_string(),
        ],
        cwd: std::env::temp_dir(),
        env: Vec::new(),
        has_stdin: false,
        merge_stderr: true,
        use_job: false,
    };
    let spawned = spawn_process(&spec).unwrap();
    let handle = ProcessHandle::from_spawned(ProcessHandleArgs {
        spawned,
        runtime: Runtime::Bash,
        cwd: std::env::temp_dir(),
        merge_stderr: true,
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

    let snap = handle.wait_settled().await;
    assert_eq!(snap.exit_code, 3);
    assert!(handle.pipe_guards.lock().is_empty());
    let out = String::from_utf8_lossy(&handle.stdout().memory_head()).into_owned();
    assert!(out.contains("no-job-ok"), "stdout={out:?}");
}

#[tokio::test]
async fn handle_streams_over_memory_cap_into_spill_via_iocp_backpressure() {
    let dir = std::env::temp_dir().join(format!("agyrs-ph-spill-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let payload_path = dir.join("payload.txt");
    let line = b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcd\n";
    let expected: Vec<u8> = line
        .iter()
        .copied()
        .cycle()
        .take(line.len() * 10_000)
        .collect();
    assert!(expected.len() > crate::shared::limits::CHANNEL_MEMORY_CAP_BYTES);
    std::fs::write(&payload_path, &expected).unwrap();

    let cmd_exe = crate::env::system_tool(&["cmd.exe"]);
    let spec = SpawnSpec {
        executable: cmd_exe,
        args: vec![
            "/d".to_string(),
            "/c".to_string(),
            "type".to_string(),
            payload_path.display().to_string(),
        ],
        cwd: std::env::temp_dir(),
        env: Vec::new(),
        has_stdin: false,
        merge_stderr: true,
        use_job: true,
    };
    let spawned = spawn_process(&spec).unwrap();
    let handle = ProcessHandle::from_spawned(ProcessHandleArgs {
        spawned,
        runtime: Runtime::Bash,
        cwd: std::env::temp_dir(),
        merge_stderr: true,
        stdout_encoding: StreamEncoding::Auto,
        stderr_encoding: StreamEncoding::Auto,
        strip_ansi: true,
        spill_dir: Some(dir.clone()),
        stdout_tap: None,
        stderr_tap: None,
        stdin_bytes: None,
        temp_script: None,
    })
    .unwrap();

    let snap = handle.wait_settled().await;
    assert_eq!(snap.exit_code, 0);
    assert!(handle.stdout().is_head_truncated());
    assert!(handle.stdout().spill_path().is_some());
    assert_eq!(handle.stdout().total_bytes(), expected.len() as u64);

    let mut reader = crate::output::RawReader::new(handle.stdout());
    assert!(reader.has_spill());
    let mut actual = Vec::new();
    reader.read_into(0, expected.len(), &mut actual);
    assert_eq!(actual.len(), expected.len());
    assert_eq!(actual, expected);
    drop(reader);

    handle.stdout().remove_spill_file();
    let _ = std::fs::remove_dir_all(&dir);
}

pub(super) struct TempDirGuard(pub(super) PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn stray_grandchild_holding_pipes_past_drain_cap_releases_iocp_resources_without_killing_grandchild()
 {
    let cmd_exe = crate::env::system_tool(&["cmd.exe"]);
    let ping_exe = crate::env::system_tool(&["ping.exe"]);
    let spec = SpawnSpec {
        executable: cmd_exe,
        args: Vec::new(),
        cwd: std::env::temp_dir(),
        env: Vec::new(),
        has_stdin: false,
        merge_stderr: false,
        use_job: true,
    };
    let spawned = crate::win32::spawn_cmd_command(
        &spec,
        &format!(r#"start "" /b "{}" -n 30 127.0.0.1"#, ping_exe.display()),
    )
    .unwrap();
    let handle = ProcessHandle::from_spawned(ProcessHandleArgs {
        spawned,
        runtime: Runtime::Bash,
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
    })
    .unwrap();

    let snap = tokio::time::timeout(Duration::from_secs(10), handle.wait_settled())
        .await
        .expect("parent cmd.exe must settle without waiting for background ping grandchild");
    assert_eq!(snap.exit_code, 0);
    assert_eq!(snap.killed_by, None);
    assert!(handle.pipe_guards.lock().is_empty());
    assert!(handle.job_watch.lock().is_none());
    assert_eq!(handle.streams_remaining.load(Ordering::Acquire), 0);
    assert_eq!(handle.blocking_pushes_in_flight.load(Ordering::Acquire), 0);
    assert!(
        handle.has_live_descendants(),
        "natural-exit background grandchild must remain alive after IOCP pipe/job release"
    );

    let stop = handle.stop(KillReason::Kill, 0).await;
    assert!(stop.stopped);
    assert!(!handle.has_live_descendants());
}

#[tokio::test]
async fn concurrent_iocp_handles_capture_all_outputs_and_release_registrations() {
    let cmd_exe = crate::env::system_tool(&["cmd.exe"]);
    let mut handles = Vec::with_capacity(crate::shared::limits::MAX_CONCURRENCY);
    for i in 0..crate::shared::limits::MAX_CONCURRENCY {
        let spec = SpawnSpec {
            executable: cmd_exe.clone(),
            args: vec![
                "/d".to_string(),
                "/c".to_string(),
                format!("echo OUT-{i}& echo ERR-{i} 1>&2"),
            ],
            cwd: std::env::temp_dir(),
            env: Vec::new(),
            has_stdin: false,
            merge_stderr: false,
            use_job: true,
        };
        let spawned = spawn_process(&spec).unwrap();
        let handle = ProcessHandle::from_spawned(ProcessHandleArgs {
            spawned,
            runtime: Runtime::Bash,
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
        })
        .unwrap();
        handles.push((i, handle));
    }

    let mut waiters = Vec::with_capacity(handles.len());
    for (i, handle) in handles {
        waiters.push(tokio::spawn(async move {
            let snap = handle.wait_settled().await;
            (i, snap, handle)
        }));
    }

    for task in waiters {
        let (i, snap, handle) = task.await.unwrap();
        assert_eq!(snap.exit_code, 0, "handle {i} exited unexpectedly");
        assert_eq!(snap.killed_by, None);
        assert!(handle.pipe_guards.lock().is_empty());
        assert!(handle.job_watch.lock().is_none());
        assert_eq!(handle.streams_remaining.load(Ordering::Acquire), 0);
        assert_eq!(handle.blocking_pushes_in_flight.load(Ordering::Acquire), 0);

        let out = String::from_utf8_lossy(&handle.stdout().memory_head()).into_owned();
        let err = String::from_utf8_lossy(&handle.stderr().memory_head()).into_owned();
        let expected_out = format!("OUT-{i}");
        let expected_err = format!("ERR-{i}");
        assert!(
            out.lines().any(|line| line.trim() == expected_out),
            "handle {i} missing {expected_out}: stdout={out:?}"
        );
        assert!(
            err.lines().any(|line| line.trim() == expected_err),
            "handle {i} missing {expected_err}: stderr={err:?}"
        );
    }
}

#[tokio::test]
async fn large_spill_output_over_1mib_uses_backpressure_without_truncating_or_stalling_peers() {
    let dir_guard = TempDirGuard(
        std::env::temp_dir().join(format!("agyrs-ph-spill-1mib-{}", uuid::Uuid::new_v4())),
    );
    let dir = dir_guard.0.clone();
    std::fs::create_dir_all(&dir).unwrap();

    let payload_path = dir.join("payload.txt");
    let mut expected = Vec::with_capacity(24_000 * 56);
    for idx in 0..24_000usize {
        use std::io::Write as _;
        writeln!(
            &mut expected,
            "LINE_{idx:05}_PADDING_0123456789ABCDEF0123456789ABCDEF\r"
        )
        .unwrap();
    }
    assert!(
        expected.len() > 1_200_000,
        "expected payload > 1.2 MiB, got {}",
        expected.len()
    );
    std::fs::write(&payload_path, &expected).unwrap();

    let cmd_exe = crate::env::system_tool(&["cmd.exe"]);
    let heavy_spawned = spawn_process(&SpawnSpec {
        executable: cmd_exe.clone(),
        args: vec![
            "/d".to_string(),
            "/c".to_string(),
            "type".to_string(),
            payload_path.display().to_string(),
        ],
        cwd: std::env::temp_dir(),
        env: Vec::new(),
        has_stdin: false,
        merge_stderr: true,
        use_job: true,
    })
    .unwrap();
    let heavy_handle = ProcessHandle::from_spawned(ProcessHandleArgs {
        spawned: heavy_spawned,
        runtime: Runtime::Bash,
        cwd: std::env::temp_dir(),
        merge_stderr: true,
        stdout_encoding: StreamEncoding::Auto,
        stderr_encoding: StreamEncoding::Auto,
        strip_ansi: true,
        spill_dir: Some(dir.clone()),
        stdout_tap: None,
        stderr_tap: None,
        stdin_bytes: None,
        temp_script: None,
    })
    .unwrap();

    let peer_start = Instant::now();
    let peer_spawned = spawn_process(&SpawnSpec {
        executable: cmd_exe,
        args: vec![
            "/d".to_string(),
            "/c".to_string(),
            "echo PEER_OK".to_string(),
        ],
        cwd: std::env::temp_dir(),
        env: Vec::new(),
        has_stdin: false,
        merge_stderr: false,
        use_job: true,
    })
    .unwrap();
    let peer_handle = ProcessHandle::from_spawned(ProcessHandleArgs {
        spawned: peer_spawned,
        runtime: Runtime::Bash,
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
    })
    .unwrap();

    let (peer_snap, heavy_snap) =
        tokio::join!(peer_handle.wait_settled(), heavy_handle.wait_settled());
    let peer_elapsed = peer_start.elapsed();
    assert_eq!(peer_snap.exit_code, 0);
    assert_eq!(peer_snap.killed_by, None);
    assert!(peer_handle.pipe_guards.lock().is_empty());
    assert!(peer_handle.job_watch.lock().is_none());
    assert_eq!(peer_handle.streams_remaining.load(Ordering::Acquire), 0);
    assert_eq!(
        peer_handle
            .blocking_pushes_in_flight
            .load(Ordering::Acquire),
        0
    );
    let peer_out = String::from_utf8_lossy(&peer_handle.stdout().memory_head()).into_owned();
    assert!(peer_out.contains("PEER_OK"), "peer stdout={peer_out:?}");
    assert!(
        peer_elapsed < Duration::from_secs(5),
        "peer handle stalled under heavy spill load: {peer_elapsed:?}"
    );

    assert_eq!(heavy_snap.exit_code, 0);
    assert_eq!(heavy_snap.killed_by, None);
    assert!(heavy_handle.pipe_guards.lock().is_empty());
    assert!(heavy_handle.job_watch.lock().is_none());
    assert_eq!(heavy_handle.streams_remaining.load(Ordering::Acquire), 0);
    assert_eq!(
        heavy_handle
            .blocking_pushes_in_flight
            .load(Ordering::Acquire),
        0
    );
    assert!(heavy_handle.stdout().total_bytes() > 1_048_576);
    assert_eq!(heavy_handle.stdout().total_bytes(), expected.len() as u64);

    let spill_path = heavy_handle
        .stdout()
        .spill_path()
        .expect("spill_path must be populated above memory cap");
    assert!(spill_path.is_file(), "missing spill file at {spill_path:?}");
    let spill_bytes = std::fs::read(&spill_path).unwrap();
    assert_eq!(
        spill_bytes.len() as u64,
        heavy_handle.stdout().total_bytes(),
        "spill file byte count mismatch"
    );
    assert_eq!(spill_bytes, expected);

    let mut reader = crate::output::RawReader::new(heavy_handle.stdout());
    assert!(reader.has_spill());
    let mut actual = Vec::with_capacity(expected.len());
    reader.read_into(0, expected.len(), &mut actual);
    assert_eq!(actual, expected);
    drop(reader);

    heavy_handle.stdout().remove_spill_file();
    drop(dir_guard);
}

#[tokio::test]
async fn completing_a_counted_push_leaves_time_for_the_rearmed_read() {
    let h = make_drain_test_handle_with(1, None, 0);
    // The channel records a chunk before its blocking tap returns and rearms the pipe.
    h.note_blocking_push_started();
    h.stdout().push(b"first\n");
    let writer = Arc::clone(&h);
    let task = tokio::spawn(async move {
        writer.note_blocking_push_finished();
        tokio::time::sleep(Duration::from_millis(130)).await;
        writer.stdout().push(b"last\n");
        writer.stdout().finish();
        writer.note_stream_eof();
    });
    h.wait_for_streams_drain(Duration::from_millis(100), Duration::from_secs(1))
        .await;
    assert!(
        h.stdout().reached_eof(),
        "closed the pipe before the rearmed read"
    );
    assert_eq!(h.stdout().memory_head(), b"first\nlast\n");
    task.await.unwrap();
}

#[tokio::test]
async fn slow_blocking_pipe_push_is_not_dropped_by_idle_drain_or_early_eof() {
    use crate::win32::register_overlapped_pipe;

    // 1. In-flight offloaded push keeps `wait_for_streams_drain` alive past `idle_budget` even without Job.
    let h_idle = make_drain_test_handle_with(1, None, 0);
    h_idle.note_blocking_push_started();
    let h_finish = Arc::clone(&h_idle);
    let pusher = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(120)).await;
        h_finish.stdout().push(b"OFFLOADED_BEFORE_IDLE_CUTOFF\n");
        h_finish.note_blocking_push_finished();
        h_finish.stdout().finish();
        h_finish.note_stream_eof();
    });
    h_idle
        .wait_for_streams_drain(Duration::from_millis(40), Duration::from_millis(1_000))
        .await;
    assert!(h_idle.stdout().reached_eof(), "drain returned before EOF");
    pusher.await.unwrap();
    let captured = String::from_utf8_lossy(&h_idle.stdout().memory_head()).into_owned();
    assert_eq!(captured, "OFFLOADED_BEFORE_IDLE_CUTOFF\n");

    // 2. Cancelling the IOCP pipe while an offloaded `spawn_blocking` raw_tap push is slow
    //    must wait for `push` before calling `channel.finish()` and never drop the chunk.
    let tapped = Arc::new(Mutex::new(Vec::<u8>::new()));
    let tap_sink = Arc::clone(&tapped);
    let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
    let gate_rx = Arc::new(Mutex::new(Some(gate_rx)));
    let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
    let started_tx = Arc::new(Mutex::new(Some(started_tx)));

    let tap = RawByteTap::new(move |bytes: &[u8]| {
        if let Some(tx) = started_tx.lock().take() {
            let _ = tx.send(());
        }
        if let Some(rx) = gate_rx.lock().take() {
            let _ = rx.recv_timeout(Duration::from_secs(3));
        }
        tap_sink.lock().extend_from_slice(bytes);
    });

    let cmd_exe = crate::env::system_tool(&["cmd.exe"]);
    let ping_exe = crate::env::system_tool(&["ping.exe"]);
    let spawned = crate::win32::spawn_cmd_command(
        &SpawnSpec {
            executable: cmd_exe,
            args: Vec::new(),
            cwd: std::env::temp_dir(),
            env: Vec::new(),
            has_stdin: false,
            merge_stderr: true,
            use_job: true,
        },
        &format!(
            r#"echo CANCEL_RACE_CHUNK&"{}" -n 10 127.0.0.1 >nul"#,
            ping_exe.display()
        ),
    )
    .expect("spawn child keeping stdout pipe open");

    let h_cancel = Arc::new(ProcessHandle {
        pid: spawned.pid,
        runtime: Runtime::Bash,
        failure_hints: FailureHintSettings::default(),
        cwd: std::env::temp_dir(),
        merge_stderr: true,
        stdout: OutputChannel::with_config(crate::output::ChannelConfig {
            encoding: StreamEncoding::Auto,
            strip_ansi: true,
            raw_tap: Some(tap),
            ..crate::output::ChannelConfig::default()
        }),
        stderr: OutputChannel::new(StreamEncoding::Auto, true),
        started_at: Timestamp::now(),
        started_instant: Instant::now(),
        job: None,
        pipe_guards: Mutex::new(Vec::new()),
        job_watch: Mutex::new(None),
        temp_script: Mutex::new(None),
        state: Mutex::new(HandleState {
            lifecycle: LifecycleState::Draining,
            direct_exited: true,
            raw_exit_code: Some(0),
            killed_by: None,
            kill_failed: false,
            kill_pending: false,
            kill_queued: 0,
            kill_attempt: 0,
            stop_method: None,
            requested_timeout_ms: 0,
            active_timeout_ms: 0,
            timeout_gen: 0,
            settled_snapshot: None,
        }),
        timeout_task: Mutex::new(None),
        streams_remaining: AtomicUsize::new(1),
        readers_pending: AtomicUsize::new(1),
        blocking_pushes_in_flight: AtomicUsize::new(0),
        streams_done_notify: Notify::new(),
        blocking_pushes_done: Notify::new(),
        done_tx: watch::channel(None).0,
        done_rx: watch::channel(None).1,
        kill_fail_tx: watch::channel(0).0,
        kill_fail_rx: watch::channel(0).1,
        stop_in_flight_tx: watch::channel(false).0,
        stop_in_flight_rx: watch::channel(false).1,
        stop_gate: stop::StopGate::default(),
    });

    let sink = super::iocp::ChannelPipeSink::new(
        h_cancel.stdout().clone(),
        Arc::downgrade(&h_cancel),
        Some(tokio::runtime::Handle::current()),
    );
    let guard = register_overlapped_pipe(spawned.stdout, Box::new(sink)).expect("register pipe");

    // Wait until the slow `raw_tap` inside `spawn_blocking` is actively running.
    started_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("spawn_blocking push must start");

    // Trigger `CancelPipe` while child still holds the write end open and `spawn_blocking` is paused mid-push.
    guard.cancel();
    std::thread::sleep(Duration::from_millis(30));

    let waiter_handle = Arc::clone(&h_cancel);
    let waiter = tokio::spawn(async move {
        waiter_handle
            .wait_for_cancelled_streams_and_pushes(Duration::from_secs(2))
            .await;
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(
        !waiter.is_finished(),
        "must wait for in-flight push before finishing"
    );
    assert_eq!(h_cancel.streams_remaining.load(Ordering::Acquire), 1);
    assert_eq!(
        h_cancel.blocking_pushes_in_flight.load(Ordering::Acquire),
        1
    );

    // Unblock the slow `spawn_blocking` push; chunk must land in both raw_tap and OutputChannel.
    let _ = gate_tx.send(());
    waiter.await.unwrap();

    if let Some(job) = spawned.job {
        let _ = job.terminate(1);
    }
    drop(spawned.process_handle);

    assert_eq!(h_cancel.streams_remaining.load(Ordering::Acquire), 0);
    assert_eq!(
        h_cancel.blocking_pushes_in_flight.load(Ordering::Acquire),
        0
    );
    assert!(
        !h_cancel.stdout().reached_eof(),
        "cancelled push cannot certify EOF"
    );
    assert!(matches!(
        tapped.lock().as_slice(),
        b"CANCEL_RACE_CHUNK\n" | b"CANCEL_RACE_CHUNK\r\n"
    ));
    assert!(matches!(
        h_cancel.stdout().memory_head().as_slice(),
        b"CANCEL_RACE_CHUNK\n" | b"CANCEL_RACE_CHUNK\r\n"
    ));
}
