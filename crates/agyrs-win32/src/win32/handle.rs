//! RAII Win32 handle wrapper, wide-string conversions, and shared low-level helpers.

use std::ffi::{OsStr, c_void};
use std::fmt;
use std::io;

use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::FromRawHandle;

use windows_sys::Win32::Foundation::{
    CloseHandle, FALSE, FILETIME, GetLastError, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};

/// 100-nanosecond intervals between 1601-01-01 (Windows FILETIME epoch) and 1970-01-01 (Unix epoch).
pub(crate) const WINDOWS_TO_UNIX_EPOCH_100NS: u64 = 116_444_736_000_000_000;

/// RAII owner of a Win32 kernel `HANDLE` (process, thread, job, pipe, or file).
///
/// Guarantees deterministic `CloseHandle` on `Drop` and rejects null and `INVALID_HANDLE_VALUE`
/// (which also prevents accidentally wrapping pseudo-handles such as `GetCurrentProcess()`).
pub struct OwnedHandle(*mut c_void);

// SAFETY: Win32 kernel object handles (process, thread, job, pipe, file) are process-wide rather
// than thread-affine, so ownership can safely move across threads.
unsafe impl Send for OwnedHandle {}

// SAFETY: Concurrent Win32 query/wait/terminate calls on a shared kernel handle are synchronized
// by the OS kernel, and `&OwnedHandle` never closes the handle.
unsafe impl Sync for OwnedHandle {}

impl OwnedHandle {
    /// Takes ownership of a raw Win32 handle, returning `None` if it is null or `INVALID_HANDLE_VALUE`.
    ///
    /// # Safety
    /// If `raw` is non-null and not `INVALID_HANDLE_VALUE`, the caller must transfer exclusive
    /// ownership of a valid, closeable Win32 kernel handle that will not be closed elsewhere.
    pub unsafe fn from_raw(raw: *mut c_void) -> Option<Self> {
        if raw.is_null() || raw == INVALID_HANDLE_VALUE {
            return None;
        }
        Some(Self(raw))
    }

    /// Returns the underlying raw handle without transferring ownership.
    pub fn as_raw(&self) -> *mut c_void {
        self.0
    }

    /// Releases ownership and returns the underlying raw handle without closing it.
    pub fn into_raw(self) -> *mut c_void {
        let raw = self.0;
        std::mem::forget(self);
        raw
    }

    /// Converts an owned file or pipe handle into a `std::fs::File`.
    pub fn into_file(self) -> std::fs::File {
        let raw = self.into_raw();
        // SAFETY: `self` exclusively owned a valid Win32 file/pipe handle and `into_raw` disarms Drop.
        unsafe { std::fs::File::from_raw_handle(raw) }
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: `self.0` is an exclusively owned valid handle (checked non-null / non-invalid on construction).
        unsafe {
            CloseHandle(self.0);
        }
    }
}

impl fmt::Debug for OwnedHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "OwnedHandle({:p})", self.0)
    }
}

/// Encodes a Rust UTF-8 string as a NUL-terminated UTF-16 vector for Win32 `W` APIs.
pub(super) fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Encodes an `OsStr` as a NUL-terminated UTF-16 vector, preserving Windows wide paths losslessly.
pub(super) fn os_str_to_wide_null(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

/// Decodes a UTF-16 slice into a `String`, stopping at the first NUL code unit if present.
pub(super) fn from_wide_slice(slice: &[u16]) -> String {
    let end = slice
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(slice.len());
    String::from_utf16_lossy(&slice[..end])
}

/// Rejects strings containing embedded NUL bytes before crossing a NUL-terminated Win32 API boundary.
pub(crate) fn ensure_no_interior_nul(value: &str, field: &str) -> io::Result<()> {
    if value.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{field} must not contain interior NUL characters"),
        ));
    }
    Ok(())
}

/// Rejects `OsStr` values containing embedded NUL code units.
pub(crate) fn ensure_os_str_no_interior_nul(value: &OsStr, field: &str) -> io::Result<()> {
    if value.encode_wide().any(|unit| unit == 0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{field} must not contain interior NUL characters"),
        ));
    }
    Ok(())
}

pub(crate) fn last_os_error() -> io::Error {
    io::Error::last_os_error()
}

pub(crate) fn last_error_code() -> u32 {
    // SAFETY: GetLastError reads the calling thread's last-error slot and has no preconditions.
    unsafe { GetLastError() }
}

pub(crate) fn win32_error(code: u32) -> io::Error {
    io::Error::from_raw_os_error(code as i32)
}

pub(crate) fn open_process_query(pid: u32) -> Option<OwnedHandle> {
    if pid == 0 {
        return None;
    }
    // SAFETY: OpenProcess returns either null or a freshly opened owned process handle.
    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid) };
    // SAFETY: Ownership of the newly opened handle transfers exclusively to `OwnedHandle`.
    unsafe { OwnedHandle::from_raw(raw) }
}

pub(crate) fn filetime_to_u64(ft: FILETIME) -> u64 {
    (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime)
}

pub(crate) fn ticks_100ns_to_unix_ms(ticks: u64) -> Option<u64> {
    ticks
        .checked_sub(WINDOWS_TO_UNIX_EPOCH_100NS)
        .map(|delta| delta / 10_000)
}

pub(crate) fn process_creation_100ns(handle: &OwnedHandle) -> Option<u64> {
    let mut created = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: `handle` is a valid process handle opened with query access and all output pointers are writable.
    let ok = unsafe {
        GetProcessTimes(
            handle.as_raw(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
    };
    if ok == 0 {
        return None;
    }
    Some(filetime_to_u64(created))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ptr;

    #[test]
    fn wide_roundtrip_and_nul_truncation() {
        assert_eq!(to_wide_null(""), vec![0]);
        let wide = to_wide_null("hello 世界 🚀");
        assert_eq!(wide.last(), Some(&0));
        assert_eq!(from_wide_slice(&wide), "hello 世界 🚀");
        assert_eq!(from_wide_slice(&wide[..wide.len() - 1]), "hello 世界 🚀");

        let with_trailing = [b'a' as u16, b'b' as u16, 0, b'c' as u16, 0];
        assert_eq!(from_wide_slice(&with_trailing), "ab");
    }

    #[test]
    fn owned_handle_rejects_null_and_invalid_sentinel() {
        // SAFETY: Passing null returns None and never closes anything.
        assert!(unsafe { OwnedHandle::from_raw(ptr::null_mut()) }.is_none());
        // SAFETY: Passing the INVALID_HANDLE_VALUE sentinel returns None and never closes anything.
        assert!(unsafe { OwnedHandle::from_raw((-1isize) as *mut c_void) }.is_none());
    }

    #[test]
    fn filetime_conversion_matches_unix_epoch() {
        assert_eq!(ticks_100ns_to_unix_ms(WINDOWS_TO_UNIX_EPOCH_100NS), Some(0));
        assert_eq!(
            ticks_100ns_to_unix_ms(WINDOWS_TO_UNIX_EPOCH_100NS + 1_700_000_000_000 * 10_000),
            Some(1_700_000_000_000)
        );
        assert_eq!(ticks_100ns_to_unix_ms(0), None);
        assert_eq!(
            ticks_100ns_to_unix_ms(WINDOWS_TO_UNIX_EPOCH_100NS - 1),
            None
        );
    }

    #[test]
    fn rejects_interior_nul_strings() {
        assert!(ensure_no_interior_nul("clean", "field").is_ok());
        assert_eq!(
            ensure_no_interior_nul("bad\0val", "field")
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
    }
}
