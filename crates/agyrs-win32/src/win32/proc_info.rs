//! Process metadata inspection (`QueryFullProcessImageNameW`, `NtQueryInformationProcess(60)`,
//! and Toolhelp snapshot image-name fallback for elevated/SYSTEM services).

use std::collections::HashMap;
use std::io;
use std::mem::size_of;
use std::path::Path;

use windows_sys::Wdk::System::Threading::{
    NtQueryInformationProcess, ProcessCommandLineInformation,
};
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, UNICODE_STRING,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::JobObjects::IsProcessInJob;
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    QueryFullProcessImageNameW,
};

use super::handle::{
    OwnedHandle, from_wide_slice, last_error_code, open_process_query, process_creation_100ns,
};
use super::job::CommandJob;
use super::parent_exit::ParentExitWatch;

const MAX_TOOLHELP_PROCESSES: usize = 65_536;

/// Basic identifying metadata for a live Windows process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessMetadata {
    pub pid: u32,
    pub name: String,
    pub image_path: String,
    pub command_line: String,
}

/// Outcome of direct `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)` metadata lookup.
pub(crate) enum DirectMetadataResult {
    Resolved(ProcessMetadata),
    AccessDenied,
    Unavailable,
}

fn for_each_toolhelp_process(mut visit: impl FnMut(u32, &[u16]) -> bool) {
    // SAFETY: `TH32CS_SNAPPROCESS` with PID 0 takes a system-wide process snapshot and returns
    // either `INVALID_HANDLE_VALUE` or a freshly owned kernel handle.
    let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    // SAFETY: Ownership transfers exclusively to `OwnedHandle` (rejects null and `INVALID_HANDLE_VALUE`).
    let Some(snap) = (unsafe { OwnedHandle::from_raw(raw) }) else {
        return;
    };

    // SAFETY: `PROCESSENTRY32W` is a plain Win32 POD struct; zero-initialization plus setting
    // `dwSize` satisfies `Process32FirstW` / `Process32NextW` preconditions.
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;

    // SAFETY: `snap` is a valid Toolhelp snapshot handle and `entry.dwSize` is initialized.
    if unsafe { Process32FirstW(snap.as_raw(), &mut entry) } == 0 {
        return;
    }

    for _ in 0..MAX_TOOLHELP_PROCESSES {
        if !visit(entry.th32ProcessID, &entry.szExeFile) {
            break;
        }
        // SAFETY: `snap` remains valid and `entry.dwSize` stays set for `Process32NextW`.
        if unsafe { Process32NextW(snap.as_raw(), &mut entry) } == 0 {
            break;
        }
    }
}

/// Captures a best-effort PID -> executable filename map via `CreateToolhelp32Snapshot`.
///
/// Unlike `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)`, Toolhelp snapshots can read image
/// filenames (`szExeFile`) for elevated and SYSTEM service processes from an unprivileged session.
pub(crate) fn snapshot_process_names() -> HashMap<u32, String> {
    let mut names = HashMap::new();
    for_each_toolhelp_process(|pid, exe_wide| {
        if pid != 0 {
            let exe = from_wide_slice(exe_wide);
            if !exe.is_empty() {
                names.insert(pid, exe);
            }
        }
        true
    });
    names
}

fn lookup_process_name_via_toolhelp(target_pid: u32) -> Option<String> {
    if target_pid == 0 {
        return None;
    }
    let mut found = None;
    for_each_toolhelp_process(|pid, exe_wide| {
        if pid == target_pid {
            let exe = from_wide_slice(exe_wide);
            if !exe.is_empty() {
                found = Some(exe);
            }
            return false;
        }
        true
    });
    found
}

pub(super) fn query_image_path(handle: &OwnedHandle) -> String {
    let mut buf = vec![0u16; 32_768];
    let mut len = buf.len() as u32;
    // SAFETY: `handle` is a valid process handle and `buf` is writable for `len` UTF-16 code units.
    let ok = unsafe {
        QueryFullProcessImageNameW(
            handle.as_raw(),
            PROCESS_NAME_WIN32,
            buf.as_mut_ptr(),
            &mut len,
        )
    };
    if ok == 0 {
        return String::new();
    }
    let count = (len as usize).min(buf.len());
    String::from_utf16_lossy(&buf[..count])
}

