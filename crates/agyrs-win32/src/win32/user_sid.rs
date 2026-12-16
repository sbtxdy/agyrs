use super::handle::{OwnedHandle, last_os_error};
use std::io;
use std::ptr;
use windows_sys::Win32::Foundation::{HANDLE, LocalFree};
use windows_sys::Win32::Globalization::lstrlenW;
use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows_sys::Win32::Security::{
    GetTokenInformation, SECURITY_MAX_SID_SIZE, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// Process token's user SID in Windows string format, suitable for an explicit ACL.
pub fn current_user_sid() -> io::Result<String> {
    // SAFETY: The current process pseudo-handle is valid for the duration of this call.
    process_sid(unsafe { GetCurrentProcess() })
}

pub(super) fn process_sid(process: HANDLE) -> io::Result<String> {
    let mut raw = ptr::null_mut();
    // SAFETY: The caller holds the process handle and raw receives the new token handle.
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut raw) } == 0 {
        return Err(last_os_error());
    }
    // SAFETY: A successful OpenProcessToken transferred this handle to us.
    let token = unsafe { OwnedHandle::from_raw(raw) }.ok_or_else(last_os_error)?;
    #[repr(C)]
    struct UserInfo {
        user: TOKEN_USER,
        sid: [u8; SECURITY_MAX_SID_SIZE as usize],
    }
    let mut info = UserInfo {
        user: TOKEN_USER::default(),
        sid: [0; SECURITY_MAX_SID_SIZE as usize],
    };
    let mut used = 0;
    // SAFETY: The aligned buffer holds TOKEN_USER and the largest supported inline SID.
    let ok = unsafe {
        GetTokenInformation(
            token.as_raw(),
            TokenUser,
            (&raw mut info).cast(),
            size_of::<UserInfo>() as u32,
            &mut used,
        )
    };
    if ok == 0 {
        return Err(last_os_error());
    }
    // SAFETY: The returned SID points into the still-live info buffer.
    unsafe { sid_string(info.user.User.Sid) }
}

/// The caller must keep the supplied Windows SID valid for the conversion.
pub(super) unsafe fn sid_string(raw: windows_sys::Win32::Security::PSID) -> io::Result<String> {
    let mut sid = ptr::null_mut();
    // SAFETY: The caller supplies a valid SID and sid receives a LocalAlloc string.
    if unsafe { ConvertSidToStringSidW(raw, &mut sid) } == 0 {
        return Err(last_os_error());
    }
    // SAFETY: The conversion returned a NUL-terminated LocalAlloc string.
    let len = unsafe { lstrlenW(sid) } as usize;
    // SAFETY: The first len code units remain allocated until LocalFree below.
    let value = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(sid, len) });
    // SAFETY: This is the unique buffer returned by ConvertSidToStringSidW.
    unsafe { LocalFree(sid.cast()) };
    Ok(value)
}
