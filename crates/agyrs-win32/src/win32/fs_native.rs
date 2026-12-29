//! Native Windows filesystem primitives: `FileRenameInfoEx` POSIX atomic replacement
//! and `GetFileInformationByHandle` file identity / hardlink count queries.

use std::ffi::OsString;
use std::io;
use std::mem::{offset_of, size_of};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, PathBuf};
use std::ptr;

use windows_sys::Win32::Foundation::{
    ERROR_CALL_NOT_IMPLEMENTED, ERROR_INVALID_FLAGS, ERROR_INVALID_FUNCTION,
    ERROR_INVALID_PARAMETER, ERROR_NOT_SAME_DEVICE, ERROR_NOT_SUPPORTED, GENERIC_WRITE,
};
use windows_sys::Win32::Globalization::{LCMAP_UPPERCASE, LCMapStringEx, LOCALE_NAME_INVARIANT};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateFileW, DELETE, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO, FILE_BASIC_INFO, FILE_DISPOSITION_INFO,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_RENAME_INFO, FILE_RENAME_INFO_0,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FileAttributeTagInfo, FileBasicInfo,
    FileDispositionInfo, FileRenameInfoEx, GetFileInformationByHandle,
    GetFileInformationByHandleEx, GetFullPathNameW, GetLongPathNameW, MOVEFILE_REPLACE_EXISTING,
    MoveFileExW, OPEN_EXISTING, SYNCHRONIZE, SetFileInformationByHandle,
};

// From WinBase.h (`FILE_RENAME_INFO::Flags` for `FileRenameInfoEx`).
const FILE_RENAME_FLAG_REPLACE_IF_EXISTS: u32 = 0x0000_0001;
const FILE_RENAME_FLAG_POSIX_SEMANTICS: u32 = 0x0000_0002;

use super::handle::{
    OwnedHandle, ensure_os_str_no_interior_nul, last_error_code, last_os_error,
    os_str_to_wide_null, win32_error,
};

/// Invariant Windows casing for temporary name indexes, including historical paths
/// that no longer exist. A matching key alone does not establish file identity.
pub fn windows_case_key(name: &str) -> String {
    if name.is_ascii() {
        return name.to_ascii_uppercase();
    }
    let input: Vec<u16> = name.encode_utf16().collect();
    let Ok(len) = i32::try_from(input.len()) else {
        return name.to_ascii_uppercase();
    };
    let mut output = vec![0u16; input.len()];
    // SAFETY: The input and output are distinct live buffers of len UTF-16 units.
    // A positive input length excludes a terminator. Optional parameters are unused.
    let written = unsafe {
        LCMapStringEx(
            LOCALE_NAME_INVARIANT,
            LCMAP_UPPERCASE,
            input.as_ptr(),
            len,
            output.as_mut_ptr(),
            len,
            ptr::null(),
            ptr::null(),
            0,
        )
    };
    if written != len {
        return name.to_ascii_uppercase();
    }
    // NTFS uppercases individual UTF-16 units. LCMapStringEx can also fold a
    // surrogate pair as one character, merging distinct names such as 𐐀 and 𐐨.
    for (unit, mapped) in input.into_iter().zip(&mut output) {
        if (0xd800..=0xdfff).contains(&unit) {
            *mapped = unit;
        }
    }
    String::from_utf16(&output).unwrap_or_else(|_| name.to_ascii_uppercase())
}

/// Stable volume-scoped identity and link count for an on-disk Windows file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WinFileIdentity {
    pub volume_serial: u32,
    pub file_index: u64,
    pub n_links: u32,
}

/// Hold deletion rights until publication succeeds so a failed write can be
/// cleaned up by handle even if the parent directory has been renamed.
pub fn create_new_for_publish(path: &Path) -> io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .access_mode(GENERIC_WRITE | DELETE)
        .share_mode(FILE_SHARE_READ)
        .open(path)
}

