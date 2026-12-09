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

pub(super) struct ChannelPipeSink {
    channel: OutputChannel,
    handle: Weak<ProcessHandle>,
    rt: Option<tokio::runtime::Handle>,
    armed_recorded: AtomicBool,
    eof_recorded: AtomicBool,
}

impl ChannelPipeSink {
    pub(super) fn new(
        channel: OutputChannel,
        handle: Weak<ProcessHandle>,
        rt: Option<tokio::runtime::Handle>,
    ) -> Self {
        Self {
            channel,
            handle,
            rt,
            armed_recorded: AtomicBool::new(false),
            eof_recorded: AtomicBool::new(false),
        }
    }

    fn ensure_armed(&self) {
        if !self.armed_recorded.swap(true, Ordering::AcqRel)
            && let Some(h) = self.handle.upgrade()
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
        if self.channel.try_push_in_memory(chunk) {
            return true;
        }
        let bytes = chunk.to_vec();
        let channel = self.channel.clone();
        if let Some(rt) = &self.rt {
            rt.spawn_blocking(move || {
                channel.push(&bytes);
                rearm.rearm();
            });
        } else {
            let _ = std::thread::Builder::new()
                .name("agyrs-spill-push".into())
                .spawn(move || {
                    channel.push(&bytes);
                    rearm.rearm();
                });
        }
        false
    }

    fn on_eof(&self) {
        self.ensure_armed();
        if !self.eof_recorded.swap(true, Ordering::AcqRel) {
            self.channel.finish();
            if let Some(h) = self.handle.upgrade() {
                h.note_stream_eof();
            }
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
