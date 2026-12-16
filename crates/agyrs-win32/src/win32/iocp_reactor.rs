//! Shared Win32 completion port for overlapped pipes, NTFS directory watches and Job Objects.

use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::io;
use std::mem::size_of;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use parking_lot::Mutex;
use windows_sys::Win32::Foundation::{
    ERROR_IO_PENDING, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::ReadFile;
use windows_sys::Win32::System::IO::{
    CancelIoEx, CreateIoCompletionPort, GetQueuedCompletionStatus, OVERLAPPED,
    PostQueuedCompletionStatus,
};
use windows_sys::Win32::System::JobObjects::{
    JOBOBJECT_ASSOCIATE_COMPLETION_PORT, JobObjectAssociateCompletionPortInformation,
    SetInformationJobObject,
};
use windows_sys::Win32::System::SystemServices::{
    JOB_OBJECT_MSG_ABNORMAL_EXIT_PROCESS, JOB_OBJECT_MSG_ACTIVE_PROCESS_ZERO,
    JOB_OBJECT_MSG_EXIT_PROCESS,
};
use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};

use super::handle::{OwnedHandle, last_error_code, last_os_error};
use super::iocp_pipe::{OverlappedPipe, PIPE_BUFFER_BYTES, PinnedOverlappedRead, is_pipe_eof};
use super::job::CommandJob;
use super::spawn::wait_process_handle;

#[path = "iocp_directory.rs"]
mod directory;
use directory::DirectorySlot;
pub use directory::{
    DirectoryAction, DirectoryChange, DirectoryEvent, DirectoryWatch, register_directory_watch,
};
#[path = "iocp_worker.rs"]
mod worker;

const KEY_CONTROL: usize = 1;
const TAG_MASK: usize = 0b11;
const TAG_DIRECTORY: usize = 0; // Slot IDs start at one, so every directory key is nonzero.
const TAG_PIPE: usize = 2;
const TAG_JOB: usize = 3;

static NEXT_SLOT_ID: AtomicUsize = AtomicUsize::new(1);
static REACTOR: OnceLock<io::Result<IocpReactor>> = OnceLock::new();

/// Callback sink receiving overlapped pipe lifecycle and byte stream events on the IOCP thread.
pub trait PipeEventSink: Send + Sync + 'static {
    /// Invoked once when the pipe is armed on the IOCP worker thread.
    fn on_armed(&self);
    /// Return `true` to re-arm the next read immediately on the IOCP thread;
    /// return `false` to pause reading (1-slot 64 KiB backpressure) until `rearm.rearm()` is called.
    fn on_data(&self, chunk: &[u8], rearm: PipeRearmHandle) -> bool;
    /// Invoked when the pipe reaches EOF.
    fn on_eof(&self);
    /// A cancelled or failed read ended monitoring before EOF.
    fn on_interrupted(&self) {
        self.on_eof();
    }
}

/// Handle allowing a paused pipe consumer (`on_data` returned `false`) to resume IOCP reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PipeRearmHandle {
    key: usize,
}

impl PipeRearmHandle {
    /// Resumes reading from the paused overlapped pipe.
    pub fn rearm(self) {
        if let Ok(reactor) = get_reactor() {
            let _ = reactor.enqueue(ReactorCmd::RearmPipe(self.key), false);
        }
    }

    /// Stop this paused read when the consumer could not deliver its chunk. The reactor
    /// owns cancellation, the single terminal callback and any outstanding read buffer.
    pub fn interrupt(self) {
        if let Ok(reactor) = get_reactor() {
            let _ = reactor.enqueue(ReactorCmd::CancelPipe(self.key), false);
        }
    }
}

/// RAII registration for an overlapped pipe monitored by the IOCP reactor.
///
/// Dropping the registration cancels any pending I/O and notifies the sink promptly.
#[derive(Debug)]
pub struct PipeRegistration {
    key: usize,
    cancelled: AtomicBool,
}

