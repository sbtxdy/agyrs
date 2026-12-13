//! Windows Restart Manager file-lock query with RAII session cleanup and PID-reuse verification.

use std::io;
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use windows_sys::Win32::Foundation::{ERROR_MORE_DATA, ERROR_SUCCESS};
use windows_sys::Win32::System::RestartManager::{
    CCH_RM_SESSION_KEY, RM_PROCESS_INFO, RmEndSession, RmGetList, RmRegisterResources,
    RmStartSession,
};

use super::handle::{filetime_to_u64, from_wide_slice, os_str_to_wide_null, win32_error};
use super::proc_info::query_process_metadata_with_filetime;

const MAX_RM_OWNERS: u32 = 4_096;
const MAX_REPORTED_OWNERS: usize = 16;
const MAX_RM_QUERIES: usize = 4;
pub const FILE_LOCK_QUERY_TIMEOUT: Duration = Duration::from_secs(4);

/// A single process holding an open handle to a queried file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileLockOwner {
    pub pid: u32,
    pub name: String,
    pub image_path: String,
    pub command_line: String,
}

/// Summary of processes locking a file reported by Windows Restart Manager.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileLocksInfo {
    pub total: usize,
    pub owners: Vec<FileLockOwner>,
    pub truncated: bool,
}

struct RmSession(u32);

impl Drop for RmSession {
    fn drop(&mut self) {
        // SAFETY: `self.0` is an active Restart Manager session opened by `RmStartSession`.
        unsafe {
            RmEndSession(self.0);
        }
    }
}

/// Queries Windows Restart Manager for processes currently holding open handles on `path`.
///
/// Rejects directories with `io::ErrorKind::InvalidInput`, caps returned owner details at 16
/// entries (`truncated: true` when `total > 16`), and verifies each owner's `FILETIME` creation
/// timestamp before attributing process metadata to guard against PID reuse.
pub fn query_file_locks(path: &Path) -> io::Result<FileLocksInfo> {
    let path = path.to_owned();
    bounded_query(FILE_LOCK_QUERY_TIMEOUT, move || {
        query_file_locks_inner(&path)
    })
}

// A driver may hang inside Restart Manager. Awaiting a cancelled Tokio blocking task
// would still hang runtime teardown. Keep ownership of the session and the slot on a
// dedicated thread until Windows returns, even after the caller has stopped waiting.
fn bounded_query(
    timeout: Duration,
    query: impl FnOnce() -> io::Result<FileLocksInfo> + Send + 'static,
) -> io::Result<FileLocksInfo> {
    static ACTIVE: AtomicUsize = AtomicUsize::new(0);
    struct QuerySlot;
    impl Drop for QuerySlot {
        fn drop(&mut self) {
            ACTIVE.fetch_sub(1, Ordering::Release);
        }
    }

    ACTIVE
        .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
            (count < MAX_RM_QUERIES).then_some(count + 1)
        })
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::WouldBlock,
                "All Restart Manager query slots are busy.",
            )
        })?;
    let slot = QuerySlot;
    let (send, receive) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("agyrs-file-locks".into())
        .spawn(move || {
            let _slot = slot;
            let _ = send.send(query());
        })?;
    receive.recv_timeout(timeout).map_err(|error| match error {
        mpsc::RecvTimeoutError::Timeout => io::Error::new(
            io::ErrorKind::TimedOut,
            format!(
                "Restart Manager timed out after {} ms. File lock ownership is unknown.",
                timeout.as_millis()
            ),
        ),
        mpsc::RecvTimeoutError::Disconnected => {
            io::Error::other("Restart Manager query worker exited without a result.")
        }
    })?
}