/// Mark the opened directory entry for removal on close. The caller must have
/// opened the file with DELETE access, as in `create_new_for_publish`.
pub fn mark_file_for_deletion(file: &std::fs::File) -> io::Result<()> {
    let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: The borrowed handle stays live and the buffer matches FileDispositionInfo.
    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfo,
            (&raw const disposition).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Pin the default stream of a single-link disk file, excluding writes and
/// deletion for the lifetime of the handle. The caller pins ancestor directories.
pub fn pin_plain_file(path: &Path) -> io::Result<std::fs::File> {
    let file = std::fs::File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    check_plain_file(&file)?;
    Ok(file)
}

/// Require one regular, unencrypted file with only its default data stream.
/// Callers open the file with FILE_FLAG_OPEN_REPARSE_POINT to reject links.
pub fn check_plain_file(file: &std::fs::File) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_ENCRYPTED, FILE_TYPE_DISK, FileStreamInfo, GetFileType,
    };

    let handle = file.as_raw_handle();
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: file owns this live handle for the duration of the query.
    if unsafe { GetFileType(handle) } != FILE_TYPE_DISK {
        return Err(io::Error::other("Expected a regular disk file"));
    }
    // SAFETY: the handle is live and info is a writable buffer of the required type.
    if unsafe { GetFileInformationByHandle(handle, &mut info) } == 0 {
        return Err(last_os_error());
    }
    if info.nNumberOfLinks != 1
        || info.dwFileAttributes
            & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_ENCRYPTED)
            != 0
    {
        return Err(io::Error::other(
            "Expected an unencrypted regular file without hard links or reparse points",
        ));
    }

    // FILE_STREAM_INFO with room for just the unnamed stream. Any extra
    // stream or inability to enumerate streams makes a byte-only copy unsafe.
    #[derive(Default)]
    #[repr(C)]
    struct SingleStream {
        next: u32,
        name_bytes: u32,
        size: i64,
        allocation: i64,
        name: [u16; 7],
    }
    let mut stream = SingleStream::default();
    // SAFETY: the live handle is borrowed, and this aligned, writable buffer
    // has the FILE_STREAM_INFO layout and the exact advertised byte count.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileStreamInfo,
            (&raw mut stream).cast(),
            size_of::<SingleStream>() as u32,
        )
    };
    if ok == 0
        || stream.next != 0
        || stream.name_bytes != std::mem::size_of_val(&stream.name) as u32
        || !stream.name.into_iter().eq("::$DATA".encode_utf16())
    {
        return Err(io::Error::other(
            "File has alternate data streams or its streams could not be checked",
        ));
    }
    Ok(())
}

/// Bind cached bytes to the open file's volume, identity and metadata change time.
pub fn file_change_stamp(file: &std::fs::File) -> Option<[u64; 3]> {
    let handle = file.as_raw_handle();
    let mut basic = FILE_BASIC_INFO::default();
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the borrowed File owns the handle and the buffer matches FileBasicInfo.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileBasicInfo,
            (&raw mut basic).cast(),
            size_of::<FILE_BASIC_INFO>() as u32,
        )
    };
    if ok == 0 || basic.ChangeTime <= 0 {
        return None;
    }
    // SAFETY: the same borrowed file remains live and info is writable.
    if unsafe { GetFileInformationByHandle(handle, &mut info) } == 0 {
        return None;
    }
    let id = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    (id != 0).then_some([
        u64::from(info.dwVolumeSerialNumber),
        id,
        basic.ChangeTime as u64,
    ])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileSnapshot {
    pub len: u64,
    /// Last-write time in 100 ns units since 1601-01-01 UTC.
    pub modified_100ns: u64,
    pub is_file: bool,
    pub change_stamp: Option<[u64; 3]>,
}

