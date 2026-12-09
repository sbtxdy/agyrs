//! Shared single-worker Win32 I/O Completion Port reactor for overlapped pipes and Job Objects.

use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::io;
use std::mem::size_of;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use parking_lot::Mutex;
use windows_sys::Win32::Foundation::{ERROR_IO_PENDING, INVALID_HANDLE_VALUE, WAIT_OBJECT_0};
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
use windows_sys::Win32::System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject};

use super::handle::{OwnedHandle, last_error_code, last_os_error};
use super::iocp_pipe::{OverlappedPipe, PIPE_BUFFER_BYTES, PinnedOverlappedRead, is_pipe_eof};
use super::job::CommandJob;
use super::spawn::wait_process_handle;

const KEY_CONTROL: usize = 1;
const TAG_MASK: usize = 0b11;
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
        if !self.cancelled.swap(true, Ordering::AcqRel)
            && let Ok(reactor) = get_reactor()
        {
            let _ = reactor.enqueue(ReactorCmd::CancelPipe(self.key), false);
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
}

/// RAII registration for a [`CommandJob`] associated with the shared IOCP reactor.
#[derive(Debug)]
pub struct JobWatchRegistration {
    key: usize,
    unregistered: AtomicBool,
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
    RearmPipe(usize),
    CancelPipe(usize),
    RegisterJob {
        key: usize,
        target_pid: u32,
        proc_handle: Arc<OwnedHandle>,
        sink: Arc<dyn JobWatchSink>,
        initial_active_zero: bool,
        target_left_job: bool,
    },
    UnregisterJob(usize),
}

#[derive(Default)]
struct ReactorShared {
    worker_running: bool,
    pending_cmds: VecDeque<ReactorCmd>,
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

/// Registers an [`OverlappedPipe`] with the global IOCP reactor for event-driven reads.
pub fn register_overlapped_pipe(
    pipe: OverlappedPipe,
    sink: Box<dyn PipeEventSink>,
) -> io::Result<PipeRegistration> {
    let reactor = get_reactor()?;
    let key = alloc_key(TAG_PIPE)?;
    let handle = pipe.into_owned_handle();
    // SAFETY: `handle` is an exclusively owned overlapped pipe handle, `reactor.iocp` is a valid
    // IOCP handle, and `key` is uniquely tagged with `TAG_PIPE`.
    let bound = unsafe { CreateIoCompletionPort(handle.as_raw(), reactor.iocp.as_raw(), key, 0) };
    if bound.is_null() {
        return Err(last_os_error());
    }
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
            target_pid,
            proc_handle,
            sink: Arc::from(sink),
            initial_active_zero,
            target_left_job,
        });
    }
    // SAFETY: `reactor.iocp` is a valid persistent IOCP handle; `KEY_CONTROL` uses a null OVERLAPPED pointer.
    unsafe {
        PostQueuedCompletionStatus(reactor.iocp.as_raw(), 0, KEY_CONTROL, ptr::null_mut());
    }
    Ok(JobWatchRegistration {
        key,
        unregistered: AtomicBool::new(false),
    })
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
    in_flight: bool,
    cancelled: bool,
    eof_emitted: bool,
}

impl PipeSlot {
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
        self.overlapped.zero_overlapped();
        let (ov_ptr, buf_ptr, buf_len) = self.overlapped.read_args();
        let h = self.handle.as_raw();
        // SAFETY: `h` is bound to IOCP, `ov_ptr`/`buf_ptr` point to the pinned heap buffer, and
        // this slot stays in `local_pipes` until GQCS dequeues `ov_ptr`.
        let ok = unsafe { ReadFile(h, buf_ptr, buf_len, ptr::null_mut(), ov_ptr) };
        if ok == 0 {
            let code = last_error_code();
            if code != ERROR_IO_PENDING {
                self.in_flight = false;
                return Err(code);
            }
        }
        self.in_flight = true;
        Ok(())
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
    fn try_emit_target_exit(&mut self, spawn_probe_on_timeout: bool) {
        if self.exit_emitted.load(Ordering::Acquire) {
            return;
        }
        // SAFETY: `proc_handle` is a valid owned process handle and timeout 0 is a non-blocking poll.
        if unsafe { WaitForSingleObject(self.proc_handle.as_raw(), 0) } == WAIT_OBJECT_0 {
            let mut exit_code: u32 = 0;
            // SAFETY: `proc_handle` is valid and `exit_code` is writable.
            let ok = unsafe { GetExitCodeProcess(self.proc_handle.as_raw(), &mut exit_code) };
            let code = if ok != 0 { exit_code as i32 } else { -1 };
            if !self.cancelled.load(Ordering::Acquire)
                && !self.exit_emitted.swap(true, Ordering::AcqRel)
            {
                self.sink.on_target_exit(code);
            }
            return;
        }
        if spawn_probe_on_timeout && !self.probe_spawned {
            self.probe_spawned = true;
            let proc_handle = Arc::clone(&self.proc_handle);
            let sink = Arc::clone(&self.sink);
            let exit_emitted = Arc::clone(&self.exit_emitted);
            let cancelled = Arc::clone(&self.cancelled);
            let _ = std::thread::Builder::new()
                .name(format!("agyrs-exit-probe-{}", self.target_pid))
                .spawn(move || {
                    let code = wait_process_handle(&proc_handle).map_or(-1, |raw| raw as i32);
                    if !cancelled.load(Ordering::Acquire)
                        && !exit_emitted.swap(true, Ordering::AcqRel)
                    {
                        sink.on_target_exit(code);
                    }
                });
        }
    }