fn query_file_locks_inner(path: &Path) -> io::Result<FileLocksInfo> {
    let meta = std::fs::metadata(path)?;
    if meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Expected an existing file.",
        ));
    }

    let mut session_handle: u32 = 0;
    let mut session_key = [0u16; (CCH_RM_SESSION_KEY as usize) + 1];
    // SAFETY: `session_key` has `CCH_RM_SESSION_KEY + 1` writable UTF-16 code units as required.
    let err = unsafe { RmStartSession(&mut session_handle, 0, session_key.as_mut_ptr()) };
    if err != ERROR_SUCCESS {
        return Err(win32_error(err));
    }
    let session = RmSession(session_handle);

    let wide_path = os_str_to_wide_null(path.as_os_str());
    let files = [wide_path.as_ptr()];
    // SAFETY: `session.0` is active and `files` contains 1 valid NUL-terminated UTF-16 path pointer.
    let err = unsafe {
        RmRegisterResources(session.0, 1, files.as_ptr(), 0, ptr::null(), 0, ptr::null())
    };
    if err != ERROR_SUCCESS {
        return Err(win32_error(err));
    }

    // Pre-allocate 32 slots so the common 0..=32 locking-process case completes in a single
    // Restart Manager system handle scan instead of scanning twice (`count == 0` then `needed`).
    const INITIAL_RM_SLOTS: usize = 32;
    let mut raw_owners: Vec<RM_PROCESS_INFO> = vec![RM_PROCESS_INFO::default(); INITIAL_RM_SLOTS];
    let mut last_err = ERROR_SUCCESS;
    for _ in 0..4 {
        let mut needed: u32 = 0;
        let mut count = raw_owners.len() as u32;
        let mut reboot_reasons: u32 = 0;
        let owners_ptr = if raw_owners.is_empty() {
            ptr::null_mut()
        } else {
            raw_owners.as_mut_ptr()
        };

        // SAFETY: `owners_ptr` is null when `count == 0`, or writable for `count` `RM_PROCESS_INFO` elements.
        let err = unsafe {
            RmGetList(
                session.0,
                &mut needed,
                &mut count,
                owners_ptr,
                &mut reboot_reasons,
            )
        };
        if err == ERROR_MORE_DATA && needed > 0 && needed <= MAX_RM_OWNERS {
            raw_owners.resize(needed as usize, RM_PROCESS_INFO::default());
            last_err = err;
            continue;
        }
        if err != ERROR_SUCCESS {
            return Err(win32_error(err));
        }

        let total = (count as usize).min(raw_owners.len());
        let limit = total.min(MAX_REPORTED_OWNERS);
        let mut owners = Vec::with_capacity(limit);
        for entry in &raw_owners[..limit] {
            let pid = entry.Process.dwProcessId;
            let started_100ns = filetime_to_u64(entry.Process.ProcessStartTime);
            let expected = (started_100ns != 0).then_some(started_100ns);
            let proc_meta = query_process_metadata_with_filetime(pid, expected);
            let (name, image_path, command_line) = match proc_meta {
                Some(m) => (m.name, m.image_path, m.command_line),
                None => (
                    from_wide_slice(&entry.strAppName),
                    String::new(),
                    String::new(),
                ),
            };
            owners.push(FileLockOwner {
                pid,
                name,
                image_path,
                command_line,
            });
        }

        return Ok(FileLocksInfo {
            total,
            owners,
            truncated: total > MAX_REPORTED_OWNERS,
        });
    }

    Err(win32_error(last_err))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocked_restart_manager_does_not_hold_up_the_caller() {
        let (release, blocked) = mpsc::channel();
        let result = bounded_query(Duration::from_millis(20), move || {
            let _ = blocked.recv_timeout(Duration::from_secs(2));
            Err(io::Error::other("worker resumed"))
        });
        release.send(()).unwrap();
        let err = result.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(err.to_string().contains("20 ms"));
    }

    #[test]
    fn rejects_directory_and_missing_paths() {
        let dir_err = query_file_locks(&std::env::temp_dir()).unwrap_err();
        assert_eq!(dir_err.kind(), io::ErrorKind::InvalidInput);

        let missing =
            std::env::temp_dir().join(format!("nonexistent-rm-{}.tmp", uuid::Uuid::new_v4()));
        let missing_err = query_file_locks(&missing).unwrap_err();
        assert_eq!(missing_err.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn queries_locks_on_open_temp_file() {
        use std::fs::OpenOptions;
        use std::io::Write;

        let path =
            std::env::temp_dir().join(format!("agyrs-shell-rm-test-{}.tmp", uuid::Uuid::new_v4()));
        let mut file = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&path)
            .expect("create temp file should succeed");
        file.write_all(b"lock-probe").unwrap();
        file.flush().unwrap();

        let result = query_file_locks(&path);
        drop(file);
        let _ = std::fs::remove_file(&path);

        let info = result.expect("query_file_locks should succeed on regular file");
        assert!(info.owners.len() <= MAX_REPORTED_OWNERS);
        assert_eq!(info.truncated, info.total > MAX_REPORTED_OWNERS);
    }
}
