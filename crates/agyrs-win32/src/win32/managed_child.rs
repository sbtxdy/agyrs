//! Start a fixed command or pipe-backed language server under a private kill-on-close job.
use super::handle::{OwnedHandle, last_error_code, last_os_error, win32_error};
use super::job::{CommandJob, ServerJob};
use super::spawn::{SpawnSpec, SpawnedProcess};
use std::io;
use std::mem::size_of;
use tokio::process::{Child, Command};
use windows_sys::Win32::Foundation::ERROR_NO_MORE_FILES;
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, GetProcessIdOfThread, OpenThread, ResumeThread,
    THREAD_QUERY_LIMITED_INFORMATION, THREAD_SUSPEND_RESUME,
};

fn private_job() -> io::Result<CommandJob> {
    // Even if the launcher dies between spawn and assignment, Windows reaps the
    // suspended child via the outer job inherited at creation.
    ServerJob::ensure_attached().map_err(io::Error::other)?;
    CommandJob::kill_on_close()
}

impl SpawnSpec {
    /// Run a fixed native command with explicit paths and environment. The
    /// last job handle kills the whole tree, including on cancellation. Keep
    /// the outer job for the suspended fallback's pre-assignment window.
    pub fn spawn_managed(&self) -> io::Result<SpawnedProcess> {
        if !self.use_job
            || self.env.is_empty()
            || !self.executable.is_absolute()
            || !self.cwd.is_absolute()
            || self.executable.to_str().is_none()
            || self.cwd.to_str().is_none()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "managed launch requires a job, explicit environment and absolute Unicode paths",
            ));
        }
        self.spawn_bound(private_job()?)
    }
}

/// Spawn with Tokio's original pipe and argument handling. Dropping the returned
/// job terminates the entire tree, even if the original child has already exited.
pub fn spawn_in_job(command: &mut Command) -> io::Result<(Child, CommandJob)> {
    let job = private_job()?;
    let mut child = command
        .creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED)
        .kill_on_drop(true)
        .spawn()?;
    if let Err(err) = assign_and_resume(&job, &child) {
        // Assignment itself can fail, in which case closing the job is insufficient.
        let _ = child.start_kill();
        return Err(err);
    }
    Ok((child, job))
}

fn assign_and_resume(job: &CommandJob, child: &Child) -> io::Result<()> {
    let process = child
        .raw_handle()
        .ok_or_else(|| io::Error::other("missing suspended process handle"))?;
    // SAFETY: The job and the new child both retain their respective live handles.
    if unsafe { AssignProcessToJobObject(job.as_raw(), process) } == 0 {
        return Err(last_os_error());
    }
    let pid = child
        .id()
        .ok_or_else(|| io::Error::other("missing suspended process ID"))?;
    let thread = initial_thread(pid)?;
    // SAFETY: The handle grants THREAD_SUSPEND_RESUME on this child's initial thread.
    match unsafe { ResumeThread(thread.as_raw()) } {
        1 => Ok(()),
        u32::MAX => Err(last_os_error()),
        _ => Err(io::Error::other("unexpected primary thread suspend count")),
    }
}

// Tokio exposes the process handle but not the primary thread. A newly created
// suspended process has a single thread. Reject ambiguous snapshots and confirm
// the owner after opening the handle, since the snapshot's TID could be reused.
fn initial_thread(pid: u32) -> io::Result<OwnedHandle> {
    // SAFETY: A thread snapshot takes no process filter and returns an owned handle.
    let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    // SAFETY: Ownership of a successful snapshot transfers exactly once.
    let snapshot = unsafe { OwnedHandle::from_raw(raw) }.ok_or_else(last_os_error)?;
    let mut entry = THREADENTRY32 {
        dwSize: size_of::<THREADENTRY32>() as u32,
        ..Default::default()
    };
    let mut tid = None;
    // SAFETY: The snapshot remains live and entry is initialized to the required size.
    let mut found = unsafe { Thread32First(snapshot.as_raw(), &mut entry) };
    while found != 0 {
        if entry.th32OwnerProcessID == pid && tid.replace(entry.th32ThreadID).is_some() {
            return Err(io::Error::other("ambiguous suspended process threads"));
        }
        entry.dwSize = size_of::<THREADENTRY32>() as u32;
        // SAFETY: The snapshot and writable entry remain valid for this enumeration.
        found = unsafe { Thread32Next(snapshot.as_raw(), &mut entry) };
    }
    let status = last_error_code();
    if status != ERROR_NO_MORE_FILES {
        return Err(win32_error(status));
    }
    let tid = tid.ok_or_else(|| io::Error::other("missing primary thread"))?;
    let access = THREAD_SUSPEND_RESUME | THREAD_QUERY_LIMITED_INFORMATION;
    // SAFETY: Open the enumerated thread with only the rights needed below.
    let raw = unsafe { OpenThread(access, 0, tid) };
    // SAFETY: The non-inheritable thread handle is exclusively owned here.
    let thread = unsafe { OwnedHandle::from_raw(raw) }.ok_or_else(last_os_error)?;
    // SAFETY: The thread handle grants THREAD_QUERY_LIMITED_INFORMATION.
    if unsafe { GetProcessIdOfThread(thread.as_raw()) } != pid {
        return Err(io::Error::other("primary thread owner changed"));
    }
    Ok(thread)
}
