use super::*;
use crate::win32::iocp_pipe::create_overlapped_pipe_pair;
use crate::win32::spawn::{SpawnSpec, spawn_process, wait_process_handle};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Barrier, mpsc};
use std::time::{Duration, Instant};

pub(super) static REACTOR_TEST_SERIAL: Mutex<()> = Mutex::new(());

pub(super) fn wait_for_reactor_idle(timeout: Duration) -> IocpReactorStats {
    let deadline = Instant::now() + timeout;
    loop {
        let stats = iocp_reactor_stats();
        if !stats.worker_running && stats.active_pipes == 0 && stats.active_jobs == 0 {
            return stats;
        }
        if Instant::now() >= deadline {
            return stats;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn wait_for_active_worker(timeout: Duration) -> IocpReactorStats {
    let deadline = Instant::now() + timeout;
    loop {
        let stats = iocp_reactor_stats();
        if stats.worker_running && (stats.active_pipes > 0 || stats.active_jobs > 0) {
            return stats;
        }
        if Instant::now() >= deadline {
            return stats;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn system_exe(name: &str) -> PathBuf {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    PathBuf::from(root).join("System32").join(name)
}

enum PipeEvent {
    Armed,
    Data(Vec<u8>, PipeRearmHandle),
    Eof,
}

struct ChannelPipeSink {
    tx: mpsc::Sender<PipeEvent>,
    auto_rearm: bool,
}

impl PipeEventSink for ChannelPipeSink {
    fn on_armed(&self) {
        let _ = self.tx.send(PipeEvent::Armed);
    }

    fn on_data(&self, chunk: &[u8], rearm: PipeRearmHandle) -> bool {
        let _ = self.tx.send(PipeEvent::Data(chunk.to_vec(), rearm));
        self.auto_rearm
    }

    fn on_eof(&self) {
        let _ = self.tx.send(PipeEvent::Eof);
    }
}

enum JobEvent {
    TargetExit(i32),
    ActiveZero,
}

struct ChannelJobSink {
    tx: mpsc::Sender<JobEvent>,
}

impl JobWatchSink for ChannelJobSink {
    fn on_target_exit(&self, exit_code: i32) {
        let _ = self.tx.send(JobEvent::TargetExit(exit_code));
    }

    fn on_active_zero(&self) {
        let _ = self.tx.send(JobEvent::ActiveZero);
    }
}

struct InterruptedPipe {
    tx: mpsc::Sender<&'static str>,
    panic_on_arm: bool,
}

impl PipeEventSink for InterruptedPipe {
    fn on_armed(&self) {
        assert!(!self.panic_on_arm, "controlled sink failure");
    }

    fn on_data(&self, _: &[u8], _: PipeRearmHandle) -> bool {
        self.tx.send("paused").unwrap();
        false
    }

    fn on_eof(&self) {
        self.tx.send("unexpected EOF").unwrap();
    }

    fn on_interrupted(&self) {
        self.tx.send("interrupted").unwrap();
        assert!(!self.panic_on_arm, "controlled failure during cleanup");
    }
}

pub(super) fn test_pipe(
    reactor: &IocpReactor,
    panic_on_arm: bool,
) -> (ReactorCmd, OwnedHandle, mpsc::Receiver<&'static str>) {
    let (pipe, writer) = create_overlapped_pipe_pair().unwrap();
    let key = alloc_key(TAG_PIPE).unwrap();
    let (tx, rx) = mpsc::channel();
    let cmd = ReactorCmd::RegisterPipe {
        key,
        handle: bind_pipe(reactor, pipe, key).unwrap(),
        sink: Box::new(InterruptedPipe { tx, panic_on_arm }),
    };
    (cmd, writer, rx)
}

fn test_job() -> (ReactorCmd, mpsc::Receiver<JobEvent>) {
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE};

    // An owned handle to this test process is deterministically unsignalled throughout the test.
    let pid = std::process::id();
    // SAFETY: `pid` is our own process and the handle is requested with wait access only.
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    // SAFETY: Ownership of the returned process handle is transferred exactly once.
    let process = unsafe { OwnedHandle::from_raw(handle) }.expect("open test process");
    let (tx, rx) = mpsc::channel();
    let cmd = ReactorCmd::RegisterJob {
        key: alloc_key(TAG_JOB).unwrap(),
        slot: JobSlot::new(pid, Arc::new(process), Arc::new(ChannelJobSink { tx })),
        initial_active_zero: false,
        target_left_job: false,
    };
    (cmd, rx)
}

#[test]
fn iocp_failed_dequeue_interrupts_active_paused_and_pending_waiters_then_reaps_exact_reads() {
    let reactor = IocpReactor::new().unwrap();
    let (reading, _open_writer, read_rx) = test_pipe(&reactor, false);
    let (paused, writer, paused_rx) = test_pipe(&reactor, false);
    let mut writer = writer.into_file();
    writer.write_all(b"pause").unwrap();
    let (job, job_rx) = test_job();
    let (pending, _pending_writer, pending_rx) = test_pipe(&reactor, false);
    let (pending_job, pending_job_rx) = test_job();
    let (cancelled_job, cancelled_rx) = test_job();
    let ReactorCmd::RegisterJob { slot, .. } = &cancelled_job else {
        unreachable!()
    };
    slot.cancelled.store(true, Ordering::Release);
    {
        let mut shared = reactor.shared.lock();
        shared.worker_running = true;
        shared
            .pending_cmds
            .extend([reading, paused, job, cancelled_job]);
    }

    let mut pending = Some([pending, pending_job]);
    let mut calls = 0;
    worker::run(&reactor, |_| {
        calls += 1;
        if calls == 1 {
            return dequeue(&reactor, 2_000);
        }
        // These registrations race with a failed GQCS, then the drain also loses its port.
        if let Some(commands) = pending.take() {
            reactor.shared.lock().pending_cmds.extend(commands);
        }
        None
    });
    assert_eq!(calls, 3);
    assert_eq!(paused_rx.try_recv().unwrap(), "paused");
    for rx in [read_rx, paused_rx, pending_rx] {
        assert_eq!(rx.try_recv().unwrap(), "interrupted");
        assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    }
    for rx in [job_rx, pending_job_rx] {
        assert!(matches!(rx.try_recv(), Ok(JobEvent::TargetExit(-1))));
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
    }
    assert!(matches!(
        cancelled_rx.try_recv(),
        Err(mpsc::TryRecvError::Disconnected)
    ));

    let (key, pointer) = {
        let mut shared = reactor.shared.lock();
        assert!(!shared.worker_running);
        assert_eq!(shared.active_jobs, 0);
        assert_eq!(shared.active_pipes, 1);
        assert_eq!(shared.undrained.len(), 1);
        shared.worker_running = true;
        let (&key, read) = shared.undrained.iter().next().unwrap();
        (key, read.overlapped_ptr())
    };
    // Neither a wrong key nor a wrong pointer may release the read. A real cancelled read
    // still has an error *and* a non-null OVERLAPPED, even while the write end stays open.
    let mut packets = 0;
    worker::run(&reactor, |_| {
        packets += 1;
        match packets {
            1 | 2 => Some(worker::Completion {
                key: if packets == 1 { key + 4 } else { key },
                bytes: 0,
                ov_ptr: if packets == 1 {
                    pointer
                } else {
                    ptr::null_mut()
                },
                error: None,
            }),
            _ => dequeue(&reactor, 2_000),
        }
    });
    assert_eq!(packets, 3);
    let shared = reactor.shared.lock();
    assert!(shared.undrained.is_empty());
    assert!(shared.pending_cmds.is_empty());
    assert_eq!(shared.active_pipes, 0);
    assert!(!shared.worker_running);
}

#[test]
fn iocp_failed_dequeue_after_cancel_does_not_notify_again_before_reaping() {
    let reactor = IocpReactor::new().unwrap();
    let (reading, _writer, rx) = test_pipe(&reactor, false);
    let ReactorCmd::RegisterPipe { key, .. } = &reading else {
        unreachable!()
    };
    let cancel = ReactorCmd::CancelPipe(*key);
    {
        let mut shared = reactor.shared.lock();
        shared.worker_running = true;
        shared.pending_cmds.extend([reading, cancel]);
    }
    let mut calls = 0;
    worker::run(&reactor, |_| {
        calls += 1;
        if calls == 1 {
            None
        } else {
            dequeue(&reactor, 2_000)
        }
    });
    assert_eq!(calls, 2);
    assert_eq!(rx.try_recv().unwrap(), "interrupted");
    assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    let shared = reactor.shared.lock();
    assert!(shared.undrained.is_empty());
    assert_eq!(shared.active_pipes, 0);
    assert!(!shared.worker_running);
}

#[test]
fn iocp_panicking_sink_preserves_the_rest_of_the_batch_and_drains_issued_reads() {
    let reactor = IocpReactor::new().unwrap();
    let (reading, _writer, read_rx) = test_pipe(&reactor, false);
    let (panicking, _bad_writer, panic_rx) = test_pipe(&reactor, true);
    let (queued, _queued_writer, queued_rx) = test_pipe(&reactor, false);
    let (job, job_rx) = test_job();
    {
        let mut shared = reactor.shared.lock();
        shared.worker_running = true;
        shared
            .pending_cmds
            .extend([reading, panicking, queued, job]);
    }
    worker::run(&reactor, |_| dequeue(&reactor, 2_000));
    for rx in [read_rx, panic_rx, queued_rx] {
        assert_eq!(rx.try_recv().unwrap(), "interrupted");
        assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    }
    assert!(matches!(job_rx.try_recv(), Ok(JobEvent::TargetExit(-1))));
    let shared = reactor.shared.lock();
    assert!(shared.undrained.is_empty());
    assert_eq!(shared.active_pipes, 0);
    assert!(!shared.worker_running);
}

#[test]
fn iocp_pipe_streams_chunks_and_emits_eof_on_close() {
    let _serial = REACTOR_TEST_SERIAL.lock();
    let _ = wait_for_reactor_idle(Duration::from_secs(2));

    let (pipe, write_handle) = create_overlapped_pipe_pair().expect("create pipe pair");
    let (tx, rx) = mpsc::channel();
    let _reg = register_overlapped_pipe(
        pipe,
        Box::new(ChannelPipeSink {
            tx,
            auto_rearm: true,
        }),
    )
    .expect("register overlapped pipe");

    assert!(matches!(
        rx.recv_timeout(Duration::from_secs(2)).expect("armed"),
        PipeEvent::Armed
    ));

    let mut writer = write_handle.into_file();
    writer.write_all(b"alpha-").expect("write chunk 1");
    writer.flush().expect("flush chunk 1");
    std::thread::sleep(Duration::from_millis(20));
    writer.write_all(b"omega").expect("write chunk 2");
    writer.flush().expect("flush chunk 2");
    drop(writer);

    let mut collected = Vec::new();
    let mut eof_count = 0usize;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(PipeEvent::Data(bytes, _)) => collected.extend_from_slice(&bytes),
            Ok(PipeEvent::Eof) => {
                eof_count += 1;
                break;
            }
            Ok(PipeEvent::Armed) => panic!("unexpected duplicate on_armed"),
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    assert_eq!(eof_count, 1);
    assert_eq!(collected, b"alpha-omega");

    let idle = wait_for_reactor_idle(Duration::from_secs(2));
    assert_eq!(
        idle,
        IocpReactorStats {
            active_pipes: 0,
            active_jobs: 0,
            worker_running: false,
        }
    );
}

#[test]
fn iocp_pipe_manual_backpressure_pauses_until_rearm() {
    let _serial = REACTOR_TEST_SERIAL.lock();
    let _ = wait_for_reactor_idle(Duration::from_secs(2));

    let (pipe, write_handle) = create_overlapped_pipe_pair().expect("create pipe pair");
    let (tx, rx) = mpsc::channel();
    let _reg = register_overlapped_pipe(
        pipe,
        Box::new(ChannelPipeSink {
            tx,
            auto_rearm: false,
        }),
    )
    .expect("register overlapped pipe");

    assert!(matches!(
        rx.recv_timeout(Duration::from_secs(2)).expect("armed"),
        PipeEvent::Armed
    ));

    let mut writer = write_handle.into_file();
    writer.write_all(b"chunk-one").expect("write chunk 1");
    writer.flush().expect("flush chunk 1");

    let rearm1 = match rx.recv_timeout(Duration::from_secs(2)).expect("chunk 1") {
        PipeEvent::Data(bytes, rearm) => {
            assert_eq!(bytes, b"chunk-one");
            rearm
        }
        PipeEvent::Armed | PipeEvent::Eof => panic!("expected first data chunk"),
    };

    writer.write_all(b"chunk-two").expect("write chunk 2");
    writer.flush().expect("flush chunk 2");

    // Must remain paused while `rearm1` has not been invoked.
    assert!(
        matches!(
            rx.recv_timeout(Duration::from_millis(120)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ),
        "reactor must pause reads when on_data returns false"
    );

    rearm1.rearm();
    let rearm2 = match rx.recv_timeout(Duration::from_secs(2)).expect("chunk 2") {
        PipeEvent::Data(bytes, rearm) => {
            assert_eq!(bytes, b"chunk-two");
            rearm
        }
        PipeEvent::Armed | PipeEvent::Eof => panic!("expected second data chunk"),
    };

    drop(writer);
    rearm2.rearm();
    assert!(matches!(
        rx.recv_timeout(Duration::from_secs(2)).expect("eof"),
        PipeEvent::Eof
    ));

    let idle = wait_for_reactor_idle(Duration::from_secs(2));
    assert_eq!(
        idle,
        IocpReactorStats {
            active_pipes: 0,
            active_jobs: 0,
            worker_running: false,
        }
    );
}

#[test]
fn iocp_pipe_cancel_io_ex_aborts_open_writer_and_drains_to_idle() {
    let _serial = REACTOR_TEST_SERIAL.lock();
    let _ = wait_for_reactor_idle(Duration::from_secs(2));

    let (pipe, write_handle) = create_overlapped_pipe_pair().expect("create pipe pair");
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let writer_armed = Arc::new(Barrier::new(2));
    let writer_armed_bg = Arc::clone(&writer_armed);

    let writer_thread = std::thread::spawn(move || {
        let mut writer = write_handle.into_file();
        writer.write_all(b"hi").expect("initial write");
        writer.flush().expect("initial flush");
        writer_armed_bg.wait();
        let _ = release_rx.recv_timeout(Duration::from_secs(5));
        drop(writer);
    });

    let (tx, rx) = mpsc::channel();
    let reg = register_overlapped_pipe(
        pipe,
        Box::new(ChannelPipeSink {
            tx,
            auto_rearm: true,
        }),
    )
    .expect("register overlapped pipe");

    assert!(matches!(
        rx.recv_timeout(Duration::from_secs(2)).expect("armed"),
        PipeEvent::Armed
    ));
    writer_armed.wait();
    assert!(matches!(
        rx.recv_timeout(Duration::from_secs(2)).expect("initial data"),
        PipeEvent::Data(bytes, _) if bytes == b"hi"
    ));

    // Wait briefly so the re-armed `ReadFile` enters the kernel on the open pipe.
    std::thread::sleep(Duration::from_millis(25));
    reg.cancel();

    assert!(matches!(
        rx.recv_timeout(Duration::from_secs(1))
            .expect("prompt EOF after cancel while writer is still open"),
        PipeEvent::Eof
    ));

    let idle = wait_for_reactor_idle(Duration::from_secs(2));
    assert_eq!(
        idle,
        IocpReactorStats {
            active_pipes: 0,
            active_jobs: 0,
            worker_running: false,
        }
    );

    let _ = release_tx.send(());
    writer_thread.join().expect("writer thread join");
}

#[test]
fn iocp_worker_restarts_cleanly_across_zero_one_zero_one_cycles() {
    let _serial = REACTOR_TEST_SERIAL.lock();
    let idle0 = wait_for_reactor_idle(Duration::from_secs(2));
    assert_eq!(
        idle0,
        IocpReactorStats {
            active_pipes: 0,
            active_jobs: 0,
            worker_running: false,
        }
    );

    for cycle in 0..2 {
        let (pipe, write_handle) = create_overlapped_pipe_pair().expect("create pipe pair");
        let (tx, rx) = mpsc::channel();
        let _reg = register_overlapped_pipe(
            pipe,
            Box::new(ChannelPipeSink {
                tx,
                auto_rearm: true,
            }),
        )
        .expect("register pipe");

        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(2)).expect("armed"),
            PipeEvent::Armed
        ));
        let active = wait_for_active_worker(Duration::from_secs(2));
        assert!(
            active.worker_running,
            "cycle {cycle}: expected worker_running"
        );
        assert_eq!(active.active_pipes, 1);

        let mut writer = write_handle.into_file();
        let payload = format!("cycle-{cycle}");
        writer.write_all(payload.as_bytes()).expect("write");
        writer.flush().expect("flush");
        drop(writer);

        let mut received = Vec::new();
        loop {
            match rx.recv_timeout(Duration::from_secs(2)).expect("pipe event") {
                PipeEvent::Data(chunk, _) => received.extend_from_slice(&chunk),
                PipeEvent::Eof => break,
                PipeEvent::Armed => {}
            }
        }
        assert_eq!(received, payload.as_bytes());

        let idle = wait_for_reactor_idle(Duration::from_secs(2));
        assert_eq!(
            idle,
            IocpReactorStats {
                active_pipes: 0,
                active_jobs: 0,
                worker_running: false,
            }
        );
    }
}

#[test]
fn iocp_job_watch_tracks_exit_terminate_already_exited_and_unregister() {
    let _serial = REACTOR_TEST_SERIAL.lock();
    let _ = wait_for_reactor_idle(Duration::from_secs(2));

    // 1. Natural fast exit with exit code 7.
    let fast_spec = SpawnSpec {
        executable: system_exe("cmd.exe"),
        args: vec!["/d".to_string(), "/c".to_string(), "exit 7".to_string()],
        cwd: std::env::temp_dir(),
        env: Vec::new(),
        has_stdin: false,
        merge_stderr: true,
        use_job: true,
    };
    let fast_child = spawn_process(&fast_spec).expect("spawn cmd exit 7");
    let fast_job = fast_child.job.as_ref().expect("CommandJob attached");
    let fast_proc = Arc::new(fast_child.process_handle);
    let (tx1, rx1) = mpsc::channel();
    let reg1 = register_job_watch(
        fast_job,
        fast_child.pid,
        Arc::clone(&fast_proc),
        Box::new(ChannelJobSink { tx: tx1 }),
    )
    .expect("register job watch for fast exit");

    let mut exit_code_1 = None;
    let mut active_zero_1 = false;
    let deadline1 = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline1 && (exit_code_1.is_none() || !active_zero_1) {
        match rx1.recv_timeout(Duration::from_millis(200)) {
            Ok(JobEvent::TargetExit(code)) => exit_code_1 = Some(code),
            Ok(JobEvent::ActiveZero) => active_zero_1 = true,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    assert_eq!(exit_code_1, Some(7));
    assert!(active_zero_1);

    let stats_before_unreg = wait_for_active_worker(Duration::from_secs(1));
    assert_eq!(stats_before_unreg.active_jobs, 1);
    reg1.unregister();
    assert_eq!(
        wait_for_reactor_idle(Duration::from_secs(2)),
        IocpReactorStats {
            active_pipes: 0,
            active_jobs: 0,
            worker_running: false,
        }
    );

    // 2. Forced termination via CommandJob::terminate(99).
    let long_spec = SpawnSpec {
        executable: system_exe("ping.exe"),
        args: vec!["-n".to_string(), "30".to_string(), "127.0.0.1".to_string()],
        cwd: std::env::temp_dir(),
        env: Vec::new(),
        has_stdin: false,
        merge_stderr: true,
        use_job: true,
    };
    let long_child = spawn_process(&long_spec).expect("spawn ping");
    let long_job = long_child.job.as_ref().expect("CommandJob attached");
    let long_proc = Arc::new(long_child.process_handle);
    let (tx2, rx2) = mpsc::channel();
    let reg2 = register_job_watch(
        long_job,
        long_child.pid,
        Arc::clone(&long_proc),
        Box::new(ChannelJobSink { tx: tx2 }),
    )
    .expect("register job watch for terminate");

    long_job.terminate(99).expect("terminate job");
    let mut exit_code_2 = None;
    let mut active_zero_2 = false;
    let deadline2 = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline2 && (exit_code_2.is_none() || !active_zero_2) {
        match rx2.recv_timeout(Duration::from_millis(200)) {
            Ok(JobEvent::TargetExit(code)) => exit_code_2 = Some(code),
            Ok(JobEvent::ActiveZero) => active_zero_2 = true,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    assert_eq!(exit_code_2, Some(99));
    assert!(active_zero_2);
    drop(reg2);
    assert_eq!(
        wait_for_reactor_idle(Duration::from_secs(2)),
        IocpReactorStats {
            active_pipes: 0,
            active_jobs: 0,
            worker_running: false,
        }
    );

    // 3. Process already exited BEFORE register_job_watch is called (spawn-to-associate race window).
    let exited_spec = SpawnSpec {
        executable: system_exe("cmd.exe"),
        args: vec!["/d".to_string(), "/c".to_string(), "exit 42".to_string()],
        cwd: std::env::temp_dir(),
        env: Vec::new(),
        has_stdin: false,
        merge_stderr: true,
        use_job: true,
    };
    let exited_child = spawn_process(&exited_spec).expect("spawn cmd exit 42");
    assert_eq!(
        wait_process_handle(&exited_child.process_handle).expect("wait exit 42"),
        42
    );
    let exited_job = exited_child.job.as_ref().expect("CommandJob attached");
    let exited_proc = Arc::new(exited_child.process_handle);
    let (tx3, rx3) = mpsc::channel();
    let reg3 = register_job_watch(
        exited_job,
        exited_child.pid,
        Arc::clone(&exited_proc),
        Box::new(ChannelJobSink { tx: tx3 }),
    )
    .expect("register job watch after process already exited");

    let mut exit_code_3 = None;
    let mut active_zero_3 = false;
    let deadline3 = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline3 && (exit_code_3.is_none() || !active_zero_3) {
        match rx3.recv_timeout(Duration::from_millis(200)) {
            Ok(JobEvent::TargetExit(code)) => exit_code_3 = Some(code),
            Ok(JobEvent::ActiveZero) => active_zero_3 = true,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    assert_eq!(exit_code_3, Some(42));
    assert!(active_zero_3);
    reg3.unregister();
    assert_eq!(
        wait_for_reactor_idle(Duration::from_secs(2)),
        IocpReactorStats {
            active_pipes: 0,
            active_jobs: 0,
            worker_running: false,
        }
    );

    // 4. Re-associating an already-bound CommandJob fails in SetInformationJobObject without waking the worker.
    let sink4 = Box::new(ChannelJobSink {
        tx: mpsc::channel().0,
    });
    assert!(
        register_job_watch(exited_job, exited_child.pid, exited_proc, sink4).is_err(),
        "second SetInformationJobObject on same CommandJob must fail"
    );
    assert_eq!(
        iocp_reactor_stats(),
        IocpReactorStats {
            active_pipes: 0,
            active_jobs: 0,
            worker_running: false,
        }
    );

    // 5. Target exits before `register_job_watch` while a background descendant keeps active_processes > 0.
    let parent_with_bg_spec = SpawnSpec {
        executable: system_exe("cmd.exe"),
        args: vec![
            "/d".to_string(),
            "/c".to_string(),
            "start /b cmd /d /c ping -n 4 127.0.0.1 >nul & exit 13".to_string(),
        ],
        cwd: std::env::temp_dir(),
        env: Vec::new(),
        has_stdin: false,
        merge_stderr: true,
        use_job: true,
    };
    let bg_child = spawn_process(&parent_with_bg_spec).expect("spawn parent with bg descendant");
    assert_eq!(
        wait_process_handle(&bg_child.process_handle).expect("wait parent exit 13"),
        13
    );
    let bg_job = bg_child.job.as_ref().expect("CommandJob attached");
    assert!(
        bg_job.active_processes().unwrap_or(0) > 0,
        "expected live background descendant inside CommandJob"
    );
    let bg_proc = Arc::new(bg_child.process_handle);
    let (tx5, rx5) = mpsc::channel();
    let reg5 = register_job_watch(
        bg_job,
        bg_child.pid,
        Arc::clone(&bg_proc),
        Box::new(ChannelJobSink { tx: tx5 }),
    )
    .expect("register job watch after target exited with live descendant");
    let mut exit_code_5 = None;
    let deadline5 = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline5 {
        match rx5.recv_timeout(Duration::from_millis(200)) {
            Ok(JobEvent::TargetExit(code)) => {
                exit_code_5 = Some(code);
                break;
            }
            Ok(JobEvent::ActiveZero) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    assert_eq!(exit_code_5, Some(13));
    let _ = bg_job.terminate(1);
    reg5.unregister();
    assert_eq!(
        wait_for_reactor_idle(Duration::from_secs(2)),
        IocpReactorStats {
            active_pipes: 0,
            active_jobs: 0,
            worker_running: false,
        }
    );
}
