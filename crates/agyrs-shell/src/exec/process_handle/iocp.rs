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
use tokio::sync::oneshot;

struct ChannelSinkShared {
    channel: OutputChannel,
    handle: Weak<ProcessHandle>,
    push_in_flight: AtomicBool,
    eof_pending: AtomicBool,
    interrupted: AtomicBool,
    eof_finalized: AtomicBool,
}

impl ChannelSinkShared {
    fn finalize_eof_once(&self) {
        if !self.eof_finalized.swap(true, Ordering::AcqRel) {
            if self.interrupted.load(Ordering::Acquire) {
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

struct BlockingPushGuard {
    shared: Arc<ChannelSinkShared>,
    handle: Option<Arc<ProcessHandle>>,
}

impl BlockingPushGuard {
    fn new(shared: Arc<ChannelSinkShared>) -> Self {
        shared.push_in_flight.store(true, Ordering::SeqCst);
        let handle = shared.handle.upgrade();
        if let Some(ref h) = handle {
            h.note_blocking_push_started();
        }
        Self { shared, handle }
    }
}

impl Drop for BlockingPushGuard {
    fn drop(&mut self) {
        self.shared.push_in_flight.store(false, Ordering::SeqCst);
        if self.shared.eof_pending.load(Ordering::SeqCst) {
            self.shared.finalize_eof_once();
        }
        if let Some(ref h) = self.handle {
            h.note_blocking_push_finished();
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
                push_in_flight: AtomicBool::new(false),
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
        let guard = BlockingPushGuard::new(Arc::clone(&self.shared));
        let run_push = move || {
            guard.shared.channel.push(&bytes);
            drop(guard);
            rearm.rearm();
        };
        if let Some(rt) = &self.rt {
            rt.spawn_blocking(run_push);
        } else {
            let _ = std::thread::Builder::new()
                .name("agyrs-spill-push".into())
                .spawn(run_push);
        }
        false
    }

    fn on_interrupted(&self) {
        self.shared.interrupted.store(true, Ordering::Release);
        self.on_eof();
    }

    fn on_eof(&self) {
        self.ensure_armed();
        self.shared.eof_pending.store(true, Ordering::SeqCst);
        if !self.shared.push_in_flight.load(Ordering::SeqCst) {
            self.shared.finalize_eof_once();
        }
    }
}

pub(super) struct ProcessJobWatchSink {
    exit_tx: Arc<Mutex<Option<oneshot::Sender<i32>>>>,
    handle: Weak<ProcessHandle>,
}

impl ProcessJobWatchSink {
    pub(super) fn new(
        exit_tx: Arc<Mutex<Option<oneshot::Sender<i32>>>>,
        handle: Weak<ProcessHandle>,
    ) -> Self {
        Self { exit_tx, handle }
    }
}

impl JobWatchSink for ProcessJobWatchSink {
    fn on_target_exit(&self, exit_code: i32) {
        if let Some(tx) = self.exit_tx.lock().take() {
            let _ = tx.send(exit_code);
        }
    }

    fn on_active_zero(&self) {
        if let Some(h) = self.handle.upgrade() {
            h.note_job_active_zero();
        }
    }
}

pub(super) fn spawn_wait_fallback_thread(
    proc_handle: Arc<OwnedHandle>,
    pid: u32,
    exit_tx: oneshot::Sender<i32>,
) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name(format!("agyrs-wait-{pid}"))
        .spawn(move || {
            let code = match wait_process_handle(&proc_handle) {
                Ok(raw) => raw as i32,
                Err(_) => -1,
            };
            let _ = exit_tx.send(code);
        })
        .map(|_| ())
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
    let (exit_tx, exit_rx) = oneshot::channel::<i32>();
    let guard = if let Some(cmd_job) = job {
        let exit_slot = Arc::new(Mutex::new(Some(exit_tx)));
        match register_job_watch(
            cmd_job,
            pid,
            Arc::clone(&proc_handle),
            Box::new(ProcessJobWatchSink::new(Arc::clone(&exit_slot), handle)),
        ) {
            Ok(guard) => Some(guard),
            Err(_) => {
                if let Some(tx) = exit_slot.lock().take() {
                    spawn_wait_fallback_thread(proc_handle, pid, tx)?;
                }
                None
            }
        }
    } else {
        spawn_wait_fallback_thread(proc_handle, pid, exit_tx)?;
        None
    };
    Ok((guard, exit_rx))
}
