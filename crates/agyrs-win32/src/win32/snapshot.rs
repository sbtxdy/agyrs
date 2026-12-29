//! Private, atomically replaceable, read-only index generations.

use super::fs_native::to_win32_path_wide_null;
use super::handle::{OwnedHandle, os_str_to_wide_null, win32_error};
use super::user_sid::{current_user_sid, sid_string};
use memmap2::Mmap;
use std::fs::{self, File};
use std::io;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::ptr;
use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
    SE_FILE_OBJECT,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, CONTAINER_INHERIT_ACE, DACL_SECURITY_INFORMATION, EqualSid, GetAce,
    GetSecurityDescriptorControl, INHERITED_ACE, OBJECT_INHERIT_ACE, OWNER_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR, SE_DACL_PROTECTED, SECURITY_ATTRIBUTES,
};
use windows_sys::Win32::Storage::FileSystem::{
    CREATE_NEW, CreateDirectoryW, CreateFileW, FILE_ALL_ACCESS, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_DELETE_ON_CLOSE, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, READ_CONTROL,
};
use windows_sys::Win32::System::SystemServices::ACCESS_ALLOWED_ACE_TYPE;

struct Descriptor(PSECURITY_DESCRIPTOR);

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: Both security APIs return a single LocalAlloc descriptor on success.
        unsafe { LocalFree(self.0) };
    }
}

fn denied() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "index storage is not private",
    )
}

fn private_descriptor(sid: &str, directory: bool) -> io::Result<Descriptor> {
    let inherit = if directory { "OICI" } else { "" };
    let policy = format!("O:{sid}D:P(A;{inherit};FA;;;{sid})");
    let sddl = os_str_to_wide_null(policy.as_ref());
    let mut descriptor = ptr::null_mut();
    // SAFETY: The input is NUL-terminated and the descriptor output is writable.
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Descriptor(descriptor))
}

impl Descriptor {
    fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0,
            bInheritHandle: 0,
        }
    }
}

fn create_private_directory(path: &Path, sid: &str) -> io::Result<()> {
    let path = to_win32_path_wide_null(path)?;
    let descriptor = private_descriptor(sid, true)?;
    let attrs = descriptor.attributes();
    // SAFETY: Both the path and the security descriptor live through this synchronous call.
    if unsafe { CreateDirectoryW(path.as_ptr(), &attrs) } == 0 {
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::AlreadyExists {
            return Err(err);
        }
    }
    Ok(())
}

// Inspect the opened object, including existing directories. Never relax an ACL or
// repair an unexpected object in place. Only the owner may read the stored source.
fn check_owner_only(file: &File, sid: &str, directory: bool) -> io::Result<()> {
    let mut owner = ptr::null_mut();
    let mut dacl = ptr::null_mut();
    let mut descriptor = ptr::null_mut();
    // SAFETY: The file is live. Owner and DACL point into the returned descriptor.
    let code = unsafe {
        GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            ptr::null_mut(),
            &mut dacl,
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    if code != 0 {
        return Err(win32_error(code));
    }
    let descriptor = Descriptor(descriptor);
    if owner.is_null() || dacl.is_null() {
        return Err(denied());
    }
    // SAFETY: The system supplied the owner SID inside the live descriptor.
    if unsafe { sid_string(owner)? } != sid {
        return Err(denied());
    }
    let mut control = 0;
    let mut revision = 0;
    // SAFETY: The descriptor returned by GetSecurityInfo remains live.
    if unsafe { GetSecurityDescriptorControl(descriptor.0, &mut control, &mut revision) } == 0
        || (directory && control & SE_DACL_PROTECTED == 0)
    {
        return Err(denied());
    }
    // SAFETY: The non-null DACL belongs to the same live descriptor.
    if unsafe { (*dacl).AceCount } != 1 {
        return Err(denied());
    }
    let mut raw = ptr::null_mut();
    // SAFETY: The system DACL contains one entry, whose address is returned in raw.
    if unsafe { GetAce(dacl, 0, &mut raw) } == 0 || raw.is_null() {
        return Err(denied());
    }
    // SAFETY: All Windows access control entries begin with this header.
    let header = unsafe { &*raw.cast::<windows_sys::Win32::Security::ACE_HEADER>() };
    let expected_flags = if directory {
        OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE
    } else {
        0
    };
    if u32::from(header.AceType) != ACCESS_ALLOWED_ACE_TYPE
        || u32::from(header.AceFlags) & !INHERITED_ACE != expected_flags
        || usize::from(header.AceSize) < size_of::<ACCESS_ALLOWED_ACE>()
    {
        return Err(denied());
    }
    // SAFETY: The type and size above identify a Windows ACCESS_ALLOWED_ACE.
    let ace = unsafe { &*raw.cast::<ACCESS_ALLOWED_ACE>() };
    let trustee = (&raw const ace.SidStart).cast_mut().cast();
    // SAFETY: The owner and trustee SIDs belong to the same live OS descriptor.
    if ace.Mask != FILE_ALL_ACCESS || unsafe { EqualSid(owner, trustee) } == 0 {
        return Err(denied());
    }
    Ok(())
}

/// Keep a local directory name stable while inspecting its children. Refuse reparse points.
pub fn pin_directory(path: &Path) -> io::Result<File> {
    let file = File::options()
        .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(denied());
    }
    Ok(file)
}