/// Read file metadata and its change stamp from the same open file handle.
pub fn file_snapshot(file: &std::fs::File) -> Option<FileSnapshot> {
    let handle = file.as_raw_handle();
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the borrowed file remains live and info is writable.
    if unsafe { GetFileInformationByHandle(handle, &mut info) } == 0 {
        return None;
    }
    let attributes = info.dwFileAttributes;
    let is_reparse = attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0;
    let reparse_tag = if is_reparse {
        let mut tag = FILE_ATTRIBUTE_TAG_INFO::default();
        // SAFETY: the borrowed file remains live and tag matches FileAttributeTagInfo.
        if unsafe {
            GetFileInformationByHandleEx(
                handle,
                FileAttributeTagInfo,
                (&raw mut tag).cast(),
                size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
            )
        } == 0
        {
            return None;
        }
        if tag.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            tag.ReparseTag
        } else {
            0
        }
    } else {
        0
    };
    let is_symlink = is_reparse && reparse_tag & 0x2000_0000 != 0;
    let file_index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);

    let mut basic = FILE_BASIC_INFO::default();
    // SAFETY: the borrowed file remains live and basic matches FileBasicInfo.
    let has_basic_info = unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileBasicInfo,
            (&raw mut basic).cast(),
            size_of::<FILE_BASIC_INFO>() as u32,
        )
    } != 0;
    let change_stamp = (has_basic_info && basic.ChangeTime > 0 && file_index != 0).then_some([
        u64::from(info.dwVolumeSerialNumber),
        file_index,
        basic.ChangeTime as u64,
    ]);
    let modified_100ns = (u64::from(info.ftLastWriteTime.dwHighDateTime) << 32)
        | u64::from(info.ftLastWriteTime.dwLowDateTime);

    Some(FileSnapshot {
        len: (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow),
        modified_100ns,
        is_file: !is_symlink && attributes & FILE_ATTRIBUTE_DIRECTORY == 0,
        change_stamp,
    })
}

const LONG_PATH_THRESHOLD: usize = 248;

fn is_verbatim_or_device_wide(wide: &[u16]) -> bool {
    wide.starts_with(&[
        u16::from(b'\\'),
        u16::from(b'\\'),
        u16::from(b'?'),
        u16::from(b'\\'),
    ]) || wide.starts_with(&[
        u16::from(b'\\'),
        u16::from(b'\\'),
        u16::from(b'.'),
        u16::from(b'\\'),
    ])
}

