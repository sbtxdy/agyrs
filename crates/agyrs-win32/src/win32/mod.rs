//! L0 Windows native FFI & RAII layer.
//!
//! This module is the sole location in the crate permitted to use `unsafe`. All Win32 handles and
//! Restart Manager sessions are wrapped in RAII guards with deterministic cleanup on `Drop`.

#![allow(unsafe_code, reason = "L0 Windows FFI quarantine module")]

mod attr_list;
mod broker;
mod cmd_batch;
mod codepage;
mod console_break;
mod directory;
mod file_locks;
mod fs_native;
mod handle;
mod iocp_pipe;
mod iocp_reactor;
mod job;
mod managed_child;
mod parent_exit;
mod pipe_lock;
mod proc_info;
mod registry;
mod reparse;
mod snapshot;
mod spawn;
mod tcp;
mod user_sid;
mod usn;

pub use broker::BrokerPipe;
pub use cmd_batch::{
    MAX_CMD_EXE_CMDLINE_UTF16, MAX_WIN32_CMDLINE_UTF16, build_cmd_batch_command_line,
};
pub use codepage::{WindowsCodePages, chinese_system_locale_code_page, system_code_pages};
pub use console_break::{CONSOLE_BREAK_HELPER_ARG, run_console_break_helper};
pub use directory::{DirectoryEntry, visit_directory};
pub use file_locks::{
    FILE_LOCK_QUERY_TIMEOUT, FileLockOwner, FileLockScan, FileLocksInfo, MAX_LOCK_SCAN_DEPTH,
    query_file_locks, query_path_locks,
};
pub use fs_native::{
    WinFileIdentity, create_new_for_publish, file_change_stamp, file_identity_and_links,
    mark_file_for_deletion, replace_file_posix,
};
pub use handle::OwnedHandle;
pub use iocp_pipe::OverlappedPipe;
pub use iocp_reactor::{
    DirectoryAction, DirectoryChange, DirectoryEvent, DirectoryWatch, IocpReactorStats,
    JobWatchRegistration, JobWatchSink, PipeEventSink, PipeRearmHandle, PipeRegistration,
    iocp_reactor_stats, register_directory_watch, register_job_watch, register_overlapped_pipe,
};
pub use job::{CommandJob, ServerJob, StopOutcome};
pub use managed_child::spawn_in_job;
pub use parent_exit::{
    ParentExitWatch, host_process_identity, is_antigravity_terminal_peer, set_startup_env,
    watch_parent_exit,
};
pub use pipe_lock::{NamedPipeLockError, with_named_pipe_lock};
pub use proc_info::{
    ProcessMetadata, is_transient_console_host_name, query_process_metadata, query_process_names,
};
pub use registry::{RegistryPathSnapshot, read_long_paths_enabled, read_registry_paths};
pub use reparse::read_link_or_app_exec_target;
pub use snapshot::{ReadOnlySnapshot, SnapshotDirectory, ensure_snapshot_dir, pin_directory};
pub use spawn::{
    SpawnSpec, SpawnedProcess, spawn_cmd_batch, spawn_cmd_command, spawn_process,
    terminate_process_handle, wait_process_handle,
};
pub use tcp::{
    PortOwnerInfo, TcpListenerInfo, enumerate_tcp_listeners, enumerate_tcp_listeners_filtered,
    lookup_port_owner, probe_loopback_port_owners,
};
pub use user_sid::current_user_sid;
pub use usn::{JournalCursor, NtfsJournal};

pub use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, FALSE, STILL_ACTIVE, WAIT_TIMEOUT};
use windows_sys::Win32::System::Diagnostics::Debug::{
    SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SEM_NOOPENFILEERRORBOX, SetErrorMode,
};
use windows_sys::Win32::System::Threading::{
    GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    WaitForSingleObject,
};

use handle::{last_error_code, open_process_query, process_creation_100ns, ticks_100ns_to_unix_ms};

const STILL_ACTIVE_CODE: u32 = STILL_ACTIVE as u32;

/// Suppresses Windows Error Reporting and critical-error dialogs for this process and inherited children.
pub fn suppress_wer_dialogs() {
    let mask = SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX;
    // SAFETY: `SetErrorMode` configures process-wide dialog suppression with valid `SEM_*` bits.
    let previous = unsafe { SetErrorMode(mask) };
    // SAFETY: Merging `previous | mask` preserves prior caller error-mode bits while keeping suppression active.
    unsafe {
        SetErrorMode(previous | mask);
    }
}

