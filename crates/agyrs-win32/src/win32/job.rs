//! RAII wrappers for Windows Job Objects (`ServerJob` and `CommandJob`).

use std::io;

use std::mem::{offset_of, size_of};
use std::ptr;
use std::time::Duration;

use windows_sys::Win32::Foundation::ERROR_MORE_DATA;
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob,
    JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_BASIC_LIMIT_INFORMATION,
    JOBOBJECT_BASIC_PROCESS_ID_LIST, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectBasicAccountingInformation, JobObjectBasicProcessIdList,
    JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
    TerminateJobObject,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

use super::console_break::uptime_ms;
use super::handle::{OwnedHandle, last_error_code, last_os_error, open_process_query, win32_error};

/// Outcome of [`CommandJob::graceful_stop`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopOutcome {
    /// All processes exited during the graceful `CTRL_BREAK_EVENT` window.
    Graceful,
    /// One or more processes remained after the grace window and were force-terminated.
    Forced,
    /// The job already had zero active processes before stopping began.
    AlreadyEmpty,
}

/// Anonymous Job Object guarding the MCP server lifetime with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
///
/// Note: Because the current process is assigned to this job, dropping `ServerJob` closes the last
/// handle and instructs Windows to terminate every process in the job (including the current process).
/// Callers should hold it for the lifetime of the server process.
#[derive(Debug)]
pub struct ServerJob {
    _handle: OwnedHandle,
}

fn create_job_with_limit(flags: u32, strict: bool) -> io::Result<OwnedHandle> {
    // SAFETY: Anonymous job object creation with null security attributes and null name.
    let raw = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
    // SAFETY: Ownership of the newly created job handle transfers exclusively to `OwnedHandle`.
    let handle = unsafe { OwnedHandle::from_raw(raw) }.ok_or_else(last_os_error)?;

    let result = set_limits(&handle, flags);
    if strict {
        result?;
    }
    Ok(handle)
}

fn set_limits(handle: &OwnedHandle, flags: u32) -> io::Result<()> {
    let limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
        BasicLimitInformation: JOBOBJECT_BASIC_LIMIT_INFORMATION {
            LimitFlags: flags,
            ..Default::default()
        },
        ..Default::default()
    };
    // SAFETY: `handle` is a valid job handle and `limits` matches `JobObjectExtendedLimitInformation`.
    let ok = unsafe {
        SetInformationJobObject(
            handle.as_raw(),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if ok == 0 {
        return Err(last_os_error());
    }
    Ok(())
}

fn active_processes(handle: &OwnedHandle) -> io::Result<u32> {
    let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
    // SAFETY: `handle` is a valid job handle and `info` is writable for its exact struct size.
    let ok = unsafe {
        QueryInformationJobObject(
            handle.as_raw(),
            JobObjectBasicAccountingInformation,
            (&raw mut info).cast(),
            size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
            ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(last_os_error());
    }
    Ok(info.ActiveProcesses)
}

/// Restore the private job's original limits on exit from the permitted scope.
pub(super) struct BrokerLaunchPermit<'a>(&'a ServerJob);

impl Drop for BrokerLaunchPermit<'_> {
    fn drop(&mut self) {
        // Do not let the host continue with an unintended job policy.
        if set_limits(&self.0._handle, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE).is_err() {
            std::process::abort();
        }
    }
}

impl ServerJob {
    /// Only for the forwarding supervisor, before its first worker starts.
    /// Explicit breakaway stops at the first denying ancestor. Keep our private
    /// outer job for crash cleanup while each worker gates broker creation with
    /// its own temporary permit. Ordinary children still inherit both jobs.
    pub fn permit_supervised_brokers() -> Result<(), &'static io::Error> {
        static PERMIT: std::sync::OnceLock<io::Result<BrokerLaunchPermit<'static>>> =
            std::sync::OnceLock::new();
        PERMIT
            .get_or_init(|| {
                Self::ensure_attached()
                    .map_err(io::Error::other)?
                    .broker_launch_permit()
            })
            .as_ref()
            .map(|_| ())
    }

    pub(super) fn broker_launch_permit(&self) -> io::Result<BrokerLaunchPermit<'_>> {
        use windows_sys::Win32::System::JobObjects::JOB_OBJECT_LIMIT_BREAKAWAY_OK;
        if active_processes(&self._handle)? != 1 {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        set_limits(
            &self._handle,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK,
        )?;
        Ok(BrokerLaunchPermit(self))
    }
    /// Children inherit this outer job at creation, before any per-child setup.
    /// Its last handle must live until process exit, including for one-shot CLIs.
    pub fn ensure_attached() -> Result<&'static Self, &'static io::Error> {
        static OUTER: std::sync::OnceLock<io::Result<ServerJob>> = std::sync::OnceLock::new();
        OUTER.get_or_init(Self::attach_current_process).as_ref()
    }

    /// Creates an anonymous `KILL_ON_JOB_CLOSE` Job Object and assigns the current process to it.
    pub fn attach_current_process() -> io::Result<Self> {
        let handle = create_job_with_limit(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, true)?;
        // SAFETY: `GetCurrentProcess()` returns the valid current-process pseudo-handle.
        let current = unsafe { GetCurrentProcess() };
        // SAFETY: `handle` is a valid job handle and `current` is the current-process pseudo-handle.
        let assigned = unsafe { AssignProcessToJobObject(handle.as_raw(), current) };
        if assigned == 0 {
            return Err(last_os_error());
        }
        Ok(Self { _handle: handle })
    }
}