pub(super) fn query_command_line(handle: &OwnedHandle) -> String {
    // `ProcessCommandLineInformation` (class 60) writes a `UNICODE_STRING` header followed by
    // the counted UTF-16 string inside the caller-supplied buffer. `UNICODE_STRING.Length` is u16.
    let header = size_of::<UNICODE_STRING>();
    let capacity_bytes = header + 65_536;
    let words = capacity_bytes.div_ceil(size_of::<usize>());
    let mut buf = vec![0usize; words];
    let buf_bytes = buf.len() * size_of::<usize>();
    let buf_len = buf_bytes as u32;
    let mut returned: u32 = 0;

    // SAFETY: `buf` is `usize`-aligned (satisfying `UNICODE_STRING` alignment) and writable for `buf_len` bytes.
    let status = unsafe {
        NtQueryInformationProcess(
            handle.as_raw(),
            ProcessCommandLineInformation,
            buf.as_mut_ptr().cast(),
            buf_len,
            &mut returned,
        )
    };
    let returned = returned as usize;
    if status != 0 || returned < header || returned > buf_bytes {
        return String::new();
    }

    // SAFETY: `returned >= size_of::<UNICODE_STRING>()` and `buf` is aligned for `UNICODE_STRING`.
    let text = unsafe { *buf.as_ptr().cast::<UNICODE_STRING>() };
    let byte_len = usize::from(text.Length);
    let max_len = usize::from(text.MaximumLength);
    if byte_len == 0 || byte_len > max_len || (byte_len & 1) != 0 || text.Buffer.is_null() {
        return String::new();
    }
    if !text.Buffer.is_aligned() {
        return String::new();
    }

    let base_addr = buf.as_ptr() as usize;
    let str_addr = text.Buffer as usize;
    let Some(offset) = str_addr.checked_sub(base_addr) else {
        return String::new();
    };
    if offset < header
        || offset
            .checked_add(byte_len)
            .is_none_or(|end| end > returned)
    {
        return String::new();
    }

    // SAFETY: `offset` lies inside `buf[header..returned]` and is 2-byte aligned (derived from
    // `text.Buffer.is_aligned()` and `buf`'s 8-byte alignment).
    let ptr = unsafe { buf.as_ptr().cast::<u8>().add(offset).cast::<u16>() };
    // SAFETY: `ptr` is non-null, 2-byte aligned, and valid for `byte_len / 2` initialized `u16`
    // elements because `offset + byte_len <= returned` and `byte_len` is even.
    let units = unsafe { std::slice::from_raw_parts(ptr, byte_len / 2) };
    String::from_utf16_lossy(units)
}

fn metadata_from_handle(pid: u32, handle: &OwnedHandle) -> ProcessMetadata {
    let image_path = query_image_path(handle);
    let name = Path::new(&image_path)
        .file_name()
        .map(|file| file.to_string_lossy().into_owned())
        .unwrap_or_default();
    let command_line = query_command_line(handle);
    ProcessMetadata {
        pid,
        name,
        image_path,
        command_line,
    }
}

/// Attempts direct `OpenProcess` metadata resolution without taking a Toolhelp snapshot.
pub(crate) fn query_process_metadata_direct(pid: u32) -> DirectMetadataResult {
    if pid == 0 {
        return DirectMetadataResult::Unavailable;
    }
    let Some(handle) = open_process_query(pid) else {
        return if last_error_code() == ERROR_ACCESS_DENIED {
            DirectMetadataResult::AccessDenied
        } else {
            DirectMetadataResult::Unavailable
        };
    };
    DirectMetadataResult::Resolved(metadata_from_handle(pid, &handle))
}

