//! Overlapped Windows named pipe wrapper supporting synchronous [`std::io::Read`] and IOCP registration.

use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::io::{self, Read};
use std::ptr::{self, NonNull};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};

use windows_sys::Win32::Foundation::{
    ERROR_BROKEN_PIPE, ERROR_HANDLE_EOF, ERROR_IO_PENDING, ERROR_PIPE_NOT_CONNECTED, FALSE,
    GENERIC_WRITE, TRUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED,
    FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, PIPE_ACCESS_INBOUND, ReadFile,
};
use windows_sys::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{
    CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows_sys::Win32::System::Threading::{CreateEventW, ResetEvent};

use super::handle::{OwnedHandle, last_error_code, last_os_error, to_wide_null, win32_error};
use super::pipe_security::PipeSecurity;

/// 64 KiB kernel pipe buffer (matches `OutputChannel` spill buffer and cuts bulk-I/O pipe stalls 16x).
pub(super) const PIPE_BUFFER_BYTES: u32 = 64 * 1024;

static PIPE_SEQ: AtomicU64 = AtomicU64::new(0);
static PIPE_HASH_STATE: LazyLock<RandomState> = LazyLock::new(RandomState::new);

/// Server read end of a single-instance overlapped named pipe.
///
/// Supports synchronous [`Read`] (via a lazily allocated manual-reset event) for existing callers
/// and tests, or can be consumed by `register_overlapped_pipe` for IOCP-driven streaming.
#[derive(Debug)]
pub struct OverlappedPipe {
    handle: OwnedHandle,
    sync_event: Option<OwnedHandle>,
}

impl OverlappedPipe {
    /// Extracts the underlying overlapped pipe handle for IOCP registration, dropping any
    /// lazily created synchronous wait event.
    pub(super) fn into_owned_handle(self) -> OwnedHandle {
        drop(self.sync_event);
        self.handle
    }

    fn ensure_sync_event(&mut self) -> io::Result<*mut std::ffi::c_void> {
        if let Some(ref ev) = self.sync_event {
            return Ok(ev.as_raw());
        }
        // SAFETY: Creating an unnamed manual-reset, initially unsignaled Win32 event object.
        let raw = unsafe { CreateEventW(ptr::null(), TRUE, FALSE, ptr::null()) };
        // SAFETY: Ownership transfers exclusively to `OwnedHandle`.
        let ev = unsafe { OwnedHandle::from_raw(raw) }.ok_or_else(last_os_error)?;
        let ev_raw = ev.as_raw();
        self.sync_event = Some(ev);
        Ok(ev_raw)
    }
}

fn next_pipe_name() -> String {
    let pid = std::process::id();
    let seq = PIPE_SEQ.fetch_add(1, Ordering::Relaxed);
    let hash = PIPE_HASH_STATE.hash_one((pid, seq));
    format!(r"\\.\pipe\agyrs-io-{pid}-{seq}-{hash:016x}")
}

fn create_named_overlapped_pipe_pair(
    pipe_name: &str,
    client_access: u32,
) -> io::Result<(OverlappedPipe, OwnedHandle)> {
    let wide_name = to_wide_null(pipe_name);
    // Only child ends become inheritable, transiently inside SPAWN_INHERIT_LOCK.
    let security = PipeSecurity::current_user()?;
    let sa = security.attributes();

    // SAFETY: `wide_name` is NUL-terminated UTF-16 and `sa` is valid for `CreateNamedPipeW`.
    let read_raw = unsafe {
        CreateNamedPipeW(
            wide_name.as_ptr(),
            PIPE_ACCESS_INBOUND | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            0,
            PIPE_BUFFER_BYTES,
            0,
            &sa,
        )
    };
    // SAFETY: Ownership of the newly created server pipe handle transfers exclusively to `OwnedHandle`.
    let read_handle = unsafe { OwnedHandle::from_raw(read_raw) }.ok_or_else(last_os_error)?;

    // SAFETY: `wide_name` is NUL-terminated UTF-16 and `sa` is valid for `CreateFileW`.
    let write_raw = unsafe {
        CreateFileW(
            wide_name.as_ptr(),
            client_access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            &sa,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            ptr::null_mut(),
        )
    };
    // SAFETY: Ownership of the newly opened client pipe handle transfers exclusively to `OwnedHandle`.
    // If `CreateFileW` fails, `read_handle` drops cleanly on early return.
    let write_handle = unsafe { OwnedHandle::from_raw(write_raw) }.ok_or_else(last_os_error)?;

    Ok((
        OverlappedPipe {
            handle: read_handle,
            sync_event: None,
        },
        write_handle,
    ))
}

/// Creates a single-instance overlapped server read pipe paired with a synchronous client write handle.
pub(super) fn create_overlapped_pipe_pair() -> io::Result<(OverlappedPipe, OwnedHandle)> {
    let pipe_name = next_pipe_name();
    create_named_overlapped_pipe_pair(&pipe_name, GENERIC_WRITE)
}

pub(super) fn is_pipe_eof(code: u32) -> bool {
    matches!(
        code,
        ERROR_BROKEN_PIPE | ERROR_HANDLE_EOF | ERROR_PIPE_NOT_CONNECTED
    )
}

fn map_pipe_read_error(code: u32) -> io::Result<usize> {
    if is_pipe_eof(code) {
        Ok(0)
    } else {
        Err(win32_error(code))
    }
}

#[repr(C)]
struct OverlappedRead {
    overlapped: OVERLAPPED,
    buf: [u8; PIPE_BUFFER_BYTES as usize],
}

/// Heap-pinned `OverlappedRead` buffer addressed via raw pointer so `HashMap` moves never retag
/// the kernel-owned buffer while an overlapped `ReadFile` is in flight.
pub(super) struct PinnedOverlappedRead {
    ptr: NonNull<OverlappedRead>,
    in_flight: bool,
}

// SAFETY: Only the uniquely owning pointer moves between workers. The allocation remains
// pinned and a cancelled read is neither accessed nor freed until its IOCP packet is dequeued.
unsafe impl Send for PinnedOverlappedRead {}

impl PinnedOverlappedRead {
    pub(super) fn new() -> Self {
        let mut uninit = Box::<OverlappedRead>::new_uninit();
        let raw = uninit.as_mut_ptr();
        // SAFETY: `raw` is a valid, aligned heap allocation for `OverlappedRead`.
        unsafe {
            ptr::write_bytes(raw, 0, 1);
        }
        // SAFETY: Zero-initializing all bytes produces a valid `OVERLAPPED` and `[u8; PIPE_BUFFER_BYTES]`.
        let initialized = unsafe { uninit.assume_init() };
        // SAFETY: `Box::into_raw` always returns a non-null pointer.
        let ptr = unsafe { NonNull::new_unchecked(Box::into_raw(initialized)) };
        Self {
            ptr,
            in_flight: false,
        }
    }

    pub(super) fn in_flight(&self) -> bool {
        self.in_flight
    }

    /// Accept only the completion for this slot, or a synchronous error from its `ReadFile`.
    pub(super) fn complete(&mut self, overlapped: *mut OVERLAPPED) -> bool {
        if !self.in_flight || self.overlapped_ptr() != overlapped {
            return false;
        }
        self.in_flight = false;
        true
    }

    pub(super) fn overlapped_ptr(&self) -> *mut OVERLAPPED {
        // SAFETY: `self.ptr` points to a live heap-allocated `OverlappedRead`.
        unsafe { &raw mut (*self.ptr.as_ptr()).overlapped }
    }

    pub(super) fn begin_read(&mut self) -> (*mut OVERLAPPED, *mut u8, u32) {
        assert!(!self.in_flight, "cannot reuse an outstanding OVERLAPPED");
        self.in_flight = true;
        let raw = self.ptr.as_ptr();
        let overlapped = self.overlapped_ptr();
        // SAFETY: The previous request has completed and this read has not yet been issued.
        unsafe {
            ptr::write(overlapped, OVERLAPPED::default());
        }
        // SAFETY: `raw` points to a live heap-allocated `OverlappedRead`; `buf` is disjoint from `overlapped`.
        let buf = unsafe { &raw mut (*raw).buf }.cast::<u8>();
        (overlapped, buf, PIPE_BUFFER_BYTES)
    }

    /// # Safety
    /// Caller must ensure no overlapped `ReadFile` is in flight (`!in_flight`) and `len <= PIPE_BUFFER_BYTES`.
    pub(super) unsafe fn slice(&self, len: usize) -> &[u8] {
        // SAFETY: `self.ptr` points to a live heap-allocated `OverlappedRead` and `!in_flight`.
        let buf_ptr = unsafe { &raw const (*self.ptr.as_ptr()).buf }.cast::<u8>();
        // SAFETY: Caller guarantees `!in_flight` and `len <= PIPE_BUFFER_BYTES`.
        unsafe { std::slice::from_raw_parts(buf_ptr, len) }
    }
}

impl Drop for PinnedOverlappedRead {
    fn drop(&mut self) {
        // Recovery parks outstanding allocations for a later dequeue. Even if the reactor
        // itself is torn down, abandoning an unacknowledged allocation is safer than freeing it.
        if self.in_flight {
            return;
        }
        // SAFETY: `self.ptr` was created from `Box::into_raw` and is only dropped after any
        // in-flight overlapped operation has drained from IOCP.
        unsafe {
            drop(Box::from_raw(self.ptr.as_ptr()));
        }
    }
}

impl Read for OverlappedPipe {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let ev_raw = self.ensure_sync_event()?;
        // SAFETY: `ev_raw` is a valid manual-reset event handle owned by `self.sync_event`.
        if unsafe { ResetEvent(ev_raw) } == 0 {
            return Err(last_os_error());
        }

        let max_chunk = u32::try_from(buf.len()).unwrap_or(u32::MAX);
        let mut overlapped = OVERLAPPED {
            hEvent: ev_raw,
            ..Default::default()
        };
        let mut immediate_bytes: u32 = 0;
        // SAFETY: `self.handle` is a valid overlapped pipe handle, `buf` is writable for
        // `max_chunk` bytes, and both `buf` and `overlapped` remain live on the stack until
        // `GetOverlappedResult(..., TRUE)` finishes or `ReadFile` fails synchronously without I/O pending.
        let ok = unsafe {
            ReadFile(
                self.handle.as_raw(),
                buf.as_mut_ptr(),
                max_chunk,
                &mut immediate_bytes,
                &mut overlapped,
            )
        };
        if ok == 0 {
            let err = last_error_code();
            if err != ERROR_IO_PENDING {
                return map_pipe_read_error(err);
            }
        }

        let mut transferred: u32 = 0;
        // SAFETY: `ReadFile` either completed (`ok != 0`) or returned `ERROR_IO_PENDING`, so
        // `GetOverlappedResult(..., TRUE)` completes before `buf` or `overlapped` go out of scope.
        let gor_ok = unsafe {
            GetOverlappedResult(self.handle.as_raw(), &overlapped, &mut transferred, TRUE)
        };
        if gor_ok != 0 {
            return Ok(transferred as usize);
        }
        map_pipe_read_error(last_error_code())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::time::Duration;

    #[test]
    fn output_pipe_is_user_only_and_non_inheritable() {
        let (pipe, writer) = create_overlapped_pipe_pair().expect("same-user connection");
        super::super::pipe_security::assert_user_only(pipe.into_owned_handle());
        super::super::pipe_security::assert_user_only(writer);
    }

    #[test]
    fn overlapped_pipe_sync_read_streams_and_hits_eof_on_close() {
        let (mut pipe, write_handle) = create_overlapped_pipe_pair().expect("create pipe pair");
        let mut empty_buf = [];
        assert_eq!(pipe.read(&mut empty_buf).expect("empty read"), 0);

        let mut writer = write_handle.into_file();
        writer.write_all(b"first-").expect("write first chunk");
        writer.flush().expect("flush first chunk");

        let mut buf = [0u8; 64];
        let n1 = pipe.read(&mut buf).expect("immediate buffered read");
        assert_eq!(&buf[..n1], b"first-");

        // Delayed write from a background thread exercises the `ERROR_IO_PENDING` wait path.
        let writer_thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            writer.write_all(b"second").expect("write second chunk");
            writer.flush().expect("flush second chunk");
            drop(writer);
        });

        let mut rest = Vec::new();
        pipe.read_to_end(&mut rest).expect("read_to_end until EOF");
        writer_thread.join().expect("writer thread join");
        assert_eq!(rest, b"second");
        assert_eq!(pipe.read(&mut buf).expect("subsequent read after EOF"), 0);
    }

    #[test]
    fn failed_client_open_releases_the_server_instance() {
        use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, GENERIC_READ};

        // The server is inbound. Requesting a reader forces the client open to fail
        // after server creation. A leaked server would prevent reusing the same name.
        let name = next_pipe_name();
        let err = create_named_overlapped_pipe_pair(&name, GENERIC_READ).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(ERROR_ACCESS_DENIED as i32));
        create_named_overlapped_pipe_pair(&name, GENERIC_WRITE).expect("released server");
    }

    #[test]
    fn overlapped_pipe_rejects_second_client_when_max_instances_is_one() {
        let pipe_name = next_pipe_name();
        let (_pipe, _write) = create_named_overlapped_pipe_pair(&pipe_name, GENERIC_WRITE)
            .expect("create initial pipe pair");
        let wide_name = to_wide_null(&pipe_name);
        // SAFETY: The name is NUL-terminated. Null attributes open a non-inheritable handle.
        let second_raw = unsafe {
            CreateFileW(
                wide_name.as_ptr(),
                GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                ptr::null(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                ptr::null_mut(),
            )
        };
        // SAFETY: Checking sentinel return from `CreateFileW`.
        let second = unsafe { OwnedHandle::from_raw(second_raw) };
        assert!(
            second.is_none(),
            "second CreateFileW client must be rejected when nMaxInstances == 1"
        );
    }
}
