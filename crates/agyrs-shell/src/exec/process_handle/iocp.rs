//! IOCP pipe and Job Object event sinks bridging Win32 completion callbacks to [`ProcessHandle`].

use super::ProcessHandle;
use crate::output::OutputChannel;
use crate::win32::{
    CommandJob, JobWatchRegistration, JobWatchSink, OverlappedPipe, OwnedHandle, PipeEventSink,
    PipeRearmHandle, PipeRegistration, register_job_watch, register_overlapped_pipe,
    wait_process_handle,
};
use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::sync::oneshot;

struct ChannelSinkShared {
    channel: OutputChannel,
    handle: Weak<ProcessHandle>,
    io_in_flight: AtomicBool,
    eof_pending: AtomicBool,
    interrupted: AtomicBool,
    eof_finalized: AtomicBool,
}

impl ChannelSinkShared {
    fn finalize_eof_once(&self, can_flush: bool) {
        if !self.eof_finalized.swap(true, Ordering::AcqRel) {
            if !can_flush {
                self.channel.interrupt_without_flush();
            } else if self.interrupted.load(Ordering::Acquire) {
                self.channel.finish_interrupted();
            } else {
                self.channel.finish();
            }
            if let Some(h) = self.handle.upgrade() {
                h.note_stream_eof();
            }
        }
    }
}

// The drain budget covers both chunk delivery and the final spill flush. A cancellation
// arriving during a push is finalized by that same blocking worker, after the last byte.
struct BlockingIoGuard {
    shared: Arc<ChannelSinkShared>,
    handle: Option<Arc<ProcessHandle>>,
    rearm: Option<PipeRearmHandle>,
    delivered: bool,
}

impl BlockingIoGuard {
    fn new(shared: Arc<ChannelSinkShared>, rearm: Option<PipeRearmHandle>) -> Self {
        shared.io_in_flight.store(true, Ordering::SeqCst);
        let handle = shared.handle.upgrade();
        if let Some(ref h) = handle {
            h.note_blocking_push_started();
        }
        Self {
            shared,
            handle,
            rearm,
            delivered: false,
        }
    }

    fn run(mut self, bytes: Option<&[u8]>) {
        if let Some(bytes) = bytes {
            self.shared.channel.push(bytes);
        }
        self.delivered = true;
    }
}

impl Drop for BlockingIoGuard {
    fn drop(&mut self) {
        self.shared.io_in_flight.store(false, Ordering::SeqCst);
        let ending = self.shared.eof_pending.load(Ordering::SeqCst);
        if ending {
            self.shared.finalize_eof_once(self.delivered);
        }
        if let Some(ref h) = self.handle {
            h.note_blocking_push_finished();
        }
        if !ending && let Some(rearm) = self.rearm {
            // The guard owns the paused read even before the closure starts. Unwind in a tap
            // and rejection of the fallback thread both drop it with `delivered == false`.
            if self.delivered {
                rearm.rearm();
            } else {
                rearm.interrupt();
            }
        }
    }
}

fn spawn_fallback(name: String, work: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
    #[cfg(test)]
    if let Some(rejected) = tests::REJECT_NEXT_THREAD.take() {
        let _ = rejected.send(());
        return Err(std::io::Error::other("controlled thread creation failure"));
    }
    std::thread::Builder::new()
        .name(name)
        .spawn(work)
        .map(|_| ())
}

// Tokio may drop a queued blocking task without running it during runtime shutdown.
// Hand that work to the same fallback used when no runtime is available.
struct PendingIo<F: FnOnce() + Send + 'static>(Option<F>);

impl<F: FnOnce() + Send + 'static> PendingIo<F> {
    fn run(mut self) {
        if let Some(work) = self.0.take() {
            work();
        }
    }
}

impl<F: FnOnce() + Send + 'static> Drop for PendingIo<F> {
    fn drop(&mut self) {
        if let Some(work) = self.0.take() {
            // A rejected closure releases its BlockingIoGuard, which interrupts the pipe.
            let _ = spawn_fallback("agyrs-spill-io".into(), work);
        }
    }
}

pub(super) struct ChannelPipeSink {
    shared: Arc<ChannelSinkShared>,
    rt: Option<tokio::runtime::Handle>,
    armed_recorded: AtomicBool,
}