/// Queries process metadata verified against an exact Windows 100ns `FILETIME` creation timestamp.
///
/// When `expected_start_100ns` is `Some`, strictly requires a verified `OpenProcess` handle and
/// never bypasses `FILETIME` validation via Toolhelp.
pub(crate) fn query_process_metadata_with_filetime(
    pid: u32,
    expected_start_100ns: Option<u64>,
) -> Option<ProcessMetadata> {
    let handle = open_process_query(pid)?;
    if let Some(expected) = expected_start_100ns {
        let actual = process_creation_100ns(&handle)?;
        if actual != expected {
            return None;
        }
    }
    let mut meta = metadata_from_handle(pid, &handle);
    // `handle` remains open, pinning the PID against reuse while filling an inaccessible image name.
    if meta.name.is_empty()
        && let Some(name) = lookup_process_name_via_toolhelp(pid)
    {
        meta.name = name;
    }
    Some(meta)
}

/// Resolves a [`DirectMetadataResult`] with a lazy Toolhelp name fallback for empty names or
/// `ERROR_ACCESS_DENIED` (e.g. elevated or SYSTEM services).
pub(crate) fn resolve_direct_metadata(
    pid: u32,
    direct: DirectMetadataResult,
    fallback_name: impl FnOnce() -> Option<String>,
) -> Option<ProcessMetadata> {
    match direct {
        DirectMetadataResult::Resolved(mut meta) => {
            if meta.name.is_empty()
                && let Some(name) = fallback_name()
            {
                meta.name = name;
            }
            Some(meta)
        }
        DirectMetadataResult::AccessDenied => Some(ProcessMetadata {
            pid,
            name: fallback_name()?,
            image_path: String::new(),
            command_line: String::new(),
        }),
        DirectMetadataResult::Unavailable => None,
    }
}

