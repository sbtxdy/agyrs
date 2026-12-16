//! Anonymous pipe for child stdin. Stdout and stderr use overlapped IOCP pipes.

use super::super::iocp_pipe::PIPE_BUFFER_BYTES;
use super::{OwnedHandle, SpawnedProcess, last_os_error};
use std::io;
use std::mem::size_of;
use std::os::windows::io::AsRawHandle;
use std::ptr;
use windows_sys::Win32::Foundation::FALSE;
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::System::Pipes::{CreatePipe, PIPE_NOWAIT, SetNamedPipeHandleState};

impl SpawnedProcess {
    /// Use synchronous, nonblocking writes on the parent's anonymous pipe endpoint.
    /// The child's read handle stays blocking. A successful short write reports exactly
    /// how much was accepted, with no outstanding kernel operation to cancel or retry.
    pub fn set_stdin_nonblocking(&self) -> io::Result<()> {
        let pipe = self
            .stdin
            .as_ref()
            .ok_or_else(|| io::Error::other("Expected a child stdin pipe"))?;
        // SAFETY: The parent owns this live CreatePipe write handle. PIPE_NOWAIT is
        // valid for byte pipes, and local handles take no collection parameters.
        let ok = unsafe {
            SetNamedPipeHandleState(pipe.as_raw_handle(), &PIPE_NOWAIT, ptr::null(), ptr::null())
        };
        if ok == 0 {
            return Err(last_os_error());
        }
        Ok(())
    }
}

pub(super) fn create_pipe_pair() -> io::Result<(OwnedHandle, OwnedHandle)> {
    let sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: ptr::null_mut(),
        // Start non-inheritable; only child ends are transiently marked inheritable inside SPAWN_INHERIT_LOCK.
        bInheritHandle: FALSE,
    };
    let mut read_raw = ptr::null_mut();
    let mut write_raw = ptr::null_mut();
    // SAFETY: `read_raw`, `write_raw`, and `sa` are valid pointers for `CreatePipe`.
    let ok = unsafe { CreatePipe(&mut read_raw, &mut write_raw, &sa, PIPE_BUFFER_BYTES) };
    if ok == 0 {
        return Err(last_os_error());
    }
    // SAFETY: `CreatePipe` succeeded and returned two freshly created owned pipe handles.
    let read = unsafe { OwnedHandle::from_raw(read_raw) }
        .ok_or_else(|| io::Error::other("CreatePipe returned invalid read handle"))?;
    // SAFETY: `write_raw` is the matching owned write handle from `CreatePipe`.
    let write = unsafe { OwnedHandle::from_raw(write_raw) }
        .ok_or_else(|| io::Error::other("CreatePipe returned invalid write handle"))?;
    Ok((read, write))
}
