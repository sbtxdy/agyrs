//! Windows Restart Manager file-lock query with RAII session cleanup and PID-reuse verification.

use std::io;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{ERROR_MORE_DATA, ERROR_SUCCESS};
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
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
    FileLocksInfo::query_with_timeout(path, FILE_LOCK_QUERY_TIMEOUT)
}

impl FileLocksInfo {
    /// Query a single file under one wait budget, including metadata lookup and worker startup.
    /// The wait is capped at the CLI limit. A timed-out worker retains its slot until Windows
    /// releases the Restart Manager session.
    pub fn query_with_timeout(path: &Path, timeout: Duration) -> io::Result<Self> {
        let path = path.to_owned();
        bounded_query(timeout.min(FILE_LOCK_QUERY_TIMEOUT), move |deadline| {
            check_deadline(deadline)?;
            if std::fs::metadata(&path)?.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Expected an existing file.",
                ));
            }
            query_file_locks_inner(&[path], deadline)
        })
    }
}

pub const MAX_LOCK_SCAN_DEPTH: u8 = 8;
const MAX_SCAN_ENTRIES: usize = 1024;
const MAX_SCAN_FILES: usize = 256;

/// Coverage of a bounded directory query. Owners refer to the whole registered file set.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FileLockScan {
    pub max_depth: u8,
    pub files: usize,
    pub entries: usize,
    pub skipped: usize,
    pub depth_limited: usize,
    pub limit_reached: bool,
}

/// CLI query. Directory traversal and a single Restart Manager session share one slot and timeout.
pub fn query_path_locks(
    path: &Path,
    max_depth: u8,
    cancelled: impl Fn() -> bool + Send + 'static,
) -> io::Result<(FileLocksInfo, Option<FileLockScan>)> {
    if max_depth > MAX_LOCK_SCAN_DEPTH {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "File lock scan depth exceeds limit.",
        ));
    }
    let root = path.to_owned();
    bounded_query(FILE_LOCK_QUERY_TIMEOUT, move |deadline| {
        let check = || {
            if cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            check_deadline(deadline)
        };
        check()?;
        let meta = std::fs::symlink_metadata(&root)?;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            && std::fs::metadata(&root)?.is_dir()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Use a directory without a reparse point.",
            ));
        }
        if !meta.is_dir() {
            check()?;
            return Ok((query_file_locks_inner(&[root], deadline)?, None));
        }
        let (files, scan) = collect_lock_files(root, max_depth, &check)?;
        check()?;
        Ok((query_file_locks_inner(&files, deadline)?, Some(scan)))
    })
}

fn collect_lock_files(
    root: PathBuf,
    max_depth: u8,
    check: &impl Fn() -> io::Result<()>,
) -> io::Result<(Vec<PathBuf>, FileLockScan)> {
    let mut scan = FileLockScan {
        max_depth,
        ..FileLockScan::default()
    };
    let mut files = Vec::new();
    let mut pending = std::collections::VecDeque::from([(root, 0)]);
    'walk: while let Some((dir, depth)) = pending.pop_front() {
        check()?;
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(err) if depth == 0 => return Err(err),
            Err(_) => {
                scan.skipped += 1;
                continue;
            }
        };
        for entry in entries {
            check()?;
            if scan.entries == MAX_SCAN_ENTRIES || files.len() == MAX_SCAN_FILES {
                scan.limit_reached = true;
                break 'walk;
            }
            scan.entries += 1;
            let Ok((entry, meta)) = entry.and_then(|e| e.metadata().map(|meta| (e, meta))) else {
                scan.skipped += 1;
                continue;
            };
            // DirEntry::metadata does not follow symlinks. Also skip junctions and other reparse points.
            if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                scan.skipped += 1;
            } else if meta.is_file() {
                files.push(entry.path());
            } else if meta.is_dir() && depth < max_depth {
                pending.push_back((entry.path(), depth + 1));
            } else if meta.is_dir() {
                scan.depth_limited += 1;
            } else {
                scan.skipped += 1;
            }
        }
    }
    scan.files = files.len();
    Ok((files, scan))
}

