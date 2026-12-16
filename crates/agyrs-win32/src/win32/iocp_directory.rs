//! Recursive NTFS notifications on the shared completion port.

use super::{
    PIPE_BUFFER_BYTES, PinnedOverlappedRead, ReactorCmd, TAG_DIRECTORY, alloc_key, bind_overlapped,
    get_reactor,
};
use crate::win32::handle::{
    OwnedHandle, ensure_os_str_no_interior_nul, from_wide_slice, last_error_code, last_os_error,
    os_str_to_wide_null, win32_error,
};
use std::collections::HashMap;
use std::ffi::{OsString, c_void};
use std::io;
use std::mem::{offset_of, size_of};
use std::os::windows::ffi::OsStringExt;
use std::path::{Component, Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_IO_PENDING, ERROR_NOTIFY_ENUM_DIR, HANDLE, TRUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ACTION_ADDED, FILE_ACTION_MODIFIED, FILE_ACTION_REMOVED,
    FILE_ACTION_RENAMED_NEW_NAME, FILE_ACTION_RENAMED_OLD_NAME, FILE_ATTRIBUTE_DIRECTORY,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE,
    FILE_NOTIFY_CHANGE_ATTRIBUTES, FILE_NOTIFY_CHANGE_CREATION, FILE_NOTIFY_CHANGE_DIR_NAME,
    FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SECURITY,
    FILE_NOTIFY_CHANGE_SIZE, FILE_NOTIFY_EXTENDED_INFORMATION, FILE_READ_ATTRIBUTES,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_STANDARD_INFO, FileStandardInfo,
    GetFileInformationByHandleEx, GetVolumeInformationByHandleW, OPEN_EXISTING,
    READ_DIRECTORY_NOTIFY_INFORMATION_CLASS, ReadDirectoryNotifyExtendedInformation,
};
use windows_sys::Win32::System::IO::{CancelIoEx, LPOVERLAPPED_COMPLETION_ROUTINE, OVERLAPPED};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::core::BOOL;

const FILTER: FILE_NOTIFY_CHANGE = FILE_NOTIFY_CHANGE_FILE_NAME
    | FILE_NOTIFY_CHANGE_DIR_NAME
    | FILE_NOTIFY_CHANGE_ATTRIBUTES
    | FILE_NOTIFY_CHANGE_SIZE
    | FILE_NOTIFY_CHANGE_LAST_WRITE
    | FILE_NOTIFY_CHANGE_CREATION
    | FILE_NOTIFY_CHANGE_SECURITY;

// A static import would prevent process startup on systems lacking the Ex API.
type ReadChanges = unsafe extern "system" fn(
    HANDLE,
    *mut c_void,
    u32,
    BOOL,
    FILE_NOTIFY_CHANGE,
    *mut u32,
    *mut OVERLAPPED,
    LPOVERLAPPED_COMPLETION_ROUTINE,
    READ_DIRECTORY_NOTIFY_INFORMATION_CLASS,
) -> BOOL;

fn resolve_reader() -> Option<ReadChanges> {
    // SAFETY: kernel32 is loaded for the process lifetime. Both names are NUL terminated.
    let module = unsafe { GetModuleHandleW(windows_sys::w!("kernel32.dll")) };
    if module.is_null() {
        return None;
    }
    // SAFETY: The module handle and the export name remain valid throughout the lookup.
    let address = unsafe { GetProcAddress(module, windows_sys::s!("ReadDirectoryChangesExW")) }?;
    // SAFETY: ReadChanges matches the ABI of this exact kernel32 export.
    Some(unsafe {
        std::mem::transmute::<unsafe extern "system" fn() -> isize, ReadChanges>(address)
    })
}

fn ntfs_reader(filesystem: &str, reader: Option<ReadChanges>) -> io::Result<ReadChanges> {
    if !filesystem.eq_ignore_ascii_case("NTFS") {
        return Err(io::Error::new(io::ErrorKind::Unsupported, "requires NTFS"));
    }
    reader.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "ReadDirectoryChangesExW unavailable",
        )
    })
}

fn open_directory(root: &Path) -> io::Result<(OwnedHandle, ReadChanges)> {
    ensure_os_str_no_interior_nul(root.as_os_str(), "watch root")?;
    let path = os_str_to_wide_null(root.as_os_str());
    // SAFETY: The directory path is NUL terminated. No template or security attributes are used.
    let raw = unsafe {
        CreateFileW(
            path.as_ptr(),
            FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
            ptr::null_mut(),
        )
    };
    // SAFETY: Transfer ownership of the new directory handle exactly once.
    let handle = unsafe { OwnedHandle::from_raw(raw) }.ok_or_else(last_os_error)?;
    // Query the opened object so junctions and mounted volumes use the actual filesystem.
    let mut name = [0u16; 32];
    // SAFETY: The handle is live, name is writable for the specified length, other outputs optional.
    let ok = unsafe {
        GetVolumeInformationByHandleW(
            handle.as_raw(),
            ptr::null_mut(),
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            name.as_mut_ptr(),
            name.len() as u32,
        )
    };
    if ok == 0 {
        return Err(last_os_error());
    }
    let reader = ntfs_reader(&from_wide_slice(&name), resolve_reader())?;
    Ok((handle, reader))
}