impl ChannelPipeSink {
    pub(super) fn new(
        channel: OutputChannel,
        handle: Weak<ProcessHandle>,
        rt: Option<tokio::runtime::Handle>,
    ) -> Self {
        Self {
            shared: Arc::new(ChannelSinkShared {
                channel,
                handle,
                io_in_flight: AtomicBool::new(false),
                eof_pending: AtomicBool::new(false),
                interrupted: AtomicBool::new(false),
                eof_finalized: AtomicBool::new(false),
            }),
            rt,
            armed_recorded: AtomicBool::new(false),
        }
    }

    fn ensure_armed(&self) {
        if !self.armed_recorded.swap(true, Ordering::AcqRel)
            && let Some(h) = self.shared.handle.upgrade()
        {
            h.note_reader_started();
        }
    }

    fn offload(&self, work: impl FnOnce() + Send + 'static) {
        let task = PendingIo(Some(work));
        if let Some(rt) = &self.rt {
            rt.spawn_blocking(move || task.run());
        }
    }
}

impl PipeEventSink for ChannelPipeSink {
    fn on_armed(&self) {
        self.ensure_armed();
    }

    fn on_data(&self, chunk: &[u8], rearm: PipeRearmHandle) -> bool {
        if self.shared.channel.try_push_in_memory(chunk) {
            return true;
        }
        let bytes = chunk.to_vec();
        let guard = BlockingIoGuard::new(Arc::clone(&self.shared), Some(rearm));
        self.offload(move || guard.run(Some(&bytes)));
        false
    }

    fn on_interrupted(&self) {
        self.shared.interrupted.store(true, Ordering::Release);
        self.on_eof();
    }

    fn on_eof(&self) {
        self.ensure_armed();
        if self.shared.eof_pending.swap(true, Ordering::SeqCst)
            || self.shared.io_in_flight.load(Ordering::SeqCst)
        {
            return;
        }
        if self.shared.channel.is_head_truncated() {
            // Only inspect in-memory state here. Even acquiring `spill` may wait on disk I/O.
            let guard = BlockingIoGuard::new(Arc::clone(&self.shared), None);
            self.offload(move || guard.run(None));
        } else {
            self.shared.finalize_eof_once(true);
        }
    }
}

struct ProcessJobWatchSink {
    exit_tx: Mutex<Option<oneshot::Sender<i32>>>,
    handle: Weak<ProcessHandle>,
}

impl JobWatchSink for ProcessJobWatchSink {
    fn on_target_exit(&self, exit_code: i32) {
        let Some(tx) = self.exit_tx.lock().take() else {
            return;
        };
        let _ = tx.send(exit_code);
    }

    fn on_active_zero(&self) {
        if let Some(h) = self.handle.upgrade() {
            h.note_job_active_zero();
        }
    }

    fn on_interrupted(&self) {
        // Wake the observer even when a probe still owns another reference to this sink.
        let sender = self.exit_tx.lock().take();
        drop(sender);
    }
}

fn spawn_wait_fallback_thread(
    proc_handle: Arc<OwnedHandle>,
    pid: u32,
) -> std::io::Result<oneshot::Receiver<i32>> {
    let (tx, rx) = oneshot::channel();
    spawn_fallback(format!("agyrs-wait-{pid}"), move || {
        if let Ok(code) = wait_process_handle(&proc_handle) {
            let _ = tx.send(code as i32);
        }
    })?;
    Ok(rx)
}