// A driver may hang inside Restart Manager. Awaiting a cancelled Tokio blocking task
// would still hang runtime teardown. Keep ownership of the session and the slot on a
// dedicated thread until Windows returns, even after the caller has stopped waiting.
fn bounded_query<T: Send + 'static>(
    timeout: Duration,
    query: impl FnOnce(Instant) -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    static ACTIVE: AtomicUsize = AtomicUsize::new(0);
    struct QuerySlot;
    impl Drop for QuerySlot {
        fn drop(&mut self) {
            ACTIVE.fetch_sub(1, Ordering::Release);
        }
    }

    if timeout.is_zero() {
        return Err(io::ErrorKind::TimedOut.into());
    }
    let deadline = Instant::now() + timeout;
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
            let _ = send.send(query(deadline));
        })?;
    let remaining = deadline.saturating_duration_since(Instant::now());
    receive
        .recv_timeout(remaining)
        .map_err(|error| match error {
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

// A Windows call already in progress can outlive the waiter. Never start the next
// probe after the same deadline, including after metadata lookup or a list resize.
fn check_deadline(deadline: Instant) -> io::Result<()> {
    if Instant::now() >= deadline {
        return Err(io::ErrorKind::TimedOut.into());
    }
    Ok(())
}

fn query_file_locks_inner(paths: &[PathBuf], deadline: Instant) -> io::Result<FileLocksInfo> {
    if paths.is_empty() {
        return Ok(FileLocksInfo {
            total: 0,
            owners: Vec::new(),
            truncated: false,
        });
    }
    let mut session_handle: u32 = 0;
    let mut session_key = [0u16; (CCH_RM_SESSION_KEY as usize) + 1];
    check_deadline(deadline)?;
    // SAFETY: `session_key` has `CCH_RM_SESSION_KEY + 1` writable UTF-16 code units as required.
    let err = unsafe { RmStartSession(&mut session_handle, 0, session_key.as_mut_ptr()) };
    if err != ERROR_SUCCESS {
        return Err(win32_error(err));
    }
    let session = RmSession(session_handle);

    let wide_paths: Vec<_> = paths
        .iter()
        .map(|path| os_str_to_wide_null(path.as_os_str()))
        .collect();
    let files: Vec<_> = wide_paths.iter().map(|path| path.as_ptr()).collect();
    check_deadline(deadline)?;
    // SAFETY: The active session and all NUL-terminated paths outlive this call. Count is bounded by MAX_SCAN_FILES.
    let err = unsafe {
        RmRegisterResources(
            session.0,
            files.len() as u32,
            files.as_ptr(),
            0,
            ptr::null(),
            0,
            ptr::null(),
        )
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

        check_deadline(deadline)?;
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
            check_deadline(deadline)?;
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
        let result = bounded_query::<()>(Duration::from_millis(20), move |_| {
            let _ = blocked.recv_timeout(Duration::from_secs(2));
            Err(io::Error::other("worker resumed"))
        });
        release.send(()).unwrap();
        let err = result.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(err.to_string().contains("20 ms"));
    }

    #[test]
    fn exhausted_file_lock_budget_skips_even_the_metadata_lookup() {
        let err = FileLocksInfo::query_with_timeout(&std::env::temp_dir(), Duration::ZERO)
            .expect_err("an expired query must not start a worker");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert_eq!(FILE_LOCK_QUERY_TIMEOUT, Duration::from_secs(4));
    }

    #[test]
    fn expired_budget_after_metadata_stops_before_restart_manager() {
        let path = std::env::current_exe().unwrap();
        let deadline = Instant::now();
        assert!(std::fs::metadata(&path).unwrap().is_file());
        let err = query_file_locks_inner(&[path], deadline).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn directory_scan_limits_depth_and_file_count_and_checks_cancellation() {
        let root = std::env::temp_dir().join(format!("agyrs-lock-scan-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("sub/deeper")).unwrap();
        for name in ["top", "sub/one", "sub/deeper/two"] {
            std::fs::write(root.join(name), b"").unwrap();
        }
        for depth in 0..=2 {
            let (paths, scan) = collect_lock_files(root.clone(), depth, &|| Ok(())).unwrap();
            assert_eq!(paths.len(), usize::from(depth) + 1);
            assert_eq!(scan.depth_limited, usize::from(depth < 2));
            assert_eq!(scan.skipped, 0);
            assert!(!scan.limit_reached);
        }
        for i in 0..MAX_SCAN_FILES {
            std::fs::write(root.join(format!("file{i}")), b"").unwrap();
        }
        let (paths, scan) = collect_lock_files(root.clone(), 1, &|| Ok(())).unwrap();
        assert_eq!(paths.len(), MAX_SCAN_FILES);
        assert!(scan.limit_reached);
        assert!(scan.entries <= MAX_SCAN_ENTRIES);
        let cancelled =
            collect_lock_files(root.clone(), 1, &|| Err(io::ErrorKind::Interrupted.into()));
        assert_eq!(cancelled.unwrap_err().kind(), io::ErrorKind::Interrupted);
        assert_eq!(
            query_path_locks(&root, MAX_LOCK_SCAN_DEPTH + 1, || false)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        std::fs::remove_dir_all(root).unwrap();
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