impl PipeRegistration {
    /// Cancels monitoring for this pipe, aborting any in-flight overlapped `ReadFile` via `CancelIoEx`.
    pub fn cancel(&self) {
        if !self.cancelled.swap(true, Ordering::AcqRel) {
            PipeRearmHandle { key: self.key }.interrupt();
        }
    }
}

impl Drop for PipeRegistration {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Callback sink receiving Windows Job Object completion port notifications.
pub trait JobWatchSink: Send + Sync + 'static {
    /// Invoked once when the primary target process inside the watched job exits.
    fn on_target_exit(&self, exit_code: i32);
    /// Invoked when the Job Object reports zero active processes (`JOB_OBJECT_MSG_ACTIVE_PROCESS_ZERO`).
    fn on_active_zero(&self);
    /// The reactor failed before delivering an exit code. A live process may still need waiting.
    fn on_interrupted(&self) {
        self.on_target_exit(-1);
    }
}

/// RAII registration for a [`CommandJob`] associated with the shared IOCP reactor.
#[derive(Debug)]
pub struct JobWatchRegistration {
    key: usize,
    unregistered: Arc<AtomicBool>,
}

impl JobWatchRegistration {
    /// Unregisters this job watch from the IOCP reactor.
    pub fn unregister(&self) {
        if !self.unregistered.swap(true, Ordering::AcqRel)
            && let Ok(reactor) = get_reactor()
        {
            let _ = reactor.enqueue(ReactorCmd::UnregisterJob(self.key), false);
        }
    }
}

impl Drop for JobWatchRegistration {
    fn drop(&mut self) {
        self.unregister();
    }
}

/// Snapshot of the shared IOCP reactor's active registrations and worker state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IocpReactorStats {
    pub active_pipes: usize,
    pub active_jobs: usize,
    pub worker_running: bool,
}

enum ReactorCmd {
    RegisterPipe {
        key: usize,
        handle: OwnedHandle,
        sink: Box<dyn PipeEventSink>,
    },
    RegisterDirectory {
        key: usize,
        slot: DirectorySlot,
        ready: std::sync::mpsc::Sender<io::Result<()>>,
    },
    CancelDirectory(usize),
    RearmPipe(usize),
    CancelPipe(usize),
    RegisterJob {
        key: usize,
        slot: JobSlot,
        initial_active_zero: bool,
        target_left_job: bool,
    },
    UnregisterJob(usize),
}

#[derive(Default)]
struct ReactorShared {
    worker_running: bool,
    pending_cmds: VecDeque<ReactorCmd>,
    // A failed port may not even deliver cancellation packets. The next worker resumes reaping.
    undrained: HashMap<usize, PinnedOverlappedRead>,
    active_pipes: usize,
    active_jobs: usize,
}

struct IocpReactor {
    iocp: OwnedHandle,
    shared: Mutex<ReactorShared>,
}

impl IocpReactor {
    fn new() -> io::Result<Self> {
        // SAFETY: Creating a standalone I/O completion port with a concurrency hint of 1 thread.
        let raw = unsafe { CreateIoCompletionPort(INVALID_HANDLE_VALUE, ptr::null_mut(), 0, 1) };
        // SAFETY: Ownership of the newly created IOCP handle transfers exclusively to `OwnedHandle`.
        let iocp = unsafe { OwnedHandle::from_raw(raw) }.ok_or_else(last_os_error)?;
        Ok(Self {
            iocp,
            shared: Mutex::new(ReactorShared::default()),
        })
    }

    fn enqueue(&'static self, cmd: ReactorCmd, start_worker: bool) -> io::Result<()> {
        {
            let mut shared = self.shared.lock();
            if !shared.worker_running {
                if !start_worker && shared.pending_cmds.is_empty() {
                    return Ok(());
                }
                std::thread::Builder::new()
                    .name("agyrs-iocp".to_string())
                    .spawn(move || worker_loop(self))?;
                shared.worker_running = true;
            }
            shared.pending_cmds.push_back(cmd);
        }
        // SAFETY: `self.iocp` is a valid persistent IOCP handle; `KEY_CONTROL` uses a null OVERLAPPED pointer.
        unsafe {
            PostQueuedCompletionStatus(self.iocp.as_raw(), 0, KEY_CONTROL, ptr::null_mut());
        }
        Ok(())
    }
}