/// Anonymous per-command Job Object providing process-tree tracking, graceful console break, and forced teardown.
#[derive(Debug)]
pub struct CommandJob {
    handle: OwnedHandle,
    // Root PID and time the child started running, after any spawn-lock wait.
    private_console: Option<(u32, u64)>,
}

impl CommandJob {
    pub(super) fn kill_on_close() -> io::Result<Self> {
        let handle = create_job_with_limit(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, true)?;
        Ok(Self {
            handle,
            private_console: None,
        })
    }

    /// Creates an anonymous Job Object with `JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION`.
    pub fn create() -> io::Result<Self> {
        // Best-effort: restricted containers may disallow modifying extended limits while still
        // permitting job membership and termination.
        let handle = create_job_with_limit(JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION, false)?;
        Ok(Self {
            handle,
            private_console: None,
        })
    }

    pub(super) fn note_console_start(&mut self, pid: u32) {
        self.private_console = Some((pid, uptime_ms()));
    }

    pub(crate) fn as_raw(&self) -> *mut std::ffi::c_void {
        self.handle.as_raw()
    }

    /// Assigns the process identified by `process` to this command job.
    pub fn assign_process_handle(&self, process: &OwnedHandle) -> io::Result<()> {
        // SAFETY: Both `self.handle` (Job) and `process` (Process) are valid owned handles.
        let ok = unsafe { AssignProcessToJobObject(self.handle.as_raw(), process.as_raw()) };
        if ok == 0 {
            return Err(last_os_error());
        }
        Ok(())
    }

    /// Returns the number of currently active processes in this job (`JobObjectBasicAccountingInformation`).
    pub fn active_processes(&self) -> io::Result<u32> {
        active_processes(&self.handle)
    }

    /// Enumerates all active PIDs in this job (`JobObjectBasicProcessIdList`), growing the query buffer dynamically.
    pub fn job_pids(&self) -> io::Result<Vec<u32>> {
        const INITIAL_CAPACITY: usize = 64;
        const MAX_CAPACITY: usize = 65_536;
        let header_bytes = offset_of!(JOBOBJECT_BASIC_PROCESS_ID_LIST, ProcessIdList);
        let mut capacity = INITIAL_CAPACITY;

        for attempt in 0..6 {
            let needed_bytes = header_bytes + capacity.max(1) * size_of::<usize>();
            let words = needed_bytes.div_ceil(size_of::<usize>());
            let mut buf = vec![0usize; words];
            let byte_len = u32::try_from(buf.len() * size_of::<usize>()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "job PID buffer size overflow")
            })?;

            // SAFETY: `buf` is `usize`-aligned (satisfying `JOBOBJECT_BASIC_PROCESS_ID_LIST`) and
            // writable for `byte_len` bytes.
            let ok = unsafe {
                QueryInformationJobObject(
                    self.handle.as_raw(),
                    JobObjectBasicProcessIdList,
                    buf.as_mut_ptr().cast(),
                    byte_len,
                    ptr::null_mut(),
                )
            };

            // SAFETY: `buf` is at least `size_of::<JOBOBJECT_BASIC_PROCESS_ID_LIST>()` bytes and aligned.
            let header = unsafe { *buf.as_ptr().cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>() };
            if ok == 0 {
                let err = last_error_code();
                if err == ERROR_MORE_DATA && attempt < 5 {
                    let assigned = header.NumberOfAssignedProcesses as usize;
                    capacity = assigned.max(capacity.saturating_mul(2)).min(MAX_CAPACITY);
                    continue;
                }
                return Err(win32_error(err));
            }

