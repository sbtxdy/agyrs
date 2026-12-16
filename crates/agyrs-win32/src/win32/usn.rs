//! Bounded, read-only NTFS journal hints. No path, name or journal record escapes
//! the reader. A missing or discontinuous interval is always a cache miss.

use super::handle::{ensure_os_str_no_interior_nul, from_wide_slice, os_str_to_wide_null};
use std::collections::HashSet;
use std::fs::File;
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::ptr;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    GetDriveTypeW, GetVolumeInformationW, GetVolumePathNameW,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{
    FSCTL_QUERY_USN_JOURNAL, FSCTL_READ_UNPRIVILEGED_USN_JOURNAL, READ_USN_JOURNAL_DATA_V1,
    USN_JOURNAL_DATA_V0,
};
use windows_sys::Win32::System::WindowsProgramming::DRIVE_FIXED;

const MAX_PAGES: usize = 64;
const PAGE: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JournalCursor {
    pub volume: u32,
    pub journal: u64,
    pub next: i64,
}

pub struct NtfsJournal {
    file: File,
    cursor: JournalCursor,
    earliest: i64,
}

fn volume(root: &Path) -> io::Result<(File, u32)> {
    ensure_os_str_no_interior_nul(root.as_os_str(), "workspace")?;
    let path = os_str_to_wide_null(root.as_os_str());
    let mut mount = vec![0; 32_768];
    // SAFETY: NUL-terminated input and a writable path buffer of the supplied length.
    if unsafe { GetVolumePathNameW(path.as_ptr(), mount.as_mut_ptr(), mount.len() as u32) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: GetVolumePathNameW returned a NUL-terminated volume mount path.
    if unsafe { GetDriveTypeW(mount.as_ptr()) } != DRIVE_FIXED {
        return Err(io::ErrorKind::Unsupported.into());
    }
    let mut fs = [0; 32];
    let mut serial = 0;
    // SAFETY: All requested outputs are valid, optional outputs are null.
    let ok = unsafe {
        GetVolumeInformationW(
            mount.as_ptr(),
            ptr::null_mut(),
            0,
            &mut serial,
            ptr::null_mut(),
            ptr::null_mut(),
            fs.as_mut_ptr(),
            fs.len() as u32,
        )
    };
    if ok == 0 || !from_wide_slice(&fs).eq_ignore_ascii_case("NTFS") {
        return Err(io::ErrorKind::Unsupported.into());
    }
    // NTFS accepts unprivileged journal requests on the volume's root directory.
    // Opening a raw device with zero access can instead return ERROR_INVALID_FUNCTION.
    let file = File::options()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .open(from_wide_slice(&mount))?;
    Ok((file, serial))
}

fn query(file: &File) -> io::Result<USN_JOURNAL_DATA_V0> {
    let mut data = USN_JOURNAL_DATA_V0::default();
    let mut used = 0;
    // SAFETY: Synchronous handle and a writable, correctly sized V0 output structure.
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_QUERY_USN_JOURNAL,
            ptr::null(),
            0,
            (&raw mut data).cast(),
            size_of::<USN_JOURNAL_DATA_V0>() as u32,
            &mut used,
            ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    if used as usize != size_of::<USN_JOURNAL_DATA_V0>()
        || data.NextUsn < data.FirstUsn.max(data.LowestValidUsn)
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(data)
}

impl NtfsJournal {
    pub fn open(root: &Path) -> io::Result<Self> {
        let (file, volume) = volume(root)?;
        let data = query(&file)?;
        Ok(Self {
            file,
            cursor: JournalCursor {
                volume,
                journal: data.UsnJournalID,
                next: data.NextUsn,
            },
            earliest: data.FirstUsn.max(data.LowestValidUsn),
        })
    }

    pub fn cursor(&self) -> JournalCursor {
        self.cursor
    }

    /// Only negative cache evidence. Files without a journal hit still require a live probe.
    pub fn changes_since(&self, old: JournalCursor) -> Option<HashSet<u64>> {
        if old.volume != self.cursor.volume
            || old.journal != self.cursor.journal
            || old.next < self.earliest
            || old.next > self.cursor.next
        {
            return None;
        }
        let mut start = old.next;
        let mut ids = HashSet::new();
        if start == self.cursor.next {
            return Some(ids);
        }
        let mut bytes = vec![0u8; PAGE];
        for _ in 0..MAX_PAGES {
            let request = READ_USN_JOURNAL_DATA_V1 {
                StartUsn: start,
                ReasonMask: u32::MAX,
                ReturnOnlyOnClose: 0,
                Timeout: 0,
                BytesToWaitFor: 0,
                UsnJournalID: old.journal,
                MinMajorVersion: 2,
                MaxMajorVersion: 2,
            };
            let mut used = 0;
            // SAFETY: The input structure and output buffer live through this synchronous call.
            let ok = unsafe {
                DeviceIoControl(
                    self.file.as_raw_handle(),
                    FSCTL_READ_UNPRIVILEGED_USN_JOURNAL,
                    (&raw const request).cast(),
                    size_of::<READ_USN_JOURNAL_DATA_V1>() as u32,
                    bytes.as_mut_ptr().cast(),
                    PAGE as u32,
                    &mut used,
                    ptr::null_mut(),
                )
            };
            if ok == 0 {
                return None;
            }
            start = page(
                bytes.get(..used as usize)?,
                start,
                self.cursor.next,
                &mut ids,
            )?;
            if start >= self.cursor.next {
                let latest = query(&self.file).ok()?;
                return (latest.UsnJournalID == old.journal
                    && latest.NextUsn >= self.cursor.next
                    && latest.FirstUsn.max(latest.LowestValidUsn) <= old.next)
                    .then_some(ids);
            }
        }
        None
    }
}

fn page(data: &[u8], start: i64, stop: i64, ids: &mut HashSet<u64>) -> Option<i64> {
    let next = i64::from_le_bytes(data.get(..8)?.try_into().ok()?);
    if next <= start {
        return None;
    }
    let mut rest = &data[8..];
    let mut lower = start;
    while !rest.is_empty() {
        let len = u32::from_le_bytes(rest.get(..4)?.try_into().ok()?) as usize;
        let record = rest.get(..len)?;
        // V2 has a fixed 60-byte prefix. The kernel aligns each record to 8 bytes.
        if len < 60 || !len.is_multiple_of(8) || record[4..8] != [2, 0, 0, 0] {
            return None;
        }
        let usn = i64::from_le_bytes(record[24..32].try_into().ok()?);
        if usn < lower || usn >= next {
            return None;
        }
        lower = usn.checked_add(1)?;
        if usn < stop {
            ids.insert(u64::from_le_bytes(record[8..16].try_into().ok()?));
        }
        rest = &rest[len..];
    }
    Some(next)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires a local NTFS volume with a readable USN journal"]
    fn live_journal_reports_the_changed_file_identity() {
        let dir = std::env::temp_dir();
        let before = NtfsJournal::open(&dir)
            .expect("query the local journal")
            .cursor();
        let file = dir.join(format!("agyrs-journal-{}.tmp", uuid::Uuid::new_v4()));
        std::fs::write(&file, "probe").expect("write probe");
        let identity = crate::win32::file_identity_and_links(&file, false);
        std::fs::remove_file(&file).expect("clean up probe");
        let journal = NtfsJournal::open(&dir).expect("query after probe");
        let ids = journal
            .changes_since(before)
            .expect("read unprivileged journal interval");
        assert!(ids.contains(&identity.expect("probe identity").file_index));
        let stale = JournalCursor {
            journal: before.journal.wrapping_add(1),
            ..before
        };
        assert!(journal.changes_since(stale).is_none());
    }

    #[test]
    fn bounded_page_rejects_nonprogress_truncation_and_unknown_versions() {
        let mut data = 220i64.to_le_bytes().to_vec();
        for (id, usn) in [(12u64, 10i64), (13, 110)] {
            let mut row = [0u8; 64];
            row[0] = 64;
            row[4] = 2;
            row[8..16].copy_from_slice(&id.to_le_bytes());
            row[24..32].copy_from_slice(&usn.to_le_bytes());
            data.extend_from_slice(&row);
        }
        let mut ids = HashSet::new();
        assert_eq!(page(&data, 10, 110, &mut ids), Some(220));
        assert_eq!(ids, HashSet::from([12]));
        assert_eq!(page(&data, 220, 400, &mut ids), None);
        assert_eq!(page(&data[..90], 10, 110, &mut ids), None);
        assert_eq!(page(&data, 11, 110, &mut ids), None);
        data[12] = 3;
        assert_eq!(page(&data, 10, 110, &mut ids), None);
    }
}