fn get_reactor() -> io::Result<&'static IocpReactor> {
    match REACTOR.get_or_init(IocpReactor::new) {
        Ok(reactor) => Ok(reactor),
        Err(err) => Err(io::Error::new(err.kind(), err.to_string())),
    }
}

fn alloc_key(tag: usize) -> io::Result<usize> {
    let slot_id = NEXT_SLOT_ID.fetch_add(1, Ordering::Relaxed);
    let shifted = (slot_id != 0)
        .then(|| slot_id.checked_mul(4))
        .flatten()
        .ok_or_else(|| io::Error::other("IOCP slot id space exhausted"))?;
    Ok(shifted | tag)
}

fn bind_pipe(reactor: &IocpReactor, pipe: OverlappedPipe, key: usize) -> io::Result<OwnedHandle> {
    bind_overlapped(reactor, pipe.into_owned_handle(), key)
}

fn bind_overlapped(
    reactor: &IocpReactor,
    handle: OwnedHandle,
    key: usize,
) -> io::Result<OwnedHandle> {
    // SAFETY: This exclusively owned overlapped handle is being associated with the
    // persistent completion port for the first time, using a uniquely tagged key.
    let bound = unsafe { CreateIoCompletionPort(handle.as_raw(), reactor.iocp.as_raw(), key, 0) };
    if bound.is_null() {
        return Err(last_os_error());
    }
    Ok(handle)
}

/// Registers an [`OverlappedPipe`] with the global IOCP reactor for event-driven reads.
pub fn register_overlapped_pipe(
    pipe: OverlappedPipe,
    sink: Box<dyn PipeEventSink>,
) -> io::Result<PipeRegistration> {
    let reactor = get_reactor()?;
    let key = alloc_key(TAG_PIPE)?;
    let handle = bind_pipe(reactor, pipe, key)?;
    reactor.enqueue(ReactorCmd::RegisterPipe { key, handle, sink }, true)?;
    Ok(PipeRegistration {
        key,
        cancelled: AtomicBool::new(false),
    })
}

/// Associates a [`CommandJob`] with the global IOCP reactor to watch target process exit and
/// `JOB_OBJECT_MSG_ACTIVE_PROCESS_ZERO`.
///
/// Returns `Err` immediately before mutating reactor state if `SetInformationJobObject` fails
/// (e.g. in restricted container environments), allowing callers to fall back to a wait thread.
pub fn register_job_watch(
    job: &CommandJob,
    target_pid: u32,
    proc_handle: Arc<OwnedHandle>,
    sink: Box<dyn JobWatchSink>,
) -> io::Result<JobWatchRegistration> {
    let reactor = get_reactor()?;
    let key = alloc_key(TAG_JOB)?;
    let slot = JobSlot::new(target_pid, proc_handle, Arc::from(sink));
    let unregistered = Arc::clone(&slot.cancelled);
    {
        let mut shared = reactor.shared.lock();
        let assoc = JOBOBJECT_ASSOCIATE_COMPLETION_PORT {
            CompletionKey: key as *mut c_void,
            CompletionPort: reactor.iocp.as_raw(),
        };
        let info_len = size_of::<JOBOBJECT_ASSOCIATE_COMPLETION_PORT>() as u32;
        // SAFETY: `job.as_raw()` is a valid Job handle, `reactor.iocp` is valid, and `assoc` matches the info class.
        let ok = unsafe {
            SetInformationJobObject(
                job.as_raw(),
                JobObjectAssociateCompletionPortInformation,
                (&raw const assoc).cast(),
                info_len,
            )
        };
        if ok == 0 {
            return Err(last_os_error());
        }
        if !shared.worker_running {
            std::thread::Builder::new()
                .name("agyrs-iocp".to_string())
                .spawn(move || worker_loop(reactor))?;
            shared.worker_running = true;
        }
        let initial_active_zero = job.active_processes().is_ok_and(|c| c == 0);
        let target_left_job =
            !initial_active_zero && job.job_pids().is_ok_and(|pids| !pids.contains(&target_pid));
        shared.pending_cmds.push_back(ReactorCmd::RegisterJob {
            key,
            slot,
            initial_active_zero,
            target_left_job,
        });
    }
    // SAFETY: `reactor.iocp` is a valid persistent IOCP handle; `KEY_CONTROL` uses a null OVERLAPPED pointer.
    unsafe {
        PostQueuedCompletionStatus(reactor.iocp.as_raw(), 0, KEY_CONTROL, ptr::null_mut());
    }
    Ok(JobWatchRegistration { key, unregistered })
}