            let assigned = header.NumberOfAssignedProcesses as usize;
            let count = header.NumberOfProcessIdsInList as usize;
            if assigned > count && capacity < MAX_CAPACITY && attempt < 5 {
                capacity = assigned.max(capacity.saturating_mul(2)).min(MAX_CAPACITY);
                continue;
            }

            let max_entries =
                (buf.len() * size_of::<usize>()).saturating_sub(header_bytes) / size_of::<usize>();
            let safe_count = count.min(max_entries);
            // SAFETY: `header_bytes` lies within `buf`'s allocated byte length and is `usize`-aligned.
            let pid_ptr = unsafe { buf.as_ptr().cast::<u8>().add(header_bytes) }.cast::<usize>();
            // SAFETY: `pid_ptr` is aligned to `usize` and `safe_count` entries fit within `buf`.
            let raw_pids = unsafe { std::slice::from_raw_parts(pid_ptr, safe_count) };
            let mut pids = Vec::with_capacity(safe_count);
            for &raw_pid in raw_pids {
                if let Ok(pid) = u32::try_from(raw_pid)
                    && pid != 0
                {
                    pids.push(pid);
                }
            }
            return Ok(pids);
        }

        Err(io::Error::other(
            "job process list kept growing across retry attempts",
        ))
    }

    /// Checks whether `pid` belongs to this job via `IsProcessInJob`.
    ///
    /// Returns `None` if the process cannot be opened or queried (e.g. already exited or inaccessible).
    pub fn contains_pid(&self, pid: u32) -> Option<bool> {
        if pid == 0 {
            return Some(false);
        }
        if let Some(proc_handle) = open_process_query(pid) {
            let mut in_job = 0i32;
            // SAFETY: Both `proc_handle` and `self.handle` are valid owned handles.
            let ok =
                unsafe { IsProcessInJob(proc_handle.as_raw(), self.handle.as_raw(), &mut in_job) };
            if ok != 0 {
                return Some(in_job != 0);
            }
        }
        // Fallback when `OpenProcess` is denied (e.g. elevated/SYSTEM port owner):
        // querying our own Job Object's exact PID list requires no permissions on `pid`.
        self.job_pids().ok().map(|pids| pids.contains(&pid))
    }

    /// Force-terminates every process in this job via `TerminateJobObject`.
    pub fn terminate(&self, exit_code: u32) -> io::Result<()> {
        // SAFETY: `self.handle` is a valid job handle.
        let ok = unsafe { TerminateJobObject(self.handle.as_raw(), exit_code) };
        if ok == 0 {
            return Err(last_os_error());
        }
        Ok(())
    }

    /// Gracefully stops the job using an isolated `CTRL_BREAK_EVENT` helper for up to `grace_ms`,
    /// then escalates to `TerminateJobObject` if any process remains active.
    pub fn graceful_stop(&self, grace_ms: u64) -> io::Result<StopOutcome> {
        if self.active_processes()? == 0 {
            return Ok(StopOutcome::AlreadyEmpty);
        }

        if grace_ms > 0 {
            let deadline_ms = uptime_ms().saturating_add(grace_ms);
            let helper_sent = match self.job_pids() {
                Ok(pids) if !pids.is_empty() => {
                    match super::console_break::send_ctrl_break_via_helper(
                        &pids,
                        deadline_ms,
                        self.private_console,
                    ) {
                        Ok(sent) => sent,
                        Err(err) => {
                            eprintln!("[agyrs-shell] graceful CTRL_BREAK helper failed: {err}");
                            false
                        }
                    }
                }
                Ok(_) => false,
                Err(err) => {
                    eprintln!("[agyrs-shell] failed to query job PIDs for graceful stop: {err}");
                    false
                }
            };

            if helper_sent {
                loop {
                    if self.active_processes()? == 0 {
                        return Ok(StopOutcome::Graceful);
                    }
                    let remaining_ms = deadline_ms.saturating_sub(uptime_ms());
                    if remaining_ms == 0 {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(remaining_ms.min(50)));
                }
            }
        }

        if self.active_processes()? == 0 {
            return Ok(StopOutcome::Graceful);
        }
        self.terminate(1)?;
        Ok(StopOutcome::Forced)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win32::spawn::{SpawnSpec, spawn_process, wait_process_handle};
    use std::path::PathBuf;
    use std::time::Instant;

    fn system_exe(name: &str) -> PathBuf {
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
        PathBuf::from(root).join("System32").join(name)
    }

    #[test]
    fn empty_command_job_reports_zero_processes() {
        let job = CommandJob::create().expect("CommandJob::create should succeed");
        assert_eq!(job.active_processes().unwrap(), 0);
        assert!(job.job_pids().unwrap().is_empty());
        assert_eq!(job.contains_pid(std::process::id()), Some(false));
        assert_eq!(job.contains_pid(0), Some(false));
        assert_eq!(job.graceful_stop(100).unwrap(), StopOutcome::AlreadyEmpty);
    }

    #[tokio::test]
    async fn suspended_child_inherits_outer_job_before_per_child_assignment() {
        use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, CREATE_SUSPENDED};

        let outer = ServerJob::ensure_attached().expect("attach outer job");
        let mut child = tokio::process::Command::new(system_exe("cmd.exe"))
            .args(["/d", "/c", "exit"])
            .creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED)
            .kill_on_drop(true)
            .spawn()
            .expect("create suspended child");
        let raw = child.raw_handle().expect("child process handle");
        let mut inherited = 0;
        // SAFETY: Both handles and the writable membership flag stay live through this call.
        let ok = unsafe { IsProcessInJob(raw, outer._handle.as_raw(), &mut inherited) };
        child.kill().await.expect("reap suspended child");
        assert_ne!(ok, 0);
        assert_ne!(inherited, 0);
    }

    #[tokio::test]
    async fn managed_child_resumes_with_pipes_and_dies_on_job_close() {
        use crate::win32::spawn_in_job;
        use std::process::Stdio;
        use tokio::io::{AsyncBufReadExt, BufReader};

        let mut command = tokio::process::Command::new(system_exe("cmd.exe"));
        command
            .args(["/d", "/q", "/k", "echo ready"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let (mut child, job) = spawn_in_job(&mut command).expect("spawn managed command");
        let pid = child.id().expect("new child");
        assert_eq!(job.contains_pid(pid), Some(true));
        let mut lines = BufReader::new(child.stdout.take().expect("stdout")).lines();
        let ready = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
            .await
            .expect("primary thread resumed")
            .expect("read stdout");
        assert_eq!(ready.as_deref(), Some("ready"));
        let _stdin = child.stdin.take().expect("keep stdin open until exit");
        drop(job);
        tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .expect("closing the job must terminate the child")
            .expect("wait child");
    }

    #[test]
    fn command_job_tracks_and_terminates_spawned_process() {
        let spec = SpawnSpec {
            executable: system_exe("ping.exe"),
            args: vec!["-n".to_string(), "30".to_string(), "127.0.0.1".to_string()],
            cwd: std::env::temp_dir(),
            env: Vec::new(),
            has_stdin: false,
            merge_stderr: true,
            use_job: true,
        };
        let spawned = spawn_process(&spec).expect("spawn ping should succeed");
        let job = spawned.job.as_ref().expect("job should attach on Windows");

        assert!(job.active_processes().unwrap() >= 1);
        assert!(job.job_pids().unwrap().contains(&spawned.pid));
        assert_eq!(job.contains_pid(spawned.pid), Some(true));

        let outcome = job.graceful_stop(0).expect("forced stop should succeed");
        assert_eq!(outcome, StopOutcome::Forced);

        let _ = wait_process_handle(&spawned.process_handle).unwrap();
        assert_eq!(job.active_processes().unwrap(), 0);
    }

    #[test]
    fn graceful_stop_skips_grace_wait_for_no_console_process() {
        use std::os::windows::io::AsRawHandle;
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};
        use windows_sys::Win32::System::Threading::DETACHED_PROCESS;

        let job = CommandJob::create().expect("CommandJob::create should succeed");
        let mut child = Command::new(system_exe("ping.exe"))
            .args(["-n", "30", "127.0.0.1"])
            .current_dir(std::env::temp_dir())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(DETACHED_PROCESS)
            .spawn()
            .expect("spawn detached ping should succeed");

        // SAFETY: Both `job.handle` and `child.as_raw_handle()` are valid live OS handles.
        let assigned =
            unsafe { AssignProcessToJobObject(job.handle.as_raw(), child.as_raw_handle()) };
        if assigned == 0 {
            let err = last_os_error();
            let _ = child.kill();
            let _ = child.wait();
            panic!("AssignProcessToJobObject should succeed: {err}");
        }
        assert!(job.active_processes().unwrap() >= 1);

        let started = Instant::now();
        let outcome = job
            .graceful_stop(5_000)
            .expect("graceful_stop should escalate immediately for no-console child");
        let elapsed = started.elapsed();

        let _ = child.wait();
        assert_eq!(outcome, StopOutcome::Forced);
        assert!(
            elapsed < Duration::from_secs(3),
            "expected no-console graceful_stop to skip grace_ms wait, took {elapsed:?}"
        );
        assert_eq!(job.active_processes().unwrap(), 0);
    }
}