fn has_dot_components(path: &Path) -> bool {
    path.components()
        .any(|c| matches!(c, Component::CurDir | Component::ParentDir))
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut prefix: Option<OsString> = None;
    let mut has_root = false;
    let mut parts: Vec<OsString> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => prefix = Some(p.as_os_str().to_os_string()),
            Component::RootDir => has_root = true,
            Component::CurDir => {}
            Component::ParentDir => {
                if let Some(last) = parts.last()
                    && last != ".."
                {
                    parts.pop();
                } else if !has_root {
                    parts.push(OsString::from(".."));
                }
            }
            Component::Normal(seg) => parts.push(seg.to_os_string()),
        }
    }
    let mut out = match (prefix, has_root) {
        (Some(mut p), true) => {
            p.push(r"\");
            PathBuf::from(p)
        }
        (Some(p), false) => PathBuf::from(p),
        (None, true) => PathBuf::from(r"\"),
        (None, false) => PathBuf::new(),
    };
    for seg in parts {
        out.push(seg);
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

fn maybe_add_verbatim_prefix(wide_with_nul: Vec<u16>) -> Vec<u16> {
    let units = wide_with_nul.len().saturating_sub(1);
    if units < LONG_PATH_THRESHOLD || is_verbatim_or_device_wide(&wide_with_nul) {
        return wide_with_nul;
    }
    let is_unc = wide_with_nul.starts_with(&[u16::from(b'\\'), u16::from(b'\\')]);
    if is_unc {
        let mut out = Vec::with_capacity(wide_with_nul.len() + 6);
        out.extend(r"\\?\UNC\".encode_utf16());
        out.extend_from_slice(&wide_with_nul[2..]);
        out
    } else if units >= 3
        && wide_with_nul[1] == u16::from(b':')
        && wide_with_nul[2] == u16::from(b'\\')
        && wide_with_nul
            .first()
            .is_some_and(|&c| u8::try_from(c).is_ok_and(|b| b.is_ascii_alphabetic()))
    {
        let mut out = Vec::with_capacity(wide_with_nul.len() + 4);
        out.extend(r"\\?\".encode_utf16());
        out.extend_from_slice(&wide_with_nul);
        out
    } else {
        wide_with_nul
    }
}

fn to_raw_wide_null(path: &Path) -> io::Result<Vec<u16>> {
    ensure_os_str_no_interior_nul(path.as_os_str(), "path")?;
    let mut wide = os_str_to_wide_null(path.as_os_str());
    if !is_verbatim_or_device_wide(&wide) {
        for unit in &mut wide {
            if *unit == u16::from(b'/') {
                *unit = u16::from(b'\\');
            }
        }
    }
    Ok(wide)
}

pub(super) fn to_win32_path_wide_null(path: &Path) -> io::Result<Vec<u16>> {
    let wide = to_raw_wide_null(path)?;
    if is_verbatim_or_device_wide(&wide) {
        return Ok(wide);
    }
    if wide.len().saturating_sub(1) >= LONG_PATH_THRESHOLD && has_dot_components(path) {
        return to_full_path_wide_null(path);
    }
    Ok(maybe_add_verbatim_prefix(wide))
}

/// Expand short components using their directory entry names, preserving junctions.
pub fn long_path_name(path: &Path) -> io::Result<PathBuf> {
    let wide = to_win32_path_wide_null(path)?;
    // SAFETY: The input is NUL-terminated. A zero-sized output queries the required size.
    let needed = unsafe { GetLongPathNameW(wide.as_ptr(), ptr::null_mut(), 0) };
    if needed == 0 {
        return Err(last_os_error());
    }
    let mut buf = vec![0u16; needed as usize];
    // SAFETY: The buffer holds the requested number of UTF-16 units including the NUL.
    let written = unsafe { GetLongPathNameW(wide.as_ptr(), buf.as_mut_ptr(), needed) };
    if written == 0 {
        return Err(last_os_error());
    }
    if written >= needed {
        return Err(io::Error::other(
            "GetLongPathNameW buffer size changed concurrently",
        ));
    }
    Ok(PathBuf::from(OsString::from_wide(&buf[..written as usize])))
}

fn fallback_full_path_wide_null(path: &Path, api_err: io::Error) -> io::Result<Vec<u16>> {
    let candidate = if path.is_absolute() {
        normalize_lexical(path)
    } else {
        let cwd = std::env::current_dir().map_err(|_| api_err)?;
        let folded = normalize_lexical(&cwd.join(path));
        if !folded.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "failed to resolve full Windows path for '{}'",
                    path.display()
                ),
            ));
        }
        folded
    };
    let wide = to_raw_wide_null(&candidate)?;
    Ok(maybe_add_verbatim_prefix(wide))
}

fn to_full_path_wide_null(path: &Path) -> io::Result<Vec<u16>> {
    if path.as_os_str().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path must not be empty",
        ));
    }
    let raw = to_raw_wide_null(path)?;
    if is_verbatim_or_device_wide(&raw) {
        return Ok(raw);
    }
    // Expand non-verbatim paths (including `.` / `..` segments) BEFORE applying `\\?\`,
    // because `GetFullPathNameW` and NTFS do not fold `.` / `..` once `\\?\` is prepended.
    // SAFETY: Querying required length with null buffer and 0 length is standard Win32 usage.
    let needed = unsafe { GetFullPathNameW(raw.as_ptr(), 0, ptr::null_mut(), ptr::null_mut()) };
    if needed == 0 {
        return fallback_full_path_wide_null(path, last_os_error());
    }
    let mut buf = vec![0u16; needed as usize];
    // SAFETY: `buf` has capacity for `needed` UTF-16 code units including the trailing NUL.
    let written =
        unsafe { GetFullPathNameW(raw.as_ptr(), needed, buf.as_mut_ptr(), ptr::null_mut()) };
    if written == 0 || written >= needed {
        let err = if written == 0 {
            last_os_error()
        } else {
            io::Error::other("GetFullPathNameW buffer size changed concurrently")
        };
        return fallback_full_path_wide_null(path, err);
    }
    buf.truncate(written as usize + 1);
    buf[written as usize] = 0;
    Ok(maybe_add_verbatim_prefix(buf))
}