/// Returns a point-in-time snapshot of the shared IOCP reactor's active registrations and worker state.
pub fn iocp_reactor_stats() -> IocpReactorStats {
    let Some(Ok(reactor)) = REACTOR.get() else {
        return IocpReactorStats {
            active_pipes: 0,
            active_jobs: 0,
            worker_running: false,
        };
    };
    let shared = reactor.shared.lock();
    IocpReactorStats {
        active_pipes: shared.active_pipes,
        active_jobs: shared.active_jobs,
        worker_running: shared.worker_running,
    }
}

struct PipeSlot {
    handle: OwnedHandle,
    overlapped: PinnedOverlappedRead,
    sink: Box<dyn PipeEventSink>,
    cancelled: bool,
    eof_emitted: bool,
}

impl PipeSlot {
    fn cancel_io(&mut self) {
        if !self.cancelled && self.overlapped.in_flight() {
            // SAFETY: The slot owns this handle and its outstanding read. Both normal cancellation
            // and worker recovery retain the pinned allocation until the matching completion.
            unsafe {
                CancelIoEx(self.handle.as_raw(), self.overlapped.overlapped_ptr());
            }
        }
        self.cancelled = true;
    }

    fn fire_end_once(&mut self, complete: bool) {
        if !self.eof_emitted {
            self.eof_emitted = true;
            if complete {
                self.sink.on_eof();
            } else {
                self.sink.on_interrupted();
            }
        }
    }

    fn issue_read(&mut self) -> Result<(), u32> {
        let (ov_ptr, buf_ptr, buf_len) = self.overlapped.begin_read();
        let h = self.handle.as_raw();
        // SAFETY: `h` is bound to IOCP, `ov_ptr`/`buf_ptr` point to the pinned heap buffer, and
        // the reactor retains the pinned buffer until GQCS dequeues `ov_ptr`.
        let ok = unsafe { ReadFile(h, buf_ptr, buf_len, ptr::null_mut(), ov_ptr) };
        if ok == 0 {
            let code = last_error_code();
            if code != ERROR_IO_PENDING {
                self.overlapped.complete(ov_ptr);
                return Err(code);
            }
        }
        Ok(())
    }
}

impl OwnedHandle {
    /// Poll a process handle with SYNCHRONIZE access without blocking the calling thread.
    /// Only a signalled process can return an exit code, including a genuine STILL_ACTIVE (259).
    pub fn try_wait_process(&self) -> io::Result<Option<i32>> {
        // SAFETY: `self` keeps the handle alive for the duration of this zero-time wait.
        match unsafe { WaitForSingleObject(self.as_raw(), 0) } {
            WAIT_TIMEOUT => return Ok(None),
            WAIT_OBJECT_0 => {}
            _ => return Err(last_os_error()),
        }
        let mut exit_code = 0u32;
        // SAFETY: The handle is live and `exit_code` is writable. The wait already proved exit
        // even if the handle lacks permission to query its numerical exit code.
        let ok = unsafe { GetExitCodeProcess(self.as_raw(), &mut exit_code) };
        Ok(Some(if ok != 0 { exit_code as i32 } else { -1 }))
    }
}