fn check_pid_alive(pid: u32, treat_access_denied_as_alive: bool) -> bool {
    if pid == 0 {
        return false;
    }

    // SAFETY: `OpenProcess` with `SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION` is safe for any PID.
    let raw = unsafe {
        OpenProcess(
            PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
            FALSE,
            pid,
        )
    };
    // SAFETY: Ownership transfers exclusively to `OwnedHandle`.
    if let Some(handle) = unsafe { OwnedHandle::from_raw(raw) } {
        // SAFETY: `handle` has `SYNCHRONIZE` access and timeout is 0 (non-blocking poll).
        return unsafe { WaitForSingleObject(handle.as_raw(), 0) } == WAIT_TIMEOUT;
    }
    let Some(handle) = open_process_query(pid) else {
        // `ERROR_ACCESS_DENIED` means the PID exists (e.g. elevated/protected process).
        return treat_access_denied_as_alive && last_error_code() == ERROR_ACCESS_DENIED;
    };
    let mut exit_code: u32 = 0;
    // SAFETY: `handle` is a valid process handle opened with `PROCESS_QUERY_LIMITED_INFORMATION`.
    let ok = unsafe { GetExitCodeProcess(handle.as_raw(), &mut exit_code) };
    ok != 0 && exit_code == STILL_ACTIVE_CODE
}

/// Checks whether a Windows process with `pid` is currently alive.
///
/// Prefers `WaitForSingleObject(handle, 0) == WAIT_TIMEOUT` to avoid ambiguity when a process
/// exits with code `259` (`STILL_ACTIVE`), falling back to `GetExitCodeProcess` if `SYNCHRONIZE`
/// access is denied.
pub fn is_pid_alive(pid: u32) -> bool {
    check_pid_alive(pid, true)
}

/// Checks whether a same-user owned process with `pid` is currently alive.
///
/// Unlike [`is_pid_alive`], `ERROR_ACCESS_DENIED` returns `false` because same-user
/// artifacts (`agyrs` supervisors/sessions/spills) are always queryable by the owning user,
/// so `ACCESS_DENIED` indicates Windows reused the PID for an elevated or system process.
pub fn is_owned_pid_alive(pid: u32) -> bool {
    check_pid_alive(pid, false)
}

/// Returns the process creation timestamp as Unix epoch milliseconds via `GetProcessTimes`.
pub fn process_start_ms(pid: u32) -> Option<u64> {
    let created_100ns = process_creation_time_100ns(pid)?;
    ticks_100ns_to_unix_ms(created_100ns)
}

/// Returns the raw Windows FILETIME creation timestamp (100ns ticks since 1601-01-01) for `pid`.
pub fn process_creation_time_100ns(pid: u32) -> Option<u64> {
    if pid == 0 {
        return None;
    }
    let handle = open_process_query(pid)?;
    process_creation_100ns(&handle)
}

/// Checks whether the exact process instance identified by `(pid, expected_creation_100ns)` is still alive.
///
/// Guards against Windows PID reuse by comparing `GetProcessTimes` `CreationTime` before confirming
/// liveness via `WaitForSingleObject(handle, 0) == WAIT_TIMEOUT` (or `GetExitCodeProcess == STILL_ACTIVE`
/// when `SYNCHRONIZE` access is unavailable).
pub fn is_same_process_alive(pid: u32, expected_creation_100ns: u64) -> bool {
    if pid == 0 || expected_creation_100ns == 0 {
        return false;
    }
    // SAFETY: `OpenProcess` with `SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION` is safe for any PID.
    let raw = unsafe {
        OpenProcess(
            PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
            FALSE,
            pid,
        )
    };
    // SAFETY: Ownership transfers exclusively to `OwnedHandle`.
    if let Some(handle) = unsafe { OwnedHandle::from_raw(raw) } {
        if process_creation_100ns(&handle) != Some(expected_creation_100ns) {
            return false;
        }
        // SAFETY: `handle` has `SYNCHRONIZE` access and timeout is 0 (non-blocking poll).
        return unsafe { WaitForSingleObject(handle.as_raw(), 0) } == WAIT_TIMEOUT;
    }
    let Some(handle) = open_process_query(pid) else {
        return false;
    };
    if process_creation_100ns(&handle) != Some(expected_creation_100ns) {
        return false;
    }
    let mut exit_code: u32 = 0;
    // SAFETY: `handle` is a valid process handle opened with `PROCESS_QUERY_LIMITED_INFORMATION`.
    let ok = unsafe { GetExitCodeProcess(handle.as_raw(), &mut exit_code) };
    ok != 0 && exit_code == STILL_ACTIVE_CODE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_process_and_locale_queries_work() {
        suppress_wer_dialogs();
        assert!(codepage::active_code_page() > 0);
        assert!(!is_pid_alive(0));
        assert!(!is_owned_pid_alive(0));
        assert!(process_start_ms(0).is_none());
        assert!(process_creation_time_100ns(0).is_none());
        assert!(!is_same_process_alive(0, 1));

        let self_pid = std::process::id();
        assert!(is_pid_alive(self_pid));
        assert!(is_owned_pid_alive(self_pid));
        let started = process_start_ms(self_pid).expect("self process start time should be Some");
        // Must be a plausible Unix epoch ms after 2020-01-01.
        assert!(
            started > 1_577_836_800_000,
            "unexpected start_ms: {started}"
        );
        let created_100ns =
            process_creation_time_100ns(self_pid).expect("self creation_100ns should be Some");
        assert!(is_same_process_alive(self_pid, created_100ns));
        assert!(!is_same_process_alive(
            self_pid,
            created_100ns.saturating_add(1)
        ));
    }
}