fn should_fallback_to_move_file_ex(err_code: u32) -> bool {
    matches!(
        err_code,
        ERROR_INVALID_FUNCTION
            | ERROR_INVALID_FLAGS
            | ERROR_NOT_SAME_DEVICE
            | ERROR_NOT_SUPPORTED
            | ERROR_INVALID_PARAMETER
            | ERROR_CALL_NOT_IMPLEMENTED
    )
}

/// Queries the volume serial number, 64-bit NTFS/ReFS file index, and hardlink count
/// via `GetFileInformationByHandle` without requiring read/write data access.
pub fn file_identity_and_links(path: &Path, follow_symlinks: bool) -> io::Result<WinFileIdentity> {
    let wide = to_win32_path_wide_null(path)?;
    let flags = if follow_symlinks {
        FILE_FLAG_BACKUP_SEMANTICS
    } else {
        FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT
    };
    // SAFETY: `wide` is NUL-terminated; opening with `dwDesiredAccess = 0` queries metadata only.
    let raw = unsafe {
        CreateFileW(
            wide.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null(),
            OPEN_EXISTING,
            flags,
            ptr::null_mut(),
        )
    };
    // SAFETY: Ownership transfers exclusively to `OwnedHandle`.
    let handle = unsafe { OwnedHandle::from_raw(raw) }.ok_or_else(last_os_error)?;

    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `handle` is a valid file handle and `info` is writable for its full struct size.
    let ok = unsafe { GetFileInformationByHandle(handle.as_raw(), &mut info) };
    if ok == 0 {
        return Err(last_os_error());
    }
    Ok(WinFileIdentity {
        volume_serial: info.dwVolumeSerialNumber,
        file_index: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
        n_links: info.nNumberOfLinks,
    })
}

/// Atomically replaces `dst` with `src` using `SetFileInformationByHandle(FileRenameInfoEx)`
/// with `FILE_RENAME_FLAG_REPLACE_IF_EXISTS | FILE_RENAME_FLAG_POSIX_SEMANTICS`, allowing
/// replacement even while concurrent readers hold `FILE_SHARE_DELETE` handles to `dst`.
///
/// Automatically falls back to `MoveFileExW(..., MOVEFILE_REPLACE_EXISTING)` on filesystems
/// (such as FAT32, exFAT, or older SMB shares) that do not support `FileRenameInfoEx`.
pub fn replace_file_posix(src: &Path, dst: &Path) -> io::Result<()> {
    rename_file_posix(src, dst, true)
}

/// With replacement disabled the OS checks destination absence as part of the rename.
pub fn rename_file_posix(src: &Path, dst: &Path, replace_existing: bool) -> io::Result<()> {
    rename_file_posix_checked(src, dst, replace_existing, || Ok(()))
}

