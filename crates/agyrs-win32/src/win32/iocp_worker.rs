//! Single-owner IOCP dispatch and recovery. Only the worker dequeuing a completion may
//! release its corresponding read buffer, including after cancellation or a sink panic.

use super::{
    DirectorySlot, IocpReactor, JobSlot, PinnedOverlappedRead, PipeSlot, ReactorCmd, TAG_DIRECTORY,
    TAG_JOB, TAG_MASK, TAG_PIPE, directory, handle_cmd, handle_job_completion,
    handle_pipe_completion,
};
use std::collections::{HashMap, VecDeque};
use std::mem;
use std::panic::{AssertUnwindSafe, catch_unwind};
use windows_sys::Win32::System::IO::OVERLAPPED;
use windows_sys::Win32::System::Threading::INFINITE;

pub(super) struct Completion {
    pub(super) bytes: u32,
    pub(super) key: usize,
    pub(super) ov_ptr: *mut OVERLAPPED,
    pub(super) error: Option<u32>,
}

#[derive(Default)]
struct Worker {
    pipes: HashMap<usize, PipeSlot>,
    jobs: HashMap<usize, JobSlot>,
    directories: HashMap<usize, DirectorySlot>,
    commands: VecDeque<ReactorCmd>,
    draining: HashMap<usize, PinnedOverlappedRead>,
}

pub(super) fn run(reactor: &IocpReactor, mut dequeue: impl FnMut(u32) -> Option<Completion>) {
    let mut worker = Worker {
        draining: mem::take(&mut reactor.shared.lock().undrained),
        ..Worker::default()
    };
    // Keep registrations, the rest of a command batch and all kernel-owned buffers outside
    // the unwind boundary. Never replay a callback that may already have delivered data.
    loop {
        let idle = catch_unwind(AssertUnwindSafe(|| worker.dispatch(reactor, &mut dequeue)));
        if matches!(idle, Ok(true)) || !worker.interrupt(reactor) {
            return;
        }
    }
}

impl Worker {
    fn handle_commands(&mut self) {
        while let Some(command) = self.commands.pop_front() {
            handle_cmd(
                command,
                &mut self.pipes,
                &mut self.jobs,
                &mut self.directories,
            );
        }
    }

    fn draining_pipes(&self) -> usize {
        self.draining
            .keys()
            .filter(|&&key| key & TAG_MASK == TAG_PIPE)
            .count()
    }

    /// `true` means a clean idle transition. `false` means no packet could be dequeued.
    fn dispatch(
        &mut self,
        reactor: &IocpReactor,
        dequeue: &mut impl FnMut(u32) -> Option<Completion>,
    ) -> bool {
        loop {
            let idle = self.pipes.is_empty() && self.jobs.is_empty() && self.directories.is_empty();
            {
                let mut shared = reactor.shared.lock();
                shared.active_pipes = self.pipes.len() + self.draining_pipes();
                shared.active_jobs = self.jobs.len();
                if idle && self.draining.is_empty() && shared.pending_cmds.is_empty() {
                    shared.worker_running = false;
                    return true;
                }
                mem::swap(&mut self.commands, &mut shared.pending_cmds);
            }
            if !self.commands.is_empty() {
                self.handle_commands();
                continue;
            }

            // Bound only the final recovery drain. Active streams remain entirely event-driven.
            let Some(packet) = dequeue(if idle { 500 } else { INFINITE }) else {
                return false;
            };
            let Completion {
                bytes,
                key,
                ov_ptr,
                error,
            } = packet;
            if let Some(read) = self.draining.get_mut(&key) {
                if read.complete(ov_ptr) {
                    self.draining.remove(&key);
                }
                continue;
            }
            match key & TAG_MASK {
                TAG_DIRECTORY => {
                    directory::complete(&mut self.directories, key, ov_ptr, error, bytes)
                }
                TAG_PIPE => handle_pipe_completion(error, bytes, key, ov_ptr, &mut self.pipes),
                TAG_JOB => {
                    if !self.jobs.contains_key(&key) {
                        // The job can signal before the registration's control packet arrives.
                        mem::swap(&mut self.commands, &mut reactor.shared.lock().pending_cmds);
                        self.handle_commands();
                    }
                    handle_job_completion(bytes, key, ov_ptr, &mut self.jobs);
                }
                _ => {}
            }
        }
    }

    fn interrupt(&mut self, reactor: &IocpReactor) -> bool {
        let drain_failed = !self.draining.is_empty();
        let mut interrupted = Vec::new();
        let mut interrupted_directories = Vec::new();
        for (key, slot) in self.directories.drain() {
            interrupted_directories.push(slot.interrupt(key, &mut self.draining));
        }
        for (key, mut slot) in self.pipes.drain() {
            slot.cancel_io();
            if slot.overlapped.in_flight() {
                self.draining.insert(key, slot.overlapped);
            }
            if !slot.eof_emitted {
                interrupted.push(slot.sink);
            }
        }
        {
            // Cut off this batch atomically with enqueue. Later arrivals either wake this worker
            // or start a replacement, which inherits any reads still owned by the kernel.
            let mut shared = reactor.shared.lock();
            self.commands.append(&mut shared.pending_cmds);
            shared.active_jobs = 0;
            shared.active_pipes = self.draining_pipes();
            if drain_failed {
                shared.undrained = mem::take(&mut self.draining);
                shared.worker_running = false;
            }
        }

        // A failing sink must not prevent notification of any other waiter. No reactor lock is
        // held while calling sinks, which can themselves drop registrations or enqueue work.
        for interrupt in interrupted_directories {
            let _ = catch_unwind(AssertUnwindSafe(interrupt));
        }
        for sink in interrupted {
            let _ = catch_unwind(AssertUnwindSafe(move || sink.on_interrupted()));
        }
        for (_, job) in self.jobs.drain() {
            let _ = catch_unwind(AssertUnwindSafe(move || job.interrupt()));
        }
        while let Some(command) = self.commands.pop_front() {
            let _ = catch_unwind(AssertUnwindSafe(move || match command {
                ReactorCmd::RegisterPipe { sink, .. } => sink.on_interrupted(),
                ReactorCmd::RegisterJob { slot, .. } => slot.interrupt(),
                _ => {}
            }));
        }
        !drain_failed
    }
}