/// Rename halves may arrive in different packets or cross the watch boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirectoryAction {
    Added,
    Removed,
    Modified,
    RenamedFrom,
    RenamedTo,
}

#[derive(Debug, PartialEq, Eq)]
pub struct DirectoryChange {
    pub relative_path: PathBuf,
    pub action: DirectoryAction,
    pub is_directory: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum DirectoryEvent {
    Changes(Vec<DirectoryChange>),
    /// The stream lost events but the next read is armed.
    Rescan,
    /// Monitoring ended unexpectedly. Replace the watcher before rescanning.
    Interrupted,
    /// The root handle is pending deletion and monitoring ended.
    RootRemoved,
}

// Parse from bytes: the final record can end before the C struct's trailing padding.
// Reject the entire packet on a malformed record, including an invalid second rename half.
fn decode(mut bytes: &[u8]) -> Option<Vec<DirectoryChange>> {
    type Record = FILE_NOTIFY_EXTENDED_INFORMATION;
    const NAME: usize = offset_of!(Record, FileName);
    let mut changes = Vec::new();
    loop {
        let field = |offset: usize| -> Option<u32> {
            Some(u32::from_le_bytes(
                bytes.get(offset..offset + 4)?.try_into().ok()?,
            ))
        };
        let next = field(offset_of!(Record, NextEntryOffset))? as usize;
        let action = match field(offset_of!(Record, Action))? {
            FILE_ACTION_ADDED => DirectoryAction::Added,
            FILE_ACTION_REMOVED => DirectoryAction::Removed,
            FILE_ACTION_MODIFIED => DirectoryAction::Modified,
            FILE_ACTION_RENAMED_OLD_NAME => DirectoryAction::RenamedFrom,
            FILE_ACTION_RENAMED_NEW_NAME => DirectoryAction::RenamedTo,
            _ => return None,
        };
        let attributes = field(offset_of!(Record, FileAttributes))?;
        let len = field(offset_of!(Record, FileNameLength))? as usize;
        let end = NAME.checked_add(len)?;
        if len == 0
            || !len.is_multiple_of(2)
            || (next != 0 && (next < end || !next.is_multiple_of(4)))
        {
            return None;
        }
        let wide: Vec<_> = bytes
            .get(NAME..end)?
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| u16::from_le_bytes(pair))
            .collect();
        let relative_path = PathBuf::from(OsString::from_wide(&wide));
        if wide.contains(&0)
            || !relative_path
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
        {
            return None;
        }
        changes.push(DirectoryChange {
            relative_path,
            action,
            is_directory: attributes & FILE_ATTRIBUTE_DIRECTORY != 0,
        });
        if next == 0 {
            return Some(changes);
        }
        bytes = bytes.get(next..)?;
    }
}

/// The worker owns the directory and the pinned read until its completion is dequeued.
#[derive(Debug)]
pub struct DirectoryWatch {
    key: usize,
    closed: Arc<AtomicBool>,
}

impl Drop for DirectoryWatch {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
        if let Ok(reactor) = get_reactor() {
            let _ = reactor.enqueue(ReactorCmd::CancelDirectory(self.key), false);
        }
    }
}

/// Arms a recursive read before returning. The callback runs on the shared worker and must
/// avoid blocking I/O. An unavailable API, filesystem or first read is a synchronous error.
pub fn register_directory_watch(
    root: &Path,
    callback: impl Fn(DirectoryEvent) + Send + 'static,
) -> io::Result<DirectoryWatch> {
    let (handle, reader) = open_directory(root)?;
    let reactor = get_reactor()?;
    let key = alloc_key(TAG_DIRECTORY)?;
    let slot = DirectorySlot {
        handle: bind_overlapped(reactor, handle, key)?,
        reader,
        read: PinnedOverlappedRead::new(),
        callback: Box::new(callback),
        closed: Arc::default(),
    };
    let watch = DirectoryWatch {
        key,
        closed: Arc::clone(&slot.closed),
    };
    let (ready, receiver) = mpsc::channel();
    reactor.enqueue(ReactorCmd::RegisterDirectory { key, slot, ready }, true)?;
    // A stalled worker must not leave the caller waiting indefinitely. On failure the
    // registration drops, so even a late initial read is cancelled and drained.
    receiver
        .recv_timeout(Duration::from_secs(2))
        .map_err(|error| match error {
            mpsc::RecvTimeoutError::Disconnected => io::ErrorKind::Interrupted,
            mpsc::RecvTimeoutError::Timeout => io::ErrorKind::TimedOut,
        })??;
    Ok(watch)
}