fn query_image_basename(handle: &OwnedHandle) -> String {
    let mut stack_buf = [0u16; 512];
    let mut len = stack_buf.len() as u32;
    // SAFETY: `handle` is a valid process handle and `stack_buf` is writable for `len` UTF-16 units.
    let ok = unsafe {
        QueryFullProcessImageNameW(
            handle.as_raw(),
            PROCESS_NAME_WIN32,
            stack_buf.as_mut_ptr(),
            &mut len,
        )
    };
    let full = if ok != 0 {
        let count = (len as usize).min(stack_buf.len());
        String::from_utf16_lossy(&stack_buf[..count])
    } else {
        query_image_path(handle)
    };
    Path::new(&full)
        .file_name()
        .map(|file| file.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Lightweight batch lookup of executable basenames for `pids`.
///
/// Avoids per-PID `NtQueryInformationProcess(ProcessCommandLineInformation)` allocations and
/// takes at most one lazy Toolhelp snapshot across the entire batch when any PID is access-denied.
pub fn query_process_names(pids: &[u32]) -> Vec<(u32, Option<String>)> {
    let mut results: Vec<(u32, Option<String>)> = Vec::with_capacity(pids.len());
    let mut fallback_indices: Vec<usize> = Vec::new();

    for &pid in pids {
        if pid == 0 {
            results.push((pid, None));
            continue;
        }
        let name = if let Some(handle) = open_process_query(pid) {
            let base = query_image_basename(&handle);
            if base.is_empty() {
                fallback_indices.push(results.len());
                None
            } else {
                Some(base)
            }
        } else {
            if last_error_code() == ERROR_ACCESS_DENIED {
                fallback_indices.push(results.len());
            }
            None
        };
        results.push((pid, name));
    }

    if !fallback_indices.is_empty() {
        let snap = snapshot_process_names();
        for idx in fallback_indices {
            let pid = results[idx].0;
            if let Some(name) = snap.get(&pid)
                && !name.is_empty()
            {
                results[idx].1 = Some(name.clone());
            }
        }
    }

    results
}

/// Queries process image name, full path, and command line for `pid`, falling back to a Toolhelp
/// snapshot for image name when `OpenProcess` is denied (e.g. elevated or SYSTEM services).
pub fn query_process_metadata(pid: u32) -> Option<ProcessMetadata> {
    resolve_direct_metadata(pid, query_process_metadata_direct(pid), || {
        lookup_process_name_via_toolhelp(pid)
    })
}

/// Returns `true` when `name` is a transient Windows console host (`conhost.exe` or `openconsole.exe`).
pub fn is_transient_console_host_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("conhost.exe") || name.eq_ignore_ascii_case("openconsole.exe")
}

impl CommandJob {
    /// Watch one member after the command's IOCP registration has been released.
    /// `None` means it left the job between enumeration and registration. The callback
    /// must only signal the waiter, as dropping the guard joins the callback.
    pub fn watch_member_exit(
        &self,
        pid: u32,
        on_exit: impl Fn() + Send + Sync + 'static,
    ) -> io::Result<Option<ParentExitWatch>> {
        // SAFETY: OpenProcess accepts an arbitrary PID and returns a fresh handle or null.
        let raw = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                pid,
            )
        };
        // SAFETY: This is the sole owner of the handle returned by OpenProcess.
        let Some(process) = (unsafe { OwnedHandle::from_raw(raw) }) else {
            let err = io::Error::last_os_error();
            return if err.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
                Ok(None)
            } else {
                Err(err)
            };
        };
        // Check membership on the handle we will wait on, even if the PID was recycled.
        let mut member = 0;
        // SAFETY: Both handles are live and `member` is writable for a BOOL.
        if unsafe { IsProcessInJob(process.as_raw(), self.as_raw(), &mut member) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if member == 0 {
            return Ok(None);
        }
        ParentExitWatch::register(process, on_exit).map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_process_metadata_reads_self_and_verifies_filetime() {
        let pid = std::process::id();
        let meta = query_process_metadata(pid).expect("self metadata should resolve");
        assert_eq!(meta.pid, pid);
        assert!(!meta.name.is_empty());
        assert!(!meta.image_path.is_empty());
        assert!(!meta.command_line.is_empty());

        assert!(query_process_metadata_with_filetime(pid, Some(1)).is_none());
        assert!(query_process_metadata(0).is_none());

        let batch = query_process_names(&[pid, 0]);
        assert_eq!(batch.len(), 2);
        assert_eq!(batch[0].0, pid);
        assert_eq!(batch[0].1.as_deref(), Some(meta.name.as_str()));
        assert_eq!(batch[1], (0, None));
    }

    #[test]
    fn toolhelp_snapshot_resolves_self_and_system_process_name() {
        let self_pid = std::process::id();
        let direct = query_process_metadata(self_pid).expect("self metadata should resolve");
        let snap = snapshot_process_names();
        let snap_name = snap
            .get(&self_pid)
            .expect("Toolhelp snapshot should contain current process");
        assert!(
            snap_name.eq_ignore_ascii_case(&direct.name),
            "snapshot={snap_name:?} direct={:?}",
            direct.name
        );
        assert_eq!(
            lookup_process_name_via_toolhelp(self_pid).as_deref(),
            Some(snap_name.as_str())
        );
        assert!(lookup_process_name_via_toolhelp(0).is_none());

        // PID 4 (Windows System kernel process) normally denies unprivileged OpenProcess;
        // Toolhelp fallback must still supply its process name whenever PID 4 is present.
        if snap.contains_key(&4) {
            let sys =
                query_process_metadata(4).expect("PID 4 should resolve via Toolhelp fallback");
            assert_eq!(sys.pid, 4);
            assert!(!sys.name.is_empty());
        }
    }

    #[test]
    fn transient_console_host_names_match_case_insensitively() {
        assert!(is_transient_console_host_name("conhost.exe"));
        assert!(is_transient_console_host_name("CONHOST.EXE"));
        assert!(is_transient_console_host_name("OpenConsole.exe"));
        assert!(is_transient_console_host_name("openconsole.exe"));
        assert!(!is_transient_console_host_name("cmd.exe"));
        assert!(!is_transient_console_host_name("pwsh.exe"));
        assert!(!is_transient_console_host_name(""));
    }
}
