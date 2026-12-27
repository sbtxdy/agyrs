//! Access control for Windows named pipes.

use super::handle::{last_os_error, to_wide_null};
use super::user_sid::current_user_sid;
use std::io;
use std::ptr;
use std::sync::OnceLock;
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};

/// Owns the descriptor until the synchronous create call has copied it.
pub(super) struct PipeSecurity(PSECURITY_DESCRIPTOR);

impl PipeSecurity {
    pub(super) fn current_user() -> io::Result<Self> {
        // Cache only a successful process-token lookup, never a transient failure
        // or a thread's impersonation token. Set the owner explicitly too, since
        // an elevated process can otherwise default to the Administrators group.
        static SDDL: OnceLock<Vec<u16>> = OnceLock::new();
        let sddl = match SDDL.get() {
            Some(policy) => policy,
            None => {
                let sid = current_user_sid()?;
                SDDL.get_or_init(|| to_wide_null(&format!("O:{sid}D:P(A;;GA;;;{sid})")))
            }
        };
        let mut descriptor = ptr::null_mut();
        // SAFETY: The cached policy is NUL-terminated UTF-16 and the output is writable.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(last_os_error());
        }
        Ok(Self(descriptor))
    }

    pub(super) fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0,
            bInheritHandle: 0,
        }
    }
}

impl Drop for PipeSecurity {
    fn drop(&mut self) {
        // SAFETY: The security APIs return a single LocalAlloc descriptor on success.
        unsafe { LocalFree(self.0) };
    }
}

#[cfg(test)]
pub(super) fn assert_user_only(pipe: super::handle::OwnedHandle) {
    use windows_sys::Win32::Foundation::{GetHandleInformation, HANDLE_FLAG_INHERIT};
    use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_KERNEL_OBJECT};
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, DACL_SECURITY_INFORMATION, EqualSid, GetAce,
        GetSecurityDescriptorControl, OWNER_SECURITY_INFORMATION, SE_DACL_PROTECTED,
    };
    use windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS;
    use windows_sys::Win32::System::SystemServices::ACCESS_ALLOWED_ACE_TYPE;

    let mut flags = 0;
    // SAFETY: The pipe handle is live and flags points to writable storage.
    let ok = unsafe { GetHandleInformation(pipe.as_raw(), &mut flags) };
    assert_ne!(ok, 0);
    assert_eq!(flags & HANDLE_FLAG_INHERIT, 0);

    let mut descriptor = ptr::null_mut();
    let mut dacl = ptr::null_mut();
    let mut owner = ptr::null_mut();
    // SAFETY: The pipe is live and all outputs point to writable storage. Query the
    // kernel object directly; SE_FILE_OBJECT can fail on a pipe with ERROR_INVALID_PARAMETER.
    let code = unsafe {
        GetSecurityInfo(
            pipe.as_raw(),
            SE_KERNEL_OBJECT,
            DACL_SECURITY_INFORMATION | OWNER_SECURITY_INFORMATION,
            &mut owner,
            ptr::null_mut(),
            &mut dacl,
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    assert_eq!(code, 0, "read actual pipe DACL");
    let descriptor = PipeSecurity(descriptor);
    assert!(!dacl.is_null(), "a null DACL grants everyone access");
    let mut control = 0;
    let mut revision = 0;
    // SAFETY: The descriptor is live and both outputs point to writable storage.
    let ok = unsafe { GetSecurityDescriptorControl(descriptor.0, &mut control, &mut revision) };
    assert_ne!(ok, 0);
    assert_ne!(control & SE_DACL_PROTECTED, 0);
    // SAFETY: The returned DACL points into the live descriptor.
    let count = unsafe { (*dacl).AceCount };
    assert_eq!(count, 1, "expected only the process user");
    let mut entry = ptr::null_mut();
    // SAFETY: This system DACL has one entry and entry is writable.
    assert_ne!(unsafe { GetAce(dacl, 0, &mut entry) }, 0);
    assert!(!entry.is_null());
    // SAFETY: All Windows access control entries begin with an ACE_HEADER.
    let header = unsafe { *entry.cast::<ACE_HEADER>() };
    assert_eq!(u32::from(header.AceType), ACCESS_ALLOWED_ACE_TYPE);
    assert!(usize::from(header.AceSize) >= size_of::<ACCESS_ALLOWED_ACE>());
    let ace = entry.cast::<ACCESS_ALLOWED_ACE>();
    // SAFETY: The type and size above identify an ACCESS_ALLOWED_ACE.
    assert_eq!(unsafe { (*ace).Mask }, FILE_ALL_ACCESS);
    // SAFETY: SidStart begins the variable-length SID. Keep the original allocation's
    // provenance by deriving its address directly from the OS pointer.
    let sid = unsafe { ptr::addr_of!((*ace).SidStart) };
    let trustee = sid.cast_mut().cast();
    assert!(!owner.is_null());
    // SAFETY: Both SIDs belong to the same live descriptor.
    assert_ne!(unsafe { EqualSid(owner, trustee) }, 0);
    // SAFETY: The trustee SID remains valid for the descriptor's lifetime.
    let actual = unsafe { super::user_sid::sid_string(trustee) }.expect("pipe trustee SID");
    assert_eq!(actual, current_user_sid().expect("process token SID"));
}