pub(super) struct DirectorySlot {
    handle: OwnedHandle,
    reader: ReadChanges,
    read: PinnedOverlappedRead,
    callback: Box<dyn Fn(DirectoryEvent) + Send>,
    closed: Arc<AtomicBool>,
}

impl DirectorySlot {
    fn issue_read(&mut self) -> Result<(), u32> {
        let (overlapped, buffer, capacity) = self.read.begin_read();
        // SAFETY: The IOCP-bound directory and DWORD-aligned pinned storage are live until
        // the matching completion. A null completion routine selects IOCP delivery.
        let ok = unsafe {
            (self.reader)(
                self.handle.as_raw(),
                buffer.cast(),
                capacity,
                TRUE,
                FILTER,
                ptr::null_mut(),
                overlapped,
                None,
                ReadDirectoryNotifyExtendedInformation,
            )
        };
        if ok == 0 {
            let code = last_error_code();
            if code != ERROR_IO_PENDING {
                self.read.complete(overlapped);
                return Err(code);
            }
        }
        Ok(())
    }

    pub(super) fn cancel_io(&self) {
        if self.read.in_flight() {
            // SAFETY: Cancellation targets this exact request. The worker retains its storage
            // even if the operation completed and a packet was already queued.
            unsafe { CancelIoEx(self.handle.as_raw(), self.read.overlapped_ptr()) };
        }
    }

    fn emit(&self, event: DirectoryEvent) {
        if !self.closed.load(Ordering::Acquire) {
            (self.callback)(event);
        }
    }

    pub(super) fn interrupt(
        self,
        key: usize,
        draining: &mut HashMap<usize, PinnedOverlappedRead>,
    ) -> impl FnOnce() + use<> {
        self.cancel_io();
        if self.read.in_flight() {
            draining.insert(key, self.read);
        }
        move || {
            if !self.closed.load(Ordering::Acquire) {
                (self.callback)(DirectoryEvent::Interrupted);
            }
        }
    }

    fn delete_pending(&self) -> bool {
        let mut info = FILE_STANDARD_INFO::default();
        // SAFETY: The output type and its size match FileStandardInfo on the live directory.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                self.handle.as_raw(),
                FileStandardInfo,
                (&raw mut info).cast(),
                size_of::<FILE_STANDARD_INFO>() as u32,
            )
        };
        ok != 0 && info.DeletePending
    }

    // Deletion can fail either the outstanding read or the next read after a
    // queued child change. Access denial alone does not prove root removal.
    fn terminal_event(&self, code: u32) -> DirectoryEvent {
        if code == ERROR_ACCESS_DENIED && self.delete_pending() {
            DirectoryEvent::RootRemoved
        } else {
            DirectoryEvent::Interrupted
        }
    }

    fn event(&self, error: Option<u32>, bytes: u32) -> DirectoryEvent {
        match error {
            Some(ERROR_NOTIFY_ENUM_DIR) => DirectoryEvent::Rescan,
            Some(code) => self.terminal_event(code),
            None if bytes == 0 => DirectoryEvent::Rescan,
            None if bytes > PIPE_BUFFER_BYTES => DirectoryEvent::Interrupted,
            None => {
                // SAFETY: complete() matched this request, and bytes is within the buffer.
                let packet = unsafe { self.read.slice(bytes as usize) };
                decode(packet).map_or(DirectoryEvent::Rescan, DirectoryEvent::Changes)
            }
        }
    }
}

pub(super) fn arm(
    slots: &mut HashMap<usize, DirectorySlot>,
    key: usize,
    slot: DirectorySlot,
    ready: mpsc::Sender<io::Result<()>>,
) {
    if slot.closed.load(Ordering::Acquire) {
        return;
    }
    let slot = slots.entry(key).or_insert(slot);
    let result = slot.issue_read().map_err(win32_error);
    if result.is_err() {
        slots.remove(&key);
    }
    let _ = ready.send(result);
}

pub(super) fn complete(
    slots: &mut HashMap<usize, DirectorySlot>,
    key: usize,
    overlapped: *mut OVERLAPPED,
    error: Option<u32>,
    bytes: u32,
) {
    let Some(slot) = slots.get_mut(&key) else {
        return;
    };
    if !slot.read.complete(overlapped) {
        return;
    }
    if slot.closed.load(Ordering::Acquire) {
        slots.remove(&key);
        return;
    }
    let mut event = slot.event(error, bytes);
    if matches!(event, DirectoryEvent::Changes(_) | DirectoryEvent::Rescan) {
        let Err(code) = slot.issue_read() else {
            // Re-arm before the callback. A panic still leaves the read in the worker's map.
            slot.emit(event);
            return;
        };
        event = slot.terminal_event(code);
    }
    if let Some(slot) = slots.remove(&key) {
        slot.emit(event);
    }
}

#[cfg(test)]
#[path = "iocp_directory_tests.rs"]
mod tests;