/// Run the caller's last check only if this filesystem requires MoveFileExW.
/// A destination reader can stay open through FileRenameInfoEx but must close
/// before the legacy replacement, even when it grants FILE_SHARE_DELETE.
pub fn rename_file_posix_checked(
    src: &Path,
    dst: &Path,
    replace_existing: bool,
    before_move: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    if dst.as_os_str().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "destination path must not be empty",
        ));
    }
    let names = RenamePaths::new(src, dst)?;
    let src_wide = &names.src;
    let dst_wide_null = &names.dst;
    let dst_units_no_nul = dst_wide_null.len().saturating_sub(1);
    if dst_units_no_nul == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "destination path must not be empty",
        ));
    }
    let file_name_bytes = dst_units_no_nul
        .checked_mul(size_of::<u16>())
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "destination path too long"))?;

    let header_bytes = offset_of!(FILE_RENAME_INFO, FileName);
    let total_bytes = header_bytes
        .checked_add(dst_wide_null.len().saturating_mul(size_of::<u16>()))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "rename buffer overflow"))?;
    let total_bytes_u32 = u32::try_from(total_bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "rename buffer too large"))?;
    let words = total_bytes.div_ceil(size_of::<u64>()).max(1);
    let mut buf = vec![0u64; words];

    let info_ptr = buf.as_mut_ptr().cast::<FILE_RENAME_INFO>();
    // SAFETY: `buf` is 8-byte aligned (satisfying `FILE_RENAME_INFO`) and sized for the header
    // plus the complete NUL-terminated UTF-16 destination path.
    unsafe {
        ptr::write(
            info_ptr,
            FILE_RENAME_INFO {
                Anonymous: FILE_RENAME_INFO_0 {
                    Flags: if replace_existing {
                        FILE_RENAME_FLAG_REPLACE_IF_EXISTS | FILE_RENAME_FLAG_POSIX_SEMANTICS
                    } else {
                        0
                    },
                },
                RootDirectory: ptr::null_mut(),
                FileNameLength: file_name_bytes,
                FileName: [0],
            },
        );
    }
    // SAFETY: `header_bytes` lies within `buf`'s allocated byte length (`total_bytes`).
    let name_dst = unsafe { buf.as_mut_ptr().cast::<u8>().add(header_bytes) }.cast::<u16>();
    // SAFETY: `name_dst` is 2-byte aligned, non-overlapping with `dst_wide_null`, and has space for `dst_wide_null.len()` UTF-16 units.
    unsafe {
        ptr::copy_nonoverlapping(dst_wide_null.as_ptr(), name_dst, dst_wide_null.len());
    }

    let rename_err = {
        // SAFETY: `src_wide` is NUL-terminated; `FILE_FLAG_OPEN_REPARSE_POINT` ensures renaming a
        // symlink moves the link entry itself rather than its target.
        let raw = unsafe {
            CreateFileW(
                src_wide.as_ptr(),
                DELETE | SYNCHRONIZE,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                ptr::null_mut(),
            )
        };
        // SAFETY: Ownership transfers exclusively to `OwnedHandle`.
        let handle = unsafe { OwnedHandle::from_raw(raw) }.ok_or_else(last_os_error)?;

        // SAFETY: `handle` has `DELETE` access and `buf` holds a valid `FILE_RENAME_INFO` of `total_bytes_u32`.
        let ok = unsafe {
            SetFileInformationByHandle(
                handle.as_raw(),
                FileRenameInfoEx,
                buf.as_ptr().cast(),
                total_bytes_u32,
            )
        };
        if ok != 0 {
            return Ok(());
        }
        last_error_code()
    };

    names.fallback(rename_err, replace_existing, before_move)
}

// Both APIs use exactly the same prepared paths, even if the process cwd changes.
struct RenamePaths {
    src: Vec<u16>,
    dst: Vec<u16>,
}

impl RenamePaths {
    fn new(src: &Path, dst: &Path) -> io::Result<Self> {
        Ok(Self {
            src: to_win32_path_wide_null(src)?,
            dst: to_full_path_wide_null(dst)?,
        })
    }

    fn fallback(
        &self,
        rename_err: u32,
        replace_existing: bool,
        before_move: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        if !should_fallback_to_move_file_ex(rename_err) {
            return Err(win32_error(rename_err));
        }
        before_move()?;
        // SAFETY: RenamePaths retains both NUL-terminated UTF-16 paths. The
        // primary attempt released its DELETE handle before this call.
        let ok = unsafe {
            MoveFileExW(
                self.src.as_ptr(),
                self.dst.as_ptr(),
                if replace_existing {
                    MOVEFILE_REPLACE_EXISTING
                } else {
                    0
                },
            )
        };
        if ok == 0 {
            return Err(last_os_error());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, File};
    use std::io::Read;

    #[test]
    fn unsupported_rename_flags_fall_back_but_sharing_errors_reach_the_retry_loop() {
        use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION};
        assert!(should_fallback_to_move_file_ex(ERROR_INVALID_FLAGS));
        assert!(!should_fallback_to_move_file_ex(ERROR_SHARING_VIOLATION));
        assert!(!should_fallback_to_move_file_ex(ERROR_ACCESS_DENIED));
    }