/// Keeps both directory names pinned until publication or mapping has completed.
pub struct SnapshotDirectory {
    _parent: File,
    _directory: File,
    sid: String,
}

impl SnapshotDirectory {
    /// Set TokenUser as owner at creation. Elevated tokens can otherwise default
    /// to Administrators even when inheriting the correct directory DACL.
    pub fn create_staged_file(&self, path: &Path) -> io::Result<File> {
        self.create_private_file(path, FILE_FLAG_OPEN_REPARSE_POINT)
    }

    /// Keep copied inputs readable until the last handle closes. Windows also
    /// releases them if the server exits without running Rust destructors.
    pub fn create_scratch_file(&self, path: &Path) -> io::Result<File> {
        self.create_private_file(
            path,
            FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_DELETE_ON_CLOSE,
        )
    }

    fn create_private_file(&self, path: &Path, flags: u32) -> io::Result<File> {
        let path = to_win32_path_wide_null(path)?;
        let descriptor = private_descriptor(&self.sid, false)?;
        let attrs = descriptor.attributes();
        // SAFETY: The path, attributes and descriptor outlive the synchronous call.
        let raw = unsafe {
            CreateFileW(
                path.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ,
                &attrs,
                CREATE_NEW,
                flags,
                ptr::null_mut(),
            )
        };
        // SAFETY: On success CreateFileW transfers a unique, closeable file handle.
        let handle = unsafe { OwnedHandle::from_raw(raw) }.ok_or_else(io::Error::last_os_error)?;
        Ok(handle.into_file())
    }
}

/// Create only the private leaf with a protected DACL. Its parent can also hold
/// the existing host-shared locks. A read attempt never creates directories.
pub fn ensure_snapshot_dir(path: &Path, create: bool) -> io::Result<SnapshotDirectory> {
    let parent = path.parent().ok_or_else(denied)?;
    if create {
        match fs::create_dir(parent) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
    }
    let parent = pin_directory(parent)?;
    let sid = current_user_sid()?;
    if create {
        create_private_directory(path, &sid)?;
    }
    let directory = pin_directory(path)?;
    check_owner_only(&directory, &sid, true)?;
    Ok(SnapshotDirectory {
        _parent: parent,
        _directory: directory,
        sid,
    })
}

/// A demand-paged generation. Readers allow a new file to replace the name,
/// while denying writes to the mapped file until the view is closed.
pub struct ReadOnlySnapshot {
    mapping: Mmap,
    _file: File,
}

impl ReadOnlySnapshot {
    pub fn open(path: &Path, max_bytes: usize) -> io::Result<Self> {
        let _guard = ensure_snapshot_dir(path.parent().ok_or_else(denied)?, false)?;
        let file = File::options()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file()
            || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || meta.len() == 0
            || meta.len() > max_bytes as u64
        {
            return Err(denied());
        }
        check_owner_only(&file, &current_user_sid()?, false)?;
        // SAFETY: The verified private file is published by atomic replacement only.
        // This handle denies write sharing for the entire lifetime of the mapping.
        let mapping = unsafe { Mmap::map(&file)? };
        Ok(Self {
            mapping,
            _file: file,
        })
    }

    pub fn as_bytes(&self) -> &[u8] {
        self.mapping.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win32::replace_file_posix;
    use std::io::Write;

    #[test]
    fn mapped_generation_survives_replacement_and_denies_in_place_writes() {
        let base = std::env::temp_dir().join(format!("agyrs-map-{}", uuid::Uuid::new_v4()));
        let dir = base.join("index-cache");
        assert!(ensure_snapshot_dir(&dir, false).is_err());
        assert!(!base.exists());
        let guard = ensure_snapshot_dir(&dir, true).expect("private directory");
        let path = dir.join("gen.bin");
        let mut staged = guard
            .create_staged_file(&path)
            .expect("create private file");
        check_owner_only(&staged, &current_user_sid().expect("token user"), false)
            .expect("TokenUser owns the new generation");
        staged.write_all(b"first").expect("initial bytes");
        drop(staged);
        assert_eq!(
            guard
                .create_staged_file(&path)
                .expect_err("no overwrite")
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        assert!(ReadOnlySnapshot::open(&path, 4).is_err());
        let old = ReadOnlySnapshot::open(&path, 5).expect("map old");
        assert!(File::options().write(true).open(&path).is_err());
        let next = dir.join("next.bin");
        guard
            .create_staged_file(&next)
            .expect("create replacement")
            .write_all(b"next")
            .expect("replacement bytes");
        replace_file_posix(&next, &path).expect("publish");
        let new = ReadOnlySnapshot::open(&path, 5).expect("map new");
        assert_eq!(old.as_bytes(), b"first");
        assert_eq!(new.as_bytes(), b"next");
        drop((old, new, guard));
        fs::remove_dir_all(base).expect("cleanup");
    }

    #[test]
    fn existing_inherited_directory_is_rejected_without_modification() {
        let base = std::env::temp_dir().join(format!("agyrs-dir-{}", uuid::Uuid::new_v4()));
        let dir = base.join("index-cache");
        fs::create_dir_all(&dir).expect("ordinary inherited directory");
        assert!(ensure_snapshot_dir(&dir, true).is_err());
        assert!(ensure_snapshot_dir(&dir, false).is_err());
        assert_eq!(fs::read_dir(&dir).expect("read directory").count(), 0);
        fs::remove_dir_all(base).expect("cleanup");
    }
}
