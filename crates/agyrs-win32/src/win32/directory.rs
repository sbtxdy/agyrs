//! Synchronous directory batches. One non-inheritable handle per visited directory.

use std::ffi::OsString;
use std::fs::{File, Metadata};
use std::io;
use std::mem::offset_of;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path};
use std::ptr;
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_ID_BOTH_DIR_INFORMATION as Info, FileIdBothDirectoryInformation, NtQueryDirectoryFile,
};
use windows_sys::Win32::Foundation::{STATUS_NO_MORE_FILES, STATUS_SUCCESS};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_LIST_DIRECTORY,
    FILE_READ_ATTRIBUTES, SYNCHRONIZE,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

const BUFFER: usize = 64 * 1024;
const NAME: usize = offset_of!(Info, FileName);
const UNIX_EPOCH_TICKS: i64 = 116_444_736_000_000_000;

#[derive(Debug)]
pub struct DirectoryEntry {
    pub name: OsString,
    pub is_directory: bool,
    pub hidden: bool,
    pub reparse_point: bool,
    pub length: u64,
    pub modified_ns: i128,
}

fn malformed() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid native directory entry")
}

fn visit_batch(
    mut bytes: &[u8],
    visit: &mut impl FnMut(DirectoryEntry) -> io::Result<bool>,
) -> io::Result<bool> {
    loop {
        if bytes.len() < NAME {
            return Err(malformed());
        }
        let word = |offset| {
            u32::from_le_bytes(
                bytes[offset..offset + 4]
                    .try_into()
                    .expect("fixed u32 field"),
            )
        };
        let wide = |offset| {
            i64::from_le_bytes(
                bytes[offset..offset + 8]
                    .try_into()
                    .expect("fixed i64 field"),
            )
        };
        let next = word(offset_of!(Info, NextEntryOffset)) as usize;
        let size = word(offset_of!(Info, FileNameLength)) as usize;
        let end = NAME.checked_add(size).ok_or_else(malformed)?;
        if size == 0
            || !size.is_multiple_of(2)
            || end > bytes.len()
            || (next != 0 && (next < end || next >= bytes.len() || !next.is_multiple_of(8)))
        {
            return Err(malformed());
        }
        let units: Vec<_> = bytes[NAME..end]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        if units.iter().any(|c| matches!(*c, 0 | 47 | 58 | 92)) {
            return Err(malformed());
        }
        let name = OsString::from_wide(&units);
        if name != "." && name != ".." {
            if !matches!(
                Path::new(&name).components().next(),
                Some(Component::Normal(_))
            ) {
                return Err(malformed());
            }
            let flags = word(offset_of!(Info, FileAttributes));
            let modified = wide(offset_of!(Info, LastWriteTime));
            let modified_ns = i128::from(modified.saturating_sub(UNIX_EPOCH_TICKS).max(0)) * 100;
            let length = wide(offset_of!(Info, EndOfFile))
                .try_into()
                .map_err(|_| malformed())?;
            let entry = DirectoryEntry {
                name,
                is_directory: flags & FILE_ATTRIBUTE_DIRECTORY != 0,
                hidden: flags & FILE_ATTRIBUTE_HIDDEN != 0,
                reparse_point: flags & FILE_ATTRIBUTE_REPARSE_POINT != 0,
                length,
                modified_ns,
            };
            if !visit(entry)? {
                return Ok(false);
            }
        }
        if next == 0 {
            return Ok(true);
        }
        bytes = &bytes[next..];
    }
}

/// Visit a 64 KiB batch at a time until exhaustion or the callback returns false.
/// Returning the directory handle's own metadata avoids stale parent timestamps.
/// Any error invalidates the entire partial scan, including earlier callbacks.
pub fn visit_directory(
    path: &Path,
    mut visit: impl FnMut(DirectoryEntry) -> io::Result<bool>,
) -> io::Result<Metadata> {
    let file = File::options()
        .access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | SYNCHRONIZE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::ErrorKind::Unsupported.into());
    }
    let mut restart = true;
    let mut buffer = vec![0u64; BUFFER / size_of::<u64>()];
    loop {
        let mut iosb = IO_STATUS_BLOCK::default();
        // SAFETY: The handle is synchronous, buffer is aligned with BUFFER writable
        // bytes, and all borrowed arguments outlive the non-overlapped call.
        let status = unsafe {
            NtQueryDirectoryFile(
                file.as_raw_handle(),
                ptr::null_mut(),
                None,
                ptr::null(),
                &mut iosb,
                buffer.as_mut_ptr().cast(),
                BUFFER as u32,
                FileIdBothDirectoryInformation,
                false,
                ptr::null(),
                restart,
            )
        };
        if status == STATUS_NO_MORE_FILES {
            break;
        }
        if status != STATUS_SUCCESS || iosb.Information == 0 || iosb.Information > BUFFER {
            return Err(io::Error::other(format!(
                "directory query status {status:#x}"
            )));
        }
        // SAFETY: The checked byte count stays within the initialized u64 array. The
        // borrowed slice is consumed before the next request reuses that array.
        let bytes =
            unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), iosb.Information) };
        if !visit_batch(bytes, &mut visit)? {
            break;
        }
        restart = false;
    }
    Ok(metadata)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn native_batches_preserve_unicode_metadata_and_support_early_stop() {
        let dir = std::env::temp_dir().join(format!("agyrs-enum-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        for i in 0..525 {
            fs::write(dir.join(format!("sample-中文-{i}.rs")), [1; 7]).unwrap();
        }
        let mut names = std::collections::HashSet::new();
        visit_directory(&dir, |entry| {
            assert!(names.insert(entry.name.clone()));
            assert_eq!(entry.length, 7);
            assert!(!entry.is_directory && !entry.reparse_point);
            assert!(entry.name.to_string_lossy().starts_with("sample-中文-"));
            Ok(true)
        })
        .unwrap();
        assert_eq!(names.len(), 525);
        let mut seen = 0;
        visit_directory(&dir, |_| {
            seen += 1;
            Ok(false)
        })
        .unwrap();
        assert_eq!(seen, 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn truncated_or_overlapping_records_invalidate_a_batch() {
        let mut data = vec![0; NAME + 2];
        data[offset_of!(Info, FileNameLength)] = 2;
        data[NAME] = b'x';
        assert!(visit_batch(&data, &mut |_| Ok(true)).unwrap());
        assert!(visit_batch(&data[..NAME + 1], &mut |_| Ok(true)).is_err());
        data[0] = 8;
        assert!(visit_batch(&data, &mut |_| Ok(true)).is_err());
        data[0] = 0;
        data[NAME] = b'/';
        assert!(visit_batch(&data, &mut |_| Ok(true)).is_err());
    }
}