    #[test]
    fn legacy_replacement_honors_the_final_check_and_releases_the_destination() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = std::env::temp_dir().join(format!("agyrs-legacy-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let src = dir.join("staged");
        let dst = dir.join("target");
        fs::write(&src, b"ours").unwrap();
        fs::write(&dst, b"seed").unwrap();
        let mut pin = Some(
            File::options()
                .read(true)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&dst)
                .unwrap(),
        );

        // Force only the reported error, then use the real legacy Windows API.
        let names = RenamePaths::new(&src, &dst).unwrap();
        let refused = names
            .fallback(ERROR_INVALID_PARAMETER, true, || {
                Err(io::Error::other("drift"))
            })
            .expect_err("failed recheck must prevent the legacy call");
        assert_eq!(refused.to_string(), "drift");
        assert_eq!(fs::read(&src).unwrap(), b"ours");
        assert_eq!(fs::read(&dst).unwrap(), b"seed");

        names
            .fallback(ERROR_INVALID_PARAMETER, true, || {
                drop(pin.take().expect("still pinned at legacy handoff"));
                Ok(())
            })
            .expect("release before MoveFileExW");
        assert!(pin.is_none() && !src.exists());
        assert_eq!(fs::read(&dst).unwrap(), b"ours");
        fs::remove_file(dst).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn rename_to_vacant_slot_preserves_a_new_occupant() {
        let dir =
            std::env::temp_dir().join(format!("agyrs-rename-vacant-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let src = dir.join("staged");
        let dst = dir.join("published");
        fs::write(&src, b"ours").unwrap();
        fs::write(&dst, b"peer").unwrap();
        let err = rename_file_posix(&src, &dst, false).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&dst).unwrap(), b"peer");
        assert_eq!(fs::read(&src).unwrap(), b"ours");
        fs::remove_file(&dst).unwrap();
        rename_file_posix(&src, &dst, false).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"ours");
        fs::remove_file(dst).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn replace_file_posix_replaces_target_while_reader_holds_open_handle() {
        let dir =
            std::env::temp_dir().join(format!("agyrs-fs-native-posix-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("create temp dir");
        let src = dir.join("staged.tmp");
        let dst = dir.join("target.txt");
        fs::write(&dst, b"old-content").expect("write old target");
        fs::write(&src, b"new-content").expect("write staged src");

        // Rust's `File::open` on Windows opens with `FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE`.
        let mut reader = File::open(&dst).expect("open concurrent reader");
        replace_file_posix(&src, &dst)
            .expect("POSIX atomic replace should succeed under open reader");

        assert!(!src.exists(), "staged source should be moved away");
        assert_eq!(fs::read(&dst).expect("read new dst"), b"new-content");

        let mut old_buf = Vec::new();
        reader
            .read_to_end(&mut old_buf)
            .expect("existing open handle should still read original inode");
        assert_eq!(old_buf, b"old-content");
        drop(reader);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_identity_and_links_detects_hardlinks_and_same_file() {
        let dir = std::env::temp_dir().join(format!("agyrs-fs-native-id-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("create temp dir");
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        let c = dir.join("c.txt");
        fs::write(&a, b"alpha").expect("write a");
        fs::write(&c, b"gamma").expect("write c");

        let id_a1 = file_identity_and_links(&a, true).expect("query a");
        assert_eq!(id_a1.n_links, 1);

        fs::hard_link(&a, &b).expect("create hard link");
        let id_a2 = file_identity_and_links(&a, true).expect("query a after link");
        let id_b = file_identity_and_links(&b, true).expect("query b");
        let id_c = file_identity_and_links(&c, true).expect("query c");

        assert_eq!(id_a2.volume_serial, id_b.volume_serial);
        assert_eq!(id_a2.file_index, id_b.file_index);
        assert_eq!(id_a2.n_links, 2);
        assert_eq!(id_b.n_links, 2);
        assert_ne!(id_a2.file_index, id_c.file_index);
        assert_eq!(id_c.n_links, 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn replace_file_posix_moves_new_dest_and_respects_readonly_target() {
        let dir = std::env::temp_dir().join(format!("agyrs-fs-native-ro-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("create temp dir");
        let src = dir.join("staged.tmp");
        let fresh_dst = dir.join("created.txt");
        fs::write(&src, b"fresh").expect("write src");
        replace_file_posix(&src, &fresh_dst).expect("move into non-existent destination");
        assert_eq!(fs::read(&fresh_dst).expect("read created"), b"fresh");

        let mut perms = fs::metadata(&fresh_dst).expect("meta").permissions();
        perms.set_readonly(true);
        fs::set_permissions(&fresh_dst, perms).expect("set readonly");

        let src2 = dir.join("staged2.tmp");
        fs::write(&src2, b"overwrite").expect("write src2");
        let err = replace_file_posix(&src2, &fresh_dst)
            .expect_err("must not overwrite read-only destination");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

        let mut rw = fs::metadata(&fresh_dst).expect("meta").permissions();
        #[expect(
            clippy::permissions_set_readonly_false,
            reason = "Windows test cleanup restoring writable attribute before deleting temp dir"
        )]
        rw.set_readonly(false);
        let _ = fs::set_permissions(&fresh_dst, rw);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn to_full_path_wide_null_normalizes_dotdot_in_long_paths_and_relative_fallback() {
        use super::super::handle::from_wide_slice;

        let seg = "a".repeat(48);
        let long_with_dotdot = PathBuf::from(format!(
            r"C:\{seg}\{seg}\{seg}\{seg}\{seg}\discard/..\.\target.txt"
        ));
        assert!(long_with_dotdot.as_os_str().len() > LONG_PATH_THRESHOLD);

        for wide in [
            to_full_path_wide_null(&long_with_dotdot).expect("full path with .."),
            to_win32_path_wide_null(&long_with_dotdot).expect("win32 path with .."),
        ] {
            let decoded = from_wide_slice(&wide);
            assert!(
                decoded.starts_with(r"\\?\C:\"),
                "expected verbatim prefix after folding: {decoded}"
            );
            assert!(
                !decoded.contains(r"\..\")
                    && !decoded.contains(r"\.\")
                    && !decoded.contains("discard"),
                "dot/dotdot segments must be folded before adding \\\\?\\: {decoded}"
            );
            assert!(
                decoded.ends_with(r"\target.txt"),
                "expected normalized target suffix: {decoded}"
            );
        }

        // A long input that folds below LONG_PATH_THRESHOLD must not get an unnecessary `\\?\`.
        let folds_short = PathBuf::from(format!(
            r"C:\{seg}\{seg}\{seg}\{seg}\{seg}\..\..\..\..\..\short.txt"
        ));
        let short_decoded =
            from_wide_slice(&to_full_path_wide_null(&folds_short).expect("folded short path"));
        assert_eq!(short_decoded, r"C:\short.txt");

        // Fallback resolves relative paths against current_dir and folds `..` (never raw relative).
        let rel_wide = fallback_full_path_wide_null(
            Path::new(r"sub\..\leaf.txt"),
            io::Error::other("simulated GetFullPathNameW failure"),
        )
        .expect("relative fallback should resolve against current_dir");
        let rel_decoded = from_wide_slice(&rel_wide);
        assert!(
            Path::new(&rel_decoded).is_absolute(),
            "fallback must return an absolute path: {rel_decoded}"
        );
        assert!(
            !rel_decoded.contains("..") && !rel_decoded.contains(r"\sub\"),
            "fallback must fold dotdot components: {rel_decoded}"
        );
        assert!(rel_decoded.ends_with(r"\leaf.txt"), "{rel_decoded}");

        // Drive-relative path on another drive cannot be resolved without GetFullPathNameW -> Err.
        let cwd = std::env::current_dir().expect("current_dir");
        let other_drive = if cwd
            .to_string_lossy()
            .as_bytes()
            .first()
            .is_some_and(|b| b.eq_ignore_ascii_case(&b'Z'))
        {
            "Y:rel.txt"
        } else {
            "Z:rel.txt"
        };
        assert!(
            fallback_full_path_wide_null(
                Path::new(other_drive),
                io::Error::other("simulated GetFullPathNameW failure"),
            )
            .is_err(),
            "unresolvable drive-relative path must return Err rather than bare relative path"
        );
    }
}
