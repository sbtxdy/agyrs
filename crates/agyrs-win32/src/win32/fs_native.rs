//! Native Windows filesystem primitives: `FileRenameInfoEx` POSIX atomic replacement
//! and `GetFileInformationByHandle` file identity / hardlink count queries.

use std::io;
use std::mem::{offset_of, size_of};
use std::path::Path;
use std::ptr;

use windows_sys::Win32::Foundation::{
    ERROR_CALL_NOT_IMPLEMENTED, ERROR_INVALID_FUNCTION, ERROR_INVALID_PARAMETER,
    ERROR_NOT_SAME_DEVICE, ERROR_NOT_SUPPORTED,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateFileW, DELETE, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_RENAME_INFO, FILE_RENAME_INFO_0, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, FileRenameInfoEx, GetFileInformationByHandle,
    GetFullPathNameW, MOVEFILE_REPLACE_EXISTING, MoveFileExW, OPEN_EXISTING, SYNCHRONIZE,
    SetFileInformationByHandle,
};

// From WinBase.h (`FILE_RENAME_INFO::Flags` for `FileRenameInfoEx`).
const FILE_RENAME_FLAG_REPLACE_IF_EXISTS: u32 = 0x0000_0001;
const FILE_RENAME_FLAG_POSIX_SEMANTICS: u32 = 0x0000_0002;

use super::handle::{
    OwnedHandle, ensure_os_str_no_interior_nul, last_error_code, last_os_error,
    os_str_to_wide_null, win32_error,
};

/// Stable volume-scoped identity and link count for an on-disk Windows file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WinFileIdentity {
    pub volume_serial: u32,
    pub file_index: u64,
    pub n_links: u32,
}

fn maybe_add_verbatim_prefix(wide_with_nul: Vec<u16>) -> Vec<u16> {
    const LONG_PATH_THRESHOLD: usize = 248;
    let units = wide_with_nul.len().saturating_sub(1);
    if units < LONG_PATH_THRESHOLD {
        return wide_with_nul;
    }
    let has_verbatim_or_device = wide_with_nul.starts_with(&[
        u16::from(b'\\'),
        u16::from(b'\\'),
        u16::from(b'?'),
        u16::from(b'\\'),
    ]) || wide_with_nul.starts_with(&[
        u16::from(b'\\'),
        u16::from(b'\\'),
        u16::from(b'.'),
        u16::from(b'\\'),
    ]);
    if has_verbatim_or_device {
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

fn to_win32_path_wide_null(path: &Path) -> io::Result<Vec<u16>> {
    ensure_os_str_no_interior_nul(path.as_os_str(), "path")?;
    let mut wide = os_str_to_wide_null(path.as_os_str());
    for unit in &mut wide {
        if *unit == u16::from(b'/') {
            *unit = u16::from(b'\\');
        }
    }
    Ok(maybe_add_verbatim_prefix(wide))
}

fn to_full_path_wide_null(path: &Path) -> io::Result<Vec<u16>> {
    let raw = to_win32_path_wide_null(path)?;
    // SAFETY: Querying required length with null buffer and 0 length is standard Win32 usage.
    let needed = unsafe { GetFullPathNameW(raw.as_ptr(), 0, ptr::null_mut(), ptr::null_mut()) };
    if needed == 0 {
        return Ok(raw);
    }
    let mut buf = vec![0u16; needed as usize];
    // SAFETY: `buf` has capacity for `needed` UTF-16 code units including the trailing NUL.
    let written =
        unsafe { GetFullPathNameW(raw.as_ptr(), needed, buf.as_mut_ptr(), ptr::null_mut()) };
    if written == 0 || written >= needed {
        return Ok(raw);
    }
    buf.truncate(written as usize + 1);
    buf[written as usize] = 0;
    Ok(maybe_add_verbatim_prefix(buf))
}

fn should_fallback_to_move_file_ex(err_code: u32) -> bool {
    matches!(
        err_code,
        ERROR_INVALID_FUNCTION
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
    if dst.as_os_str().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "destination path must not be empty",
        ));
    }
    let src_wide = to_win32_path_wide_null(src)?;
    let dst_wide_null = to_full_path_wide_null(dst)?;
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

    // SAFETY: `buf` is 8-byte aligned (satisfying `FILE_RENAME_INFO`) and sized for the header
    // plus the complete NUL-terminated UTF-16 destination path.
    unsafe {
        let info_ptr = buf.as_mut_ptr().cast::<FILE_RENAME_INFO>();
        ptr::write(
            info_ptr,
            FILE_RENAME_INFO {
                Anonymous: FILE_RENAME_INFO_0 {
                    Flags: FILE_RENAME_FLAG_REPLACE_IF_EXISTS | FILE_RENAME_FLAG_POSIX_SEMANTICS,
                },
                RootDirectory: ptr::null_mut(),
                FileNameLength: file_name_bytes,
                FileName: [0],
            },
        );
        let name_dst = buf
            .as_mut_ptr()
            .cast::<u8>()
            .add(header_bytes)
            .cast::<u16>();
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

    if should_fallback_to_move_file_ex(rename_err) {
        // SAFETY: Both `src_wide` and `dst_wide_null` are NUL-terminated UTF-16 paths and the
        // `DELETE` handle on `src` was closed above.
        let ok = unsafe {
            MoveFileExW(
                src_wide.as_ptr(),
                dst_wide_null.as_ptr(),
                MOVEFILE_REPLACE_EXISTING,
            )
        };
        if ok != 0 {
            return Ok(());
        }
        return Err(last_os_error());
    }

    Err(win32_error(rename_err))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, File};
    use std::io::Read;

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
}