pub(super) async fn confirmed_exit_code(
    handle: &ProcessHandle,
    proc_handle: Arc<OwnedHandle>,
    exit_rx: oneshot::Receiver<i32>,
) -> Option<i32> {
    if let Ok(code) = exit_rx.await {
        return Some(code);
    }
    // A dropped sender means loss of monitoring. Keep the original kernel object and the
    // lifetime timer alive until the target signals, including when a PID could be reused.
    if handle.is_settled() {
        return None;
    }
    if let Ok(Some(code)) = proc_handle.try_wait_process() {
        return Some(code);
    }
    if let Ok(rx) = spawn_wait_fallback_thread(Arc::clone(&proc_handle), handle.pid())
        && let Ok(code) = rx.await
    {
        return Some(code);
    }
    // Only the failed-wait path needs these zero-time probes. A blocking pool wait could
    // monopolize the last thread needed by `stop_windows_job` to enforce the timeout.
    while !handle.is_settled() {
        if let Ok(Some(code)) = proc_handle.try_wait_process() {
            return Some(code);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    None
}

pub(super) fn register_pipe_watch(
    pipe: OverlappedPipe,
    channel: OutputChannel,
    handle: Weak<ProcessHandle>,
    rt: Option<tokio::runtime::Handle>,
) -> std::io::Result<PipeRegistration> {
    register_overlapped_pipe(pipe, Box::new(ChannelPipeSink::new(channel, handle, rt)))
}

pub(super) fn watch_process_exit(
    job: Option<&CommandJob>,
    pid: u32,
    proc_handle: Arc<OwnedHandle>,
    handle: Weak<ProcessHandle>,
) -> std::io::Result<(Option<JobWatchRegistration>, oneshot::Receiver<i32>)> {
    if let Some(cmd_job) = job {
        let (exit_tx, exit_rx) = oneshot::channel();
        let sink = ProcessJobWatchSink {
            exit_tx: Mutex::new(Some(exit_tx)),
            handle,
        };
        if let Ok(guard) =
            register_job_watch(cmd_job, pid, Arc::clone(&proc_handle), Box::new(sink))
        {
            return Ok((Some(guard), exit_rx));
        }
    }
    Ok((None, spawn_wait_fallback_thread(proc_handle, pid)?))
}

#[cfg(test)]
mod tests {
    use super::super::{KillReason, ProcessHandleArgs, Runtime};
    use super::*;
    use crate::output::{ChannelConfig, RawByteTap, StreamEncoding};
    use crate::win32::{SpawnSpec, SpawnedProcess, spawn_cmd_command};
    use std::cell::Cell;
    use std::fs;
    use std::io::Write;
    use std::sync::mpsc;
    use uuid::Uuid;

    thread_local! {
        pub(super) static REJECT_NEXT_THREAD: Cell<Option<oneshot::Sender<()>>> = const { Cell::new(None) };
    }

    async fn wait_for_finish(channel: &OutputChannel) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let notified = channel.notified();
                if channel.is_finished() {
                    return;
                }
                notified.await;
            }
        })
        .await
        .expect("pipe must finish before the test releases the child");
    }

    #[test]
    fn spilled_eof_and_interruption_wait_for_the_blocking_pool_while_memory_eof_completes() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_time()
            .build()
            .unwrap();
        let dir = std::env::temp_dir().join(format!("agyrs-iocp-eof-{}", Uuid::new_v4()));
        let (started_tx, started_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let gate = runtime.spawn_blocking(move || {
            started_tx.send(()).unwrap();
            resume_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        });
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let sink = |memory_cap| {
            let channel = OutputChannel::with_config(ChannelConfig {
                memory_cap,
                spill_dir: Some(dir.clone()),
                ..ChannelConfig::default()
            });
            channel.push(b"tail");
            ChannelPipeSink::new(channel, Weak::new(), Some(runtime.handle().clone()))
        };
        let spilled = sink(2);
        let cancelled = sink(2);
        let memory = sink(64);
        spilled.on_eof();
        cancelled.on_interrupted();
        memory.on_eof();
        assert!(memory.shared.channel.reached_eof());
        assert!(!spilled.shared.channel.is_finished());
        assert!(!cancelled.shared.channel.is_finished());
        resume_tx.send(()).unwrap();
        runtime.block_on(gate).unwrap();
        for (sink, expected_eof) in [(spilled, true), (cancelled, false)] {
            let channel = &sink.shared.channel;
            runtime.block_on(wait_for_finish(channel));
            assert_eq!(channel.reached_eof(), expected_eof);
            assert_eq!(channel.log_truncated(), !expected_eof);
            assert_eq!(fs::read(channel.spill_path().unwrap()).unwrap(), b"tail");
            channel.remove_spill_file();
        }
        fs::remove_dir(dir).unwrap();
    }

    #[tokio::test]
    async fn spilled_eof_survives_blocking_pool_shutdown() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        runtime.shutdown_background();
        let dir = std::env::temp_dir().join(format!("agyrs-iocp-shutdown-{}", Uuid::new_v4()));
        let channel = OutputChannel::with_config(ChannelConfig {
            memory_cap: 1,
            spill_dir: Some(dir.clone()),
            ..ChannelConfig::default()
        });
        channel.push(b"last");
        let sink = ChannelPipeSink::new(channel.clone(), Weak::new(), Some(handle));
        sink.on_eof();
        wait_for_finish(&channel).await;
        assert!(channel.reached_eof());
        assert_eq!(fs::read(channel.spill_path().unwrap()).unwrap(), b"last");
        channel.remove_spill_file();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn rejected_final_flush_wakes_readers_and_leaves_spill_for_settlement() {
        let dir = std::env::temp_dir().join(format!("agyrs-iocp-rejected-{}", Uuid::new_v4()));
        let channel = OutputChannel::with_config(ChannelConfig {
            memory_cap: 1,
            spill_dir: Some(dir.clone()),
            ..ChannelConfig::default()
        });
        channel.push(b"last");
        let sink = ChannelPipeSink::new(channel.clone(), Weak::new(), None);
        let (rejected, mut seen) = oneshot::channel();
        REJECT_NEXT_THREAD.set(Some(rejected));
        sink.on_eof();
        seen.try_recv().unwrap();
        assert!(channel.is_finished());
        assert!(!channel.reached_eof());
        assert!(channel.log_truncated());
        let path = channel.spill_path().unwrap();
        assert_eq!(fs::metadata(&path).unwrap().len(), 0);
        channel.flush_spill();
        channel.finish_interrupted();
        assert_eq!(fs::read(path).unwrap(), b"last");
        channel.remove_spill_file();
        fs::remove_dir(dir).unwrap();
    }

    fn spawn_child(command: &str) -> SpawnedProcess {
        spawn_cmd_command(
            &SpawnSpec {
                executable: crate::env::system_tool(&["cmd.exe"]),
                args: Vec::new(),
                cwd: std::env::temp_dir(),
                env: Vec::new(),
                has_stdin: true,
                merge_stderr: true,
                use_job: true,
            },
            command,
        )
        .unwrap()
    }

    fn gated_child(
        command: &str,
        stdout_tap: Option<RawByteTap>,
    ) -> (Arc<ProcessHandle>, fs::File) {
        let mut spawned = spawn_child(command);
        // Keep stdin outside ProcessHandle so `set /p` cannot complete until the test permits it.
        let stdin = spawned.stdin.take().unwrap();
        let handle = ProcessHandle::from_spawned(ProcessHandleArgs {
            spawned,
            runtime: Runtime::Bash,
            cwd: std::env::temp_dir(),
            merge_stderr: true,
            stdout_encoding: StreamEncoding::Auto,
            stderr_encoding: StreamEncoding::Auto,
            strip_ansi: true,
            spill_dir: None,
            stdout_tap,
            stderr_tap: None,
            stdin_bytes: None,
            temp_script: None,
        })
        .unwrap();
        (handle, stdin)
    }

    #[test]
    fn interrupted_job_watch_disconnects_once_even_if_a_probe_retains_the_sink() {
        let (tx, mut rx) = oneshot::channel();
        let sink = ProcessJobWatchSink {
            exit_tx: Mutex::new(Some(tx)),
            handle: Weak::new(),
        };
        sink.on_interrupted();
        sink.on_target_exit(-1);
        assert_eq!(rx.try_recv(), Err(oneshot::error::TryRecvError::Closed));
    }

    async fn disconnect_watch_and_reject_wait_thread(handle: &ProcessHandle) {
        let registration = handle.job_watch.lock().take().expect("live Job watch");
        let (rejected, seen) = oneshot::channel();
        // The observer and test share the current-thread Tokio runtime. Only this observer's
        // next spawn fails. Unregistering the actual watch drops its only remaining sender.
        REJECT_NEXT_THREAD.set(Some(rejected));
        registration.unregister();
        tokio::time::timeout(Duration::from_secs(5), seen)
            .await
            .expect("disconnected watcher must try a fallback wait")
            .unwrap();
        assert!(!handle.is_exited());
        assert!(handle.snapshot().is_none());
        assert!(handle.has_live_descendants());
    }

    #[tokio::test]
    async fn interrupted_job_watch_waits_for_the_actual_child_exit_code_once() {
        let (handle, mut stdin) = gated_child("set /p line=&exit /b 37", None);
        handle.job_watch.lock().take().unwrap().unregister();
        stdin.write_all(b"finish\r\n").unwrap();
        let snapshot = tokio::time::timeout(Duration::from_secs(5), handle.wait_settled())
            .await
            .unwrap();
        assert_eq!(snapshot.exit_code, 37);
        assert!(handle.is_exited());
    }

    #[tokio::test]
    async fn failed_wait_thread_keeps_a_live_child_managed_until_timeout() {
        let (handle, _stdin) = gated_child("set /p line=&exit /b 37", None);
        disconnect_watch_and_reject_wait_thread(&handle).await;
        handle.arm_timeout(Duration::from_millis(100));
        let snapshot = tokio::time::timeout(Duration::from_secs(5), handle.wait_settled())
            .await
            .expect("a failed wait thread must not disable the timeout");
        assert!(snapshot.timed_out);
        assert_eq!(snapshot.killed_by, Some(KillReason::Timeout));
        assert!(!handle.has_live_descendants());
    }

    #[tokio::test]
    async fn failed_wait_thread_recovers_the_real_exit_code_even_when_it_is_still_active() {
        let (handle, mut stdin) = gated_child("set /p line=&exit /b 259", None);
        disconnect_watch_and_reject_wait_thread(&handle).await;
        stdin.write_all(b"finish\r\n").unwrap();
        let snapshot = tokio::time::timeout(Duration::from_secs(5), handle.wait_settled())
            .await
            .unwrap();
        assert_eq!(snapshot.exit_code, 259);
        assert_eq!(snapshot.killed_by, None);
        assert!(handle.is_exited());
    }

    #[tokio::test]
    async fn panicking_raw_tap_interrupts_the_paused_pipe_before_the_child_exits() {
        let tap = RawByteTap::new(|_| panic!("controlled raw tap failure"));
        // A single-byte prompt pins the failing chunk regardless of pipe read boundaries.
        let (handle, mut stdin) = gated_child("set /p line=X&exit /b 42", Some(tap));
        wait_for_finish(handle.stdout()).await;
        assert!(!handle.is_exited());
        assert!(!handle.stdout().reached_eof());
        assert!(handle.stdout().log_truncated());
        assert_eq!(handle.stdout().memory_head(), b"X");
        stdin.write_all(b"finish\r\n").unwrap();
        let snapshot = tokio::time::timeout(Duration::from_secs(5), handle.wait_settled())
            .await
            .unwrap();
        assert_eq!(snapshot.exit_code, 42);
        assert_eq!(handle.blocking_pushes_in_flight.load(Ordering::Acquire), 0);
        assert_eq!(handle.streams_remaining.load(Ordering::Acquire), 0);
        assert!(handle.pipe_guards.lock().is_empty());
    }

    #[tokio::test]
    async fn rejected_spill_thread_interrupts_a_paused_pipe_without_running_the_push() {
        struct RejectFirstPush {
            sink: ChannelPipeSink,
            rejected: Mutex<Option<oneshot::Sender<()>>>,
        }

        impl PipeEventSink for RejectFirstPush {
            fn on_armed(&self) {
                self.sink.on_armed();
            }

            fn on_data(&self, chunk: &[u8], rearm: PipeRearmHandle) -> bool {
                REJECT_NEXT_THREAD.set(self.rejected.lock().take());
                self.sink.on_data(chunk, rearm)
            }

            fn on_eof(&self) {
                self.sink.on_eof();
            }

            fn on_interrupted(&self) {
                self.sink.on_interrupted();
            }
        }

        let child = spawn_child("set /p line=X&exit /b 42");
        let channel = OutputChannel::with_config(ChannelConfig {
            raw_tap: Some(RawByteTap::new(|_| {})),
            ..ChannelConfig::default()
        });
        let (rejected, seen) = oneshot::channel();
        let sink = RejectFirstPush {
            sink: ChannelPipeSink::new(channel.clone(), Weak::new(), None),
            rejected: Mutex::new(Some(rejected)),
        };
        let _registration = register_overlapped_pipe(child.stdout, Box::new(sink)).unwrap();
        tokio::time::timeout(Duration::from_secs(5), seen)
            .await
            .unwrap()
            .unwrap();
        wait_for_finish(&channel).await;
        assert_eq!(channel.total_bytes(), 0);
        assert!(!channel.reached_eof());
        assert!(channel.log_truncated());
        assert_eq!(child.process_handle.try_wait_process().unwrap(), None);
        drop(child.stdin);
        let exited = spawn_wait_fallback_thread(Arc::new(child.process_handle), child.pid).unwrap();
        let code = tokio::time::timeout(Duration::from_secs(5), exited)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(code, 42);
    }
}