    fn emit_active_zero_once(&mut self) {
        if !self.active_zero_emitted {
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
) {
    match cmd {
        ReactorCmd::RegisterPipe { key, handle, sink } => {
            let mut slot = PipeSlot {
                handle,
                overlapped: PinnedOverlappedRead::new(),
                sink,
                in_flight: false,
                cancelled: false,
                eof_emitted: false,
            };
            slot.sink.on_armed();
            match slot.issue_read() {
                Ok(()) => {
                    local_pipes.insert(key, slot);
                }
                Err(code) => slot.fire_end_once(is_pipe_eof(code)),
            }
        }
        ReactorCmd::RearmPipe(key) => {
            if let Some(slot) = local_pipes.get_mut(&key)
                && !slot.cancelled
                && !slot.in_flight
                && let Err(code) = slot.issue_read()
            {
                close_pipe_slot(key, is_pipe_eof(code), local_pipes);
            }
        }
        ReactorCmd::CancelPipe(key) => {
            let Some(slot) = local_pipes.get_mut(&key) else {
                return;
            };
            if slot.cancelled {
                return;
            }
            slot.cancelled = true;
            slot.fire_end_once(false);
            if slot.in_flight {
                let ov_ptr = slot.overlapped.overlapped_ptr();
                // SAFETY: `slot.handle` is a valid overlapped pipe handle and `ov_ptr` points to
                // the in-flight `OVERLAPPED`; `slot` stays in `local_pipes` until GQCS returns `ov_ptr`.
                unsafe {
                    CancelIoEx(slot.handle.as_raw(), ov_ptr);
                }
            } else {
                local_pipes.remove(&key);
            }
        }
        ReactorCmd::RegisterJob {
            key,
            target_pid,
            proc_handle,
            sink,
            initial_active_zero,
            target_left_job,
        } => {
            let mut slot = JobSlot {
                target_pid,
                proc_handle,
                sink,
                exit_emitted: Arc::new(AtomicBool::new(false)),
                active_zero_emitted: false,
                probe_spawned: false,
                cancelled: Arc::new(AtomicBool::new(false)),
            };
            slot.try_emit_target_exit(initial_active_zero || target_left_job);
            if initial_active_zero {
                slot.emit_active_zero_once();
            }
            local_jobs.insert(key, slot);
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
    if ov_ptr.is_null() {
        return;
    }
    let Some(slot) = local_pipes.get_mut(&key) else {
        return;
    };
    slot.in_flight = false;
    if slot.cancelled {
        local_pipes.remove(&key);
        return;
    }
    if error.is_some() || bytes == 0 {
        close_pipe_slot(key, error.is_none_or(is_pipe_eof), local_pipes);
        return;
    }
    let len = (bytes as usize).min(PIPE_BUFFER_BYTES as usize);
    // SAFETY: `slot.in_flight` is false after GQCS completed `ov_ptr`, and `len <= PIPE_BUFFER_BYTES`.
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

fn worker_loop(reactor: &'static IocpReactor) {
    let mut local_pipes: HashMap<usize, PipeSlot> = HashMap::new();
    let mut local_jobs: HashMap<usize, JobSlot> = HashMap::new();

    loop {
        let cmds = {
            let mut shared = reactor.shared.lock();
            shared.active_pipes = local_pipes.len();
            shared.active_jobs = local_jobs.len();
            if shared.pending_cmds.is_empty() {
                if local_pipes.is_empty() && local_jobs.is_empty() {
                    shared.worker_running = false;
                    break;
                }
                Vec::new()
            } else {
                shared.pending_cmds.drain(..).collect::<Vec<_>>()
            }
        };

        if !cmds.is_empty() {
            for cmd in cmds {
                handle_cmd(cmd, &mut local_pipes, &mut local_jobs);
            }
            continue;
        }

        let port = reactor.iocp.as_raw();
        let (mut bytes, mut key, mut ov_ptr) = (0u32, 0usize, ptr::null_mut());
        // SAFETY: `port` is a valid persistent IOCP handle and all output pointers are writable.
        let ok =
            unsafe { GetQueuedCompletionStatus(port, &mut bytes, &mut key, &mut ov_ptr, INFINITE) };
        let error = (ok == 0).then(last_error_code);
        if error.is_some() && ov_ptr.is_null() {
            let mut shared = reactor.shared.lock();
            shared.active_pipes = 0;
            shared.active_jobs = 0;
            shared.worker_running = false;
            break;
        }
        if key == KEY_CONTROL {
            continue;
        }
        match key & TAG_MASK {
            TAG_PIPE => handle_pipe_completion(error, bytes, key, ov_ptr, &mut local_pipes),
            TAG_JOB => {
                if !local_jobs.contains_key(&key) {
                    let pending: Vec<_> = reactor.shared.lock().pending_cmds.drain(..).collect();
                    for cmd in pending {
                        handle_cmd(cmd, &mut local_pipes, &mut local_jobs);
                    }
                }
                handle_job_completion(bytes, key, ov_ptr, &mut local_jobs);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
#[path = "iocp_reactor_tests.rs"]
mod tests;