struct JobSlot {
    target_pid: u32,
    proc_handle: Arc<OwnedHandle>,
    sink: Arc<dyn JobWatchSink>,
    exit_emitted: Arc<AtomicBool>,
    active_zero_emitted: bool,
    probe_spawned: bool,
    cancelled: Arc<AtomicBool>,
}

impl JobSlot {
    fn new(target_pid: u32, proc_handle: Arc<OwnedHandle>, sink: Arc<dyn JobWatchSink>) -> Self {
        Self {
            target_pid,
            proc_handle,
            sink,
            exit_emitted: Arc::new(AtomicBool::new(false)),
            active_zero_emitted: false,
            probe_spawned: false,
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }

    fn interrupt(&self) {
        if !self.cancelled.load(Ordering::Acquire)
            && !self.exit_emitted.swap(true, Ordering::AcqRel)
        {
            self.sink.on_interrupted();
        }
    }

    fn try_emit_target_exit(&mut self, spawn_probe_on_timeout: bool) {
        if self.cancelled.load(Ordering::Acquire) || self.exit_emitted.load(Ordering::Acquire) {
            return;
        }
        match self.proc_handle.try_wait_process() {
            Ok(Some(code)) => {
                if !self.cancelled.load(Ordering::Acquire)
                    && !self.exit_emitted.swap(true, Ordering::AcqRel)
                {
                    self.sink.on_target_exit(code);
                }
                return;
            }
            Err(_) => {
                self.interrupt();
                return;
            }
            Ok(None) => {}
        }
        if spawn_probe_on_timeout && !self.probe_spawned {
            self.probe_spawned = true;
            let proc_handle = Arc::clone(&self.proc_handle);
            let sink = Arc::clone(&self.sink);
            let exit_emitted = Arc::clone(&self.exit_emitted);
            let cancelled = Arc::clone(&self.cancelled);
            let probe = std::thread::Builder::new()
                .name(format!("agyrs-exit-probe-{}", self.target_pid))
                .spawn(move || {
                    let exit = wait_process_handle(&proc_handle);
                    if !cancelled.load(Ordering::Acquire)
                        && !exit_emitted.swap(true, Ordering::AcqRel)
                    {
                        match exit {
                            Ok(raw) => sink.on_target_exit(raw as i32),
                            Err(_) => sink.on_interrupted(),
                        }
                    }
                });
            if probe.is_err() {
                self.interrupt();
            }
        }
    }

    fn emit_active_zero_once(&mut self) {
        if !self.active_zero_emitted && !self.cancelled.load(Ordering::Acquire) {
            self.active_zero_emitted = true;
            self.sink.on_active_zero();
        }
    }
}

fn close_pipe_slot(key: usize, complete: bool, local_pipes: &mut HashMap<usize, PipeSlot>) {
    if let Some(mut slot) = local_pipes.remove(&key) {
        slot.fire_end_once(complete);
    }
}

fn handle_cmd(
    cmd: ReactorCmd,
    local_pipes: &mut HashMap<usize, PipeSlot>,
    local_jobs: &mut HashMap<usize, JobSlot>,
    directories: &mut HashMap<usize, DirectorySlot>,
) {
    match cmd {
        ReactorCmd::RegisterDirectory { key, slot, ready } => {
            directory::arm(directories, key, slot, ready);
        }
        ReactorCmd::CancelDirectory(key) => {
            if let Some(slot) = directories.get(&key) {
                slot.cancel_io();
            }
        }
        ReactorCmd::RegisterPipe { key, handle, sink } => {
            // Register before calling the sink so unwinding cannot orphan this waiter.
            let slot = local_pipes.entry(key).or_insert_with(|| PipeSlot {
                handle,
                overlapped: PinnedOverlappedRead::new(),
                sink,
                cancelled: false,
                eof_emitted: false,
            });
            slot.sink.on_armed();
            if let Err(code) = slot.issue_read() {
                close_pipe_slot(key, is_pipe_eof(code), local_pipes);
            }
        }
        ReactorCmd::RearmPipe(key) => {
            if let Some(slot) = local_pipes.get_mut(&key)
                && !slot.cancelled
                && !slot.overlapped.in_flight()
                && let Err(code) = slot.issue_read()
            {
                close_pipe_slot(key, is_pipe_eof(code), local_pipes);
            }
        }
        ReactorCmd::CancelPipe(key) => {
            let Some(slot) = local_pipes.get_mut(&key) else {
                return;
            };
            slot.cancel_io();
            slot.fire_end_once(false);
            if !slot.overlapped.in_flight() {
                local_pipes.remove(&key);
            }
        }
        ReactorCmd::RegisterJob {
            key,
            slot,
            initial_active_zero,
            target_left_job,
        } => {
            let slot = local_jobs.entry(key).or_insert(slot);
            slot.try_emit_target_exit(initial_active_zero || target_left_job);
            if initial_active_zero {
                slot.emit_active_zero_once();
            }
        }
        ReactorCmd::UnregisterJob(key) => {
            if let Some(slot) = local_jobs.remove(&key) {
                slot.cancelled.store(true, Ordering::Release);
            }
        }
    }
}

fn handle_pipe_completion(
    error: Option<u32>,
    bytes: u32,
    key: usize,
    ov_ptr: *mut OVERLAPPED,
    local_pipes: &mut HashMap<usize, PipeSlot>,
) {
    let Some(slot) = local_pipes.get_mut(&key) else {
        return;
    };
    if !slot.overlapped.complete(ov_ptr) {
        return;
    }
    if slot.cancelled {
        local_pipes.remove(&key);
        return;
    }
    if error.is_some() || bytes == 0 {
        close_pipe_slot(key, error.is_none_or(is_pipe_eof), local_pipes);
        return;
    }
    let len = (bytes as usize).min(PIPE_BUFFER_BYTES as usize);
    // SAFETY: GQCS completed this exact read and `len <= PIPE_BUFFER_BYTES`.
    let chunk = unsafe { slot.overlapped.slice(len) };
    let immediate_rearm = slot.sink.on_data(chunk, PipeRearmHandle { key });
    if immediate_rearm
        && !slot.cancelled
        && let Err(code) = slot.issue_read()
    {
        close_pipe_slot(key, is_pipe_eof(code), local_pipes);
    }
}

fn handle_job_completion(
    bytes: u32,
    key: usize,
    ov_ptr: *mut OVERLAPPED,
    local_jobs: &mut HashMap<usize, JobSlot>,
) {
    let Some(slot) = local_jobs.get_mut(&key) else {
        return;
    };
    // Job Object IOCP packets encode the PID integer inside `lpOverlapped`; never dereference it.
    let msg_pid = ov_ptr as usize as u32;
    if bytes == JOB_OBJECT_MSG_EXIT_PROCESS || bytes == JOB_OBJECT_MSG_ABNORMAL_EXIT_PROCESS {
        if msg_pid == slot.target_pid {
            slot.try_emit_target_exit(true);
        }
    } else if bytes == JOB_OBJECT_MSG_ACTIVE_PROCESS_ZERO {
        slot.try_emit_target_exit(true);
        slot.emit_active_zero_once();
    }
}

fn dequeue(reactor: &IocpReactor, timeout: u32) -> Option<worker::Completion> {
    let (mut bytes, mut key, mut ov_ptr) = (0u32, 0usize, ptr::null_mut());
    // SAFETY: The reactor owns the persistent IOCP handle and all output pointers are writable.
    let ok = unsafe {
        GetQueuedCompletionStatus(
            reactor.iocp.as_raw(),
            &mut bytes,
            &mut key,
            &mut ov_ptr,
            timeout,
        )
    };
    let error = (ok == 0).then(last_error_code);
    if error.is_some() && ov_ptr.is_null() {
        return None;
    }
    Some(worker::Completion {
        bytes,
        key,
        ov_ptr,
        error,
    })
}

fn worker_loop(reactor: &IocpReactor) {
    worker::run(reactor, |timeout| dequeue(reactor, timeout));
}

#[cfg(test)]
#[path = "iocp_reactor_tests.rs"]
mod tests;
