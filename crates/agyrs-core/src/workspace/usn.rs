//! Optional per-host NTFS journal cursor. The journal only vetoes reuse, never
//! proves content current. Losing, replaying or racing a cursor is conservative.

use crate::env_flags::env_var_is_truthy;
use crate::paths::{is_safe_private_storage_dir, resolve_plugin_data_dir, short_path_hash};
use agyrs_win32::win32::{JournalCursor, NtfsJournal, replace_file_posix};
use std::collections::HashSet;
use std::collections::hash_map::RandomState;
use std::fs::{self, File};
use std::hash::BuildHasher;
use std::io::{Read, Write};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const REPARSE_POINT: u32 = 0x0400;

fn read_cursor(path: &Path) -> Option<JournalCursor> {
    let mut file = File::options()
        .read(true)
        .custom_flags(OPEN_REPARSE_POINT)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.file_attributes() & REPARSE_POINT != 0 || meta.len() != 20 {
        return None;
    }
    let mut bytes = [0; 20];
    file.read_exact(&mut bytes).ok()?;
    Some(JournalCursor {
        volume: u32::from_le_bytes(bytes[..4].try_into().ok()?),
        journal: u64::from_le_bytes(bytes[4..12].try_into().ok()?),
        next: i64::from_le_bytes(bytes[12..].try_into().ok()?),
    })
}

fn write_cursor(path: &Path, cursor: JournalCursor) -> std::io::Result<()> {
    // Separate concurrent writers and tolerate abandoned files after PID reuse.
    let pid = std::process::id();
    let salt = RandomState::new().hash_one((pid, std::time::SystemTime::now()));
    let tmp = path.with_extension(format!("{pid}-{salt:016x}.tmp"));
    let mut file = File::options().write(true).create_new(true).open(&tmp)?;
    let result = (|| {
        file.write_all(&cursor.volume.to_le_bytes())?;
        file.write_all(&cursor.journal.to_le_bytes())?;
        file.write_all(&cursor.next.to_le_bytes())?;
        file.flush()?;
        drop(file);
        replace_file_posix(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

pub(super) fn changed_file_ids(root: &Path, advance_cursor: bool) -> Option<HashSet<u64>> {
    if !env_var_is_truthy("AGYRS_INDEX_USN") {
        return None;
    }
    let journal = NtfsJournal::open(root).ok()?;
    let cursor = journal.cursor();
    let dir = resolve_plugin_data_dir()?.join("index-usn");
    if !is_safe_private_storage_dir(&dir, root) {
        return None;
    }
    if advance_cursor {
        fs::create_dir_all(&dir).ok()?;
    }
    let meta = fs::symlink_metadata(&dir).ok()?;
    if !meta.is_dir()
        || meta.file_attributes() & REPARSE_POINT != 0
        || !is_safe_private_storage_dir(&dir, root)
    {
        return None;
    }
    let file = dir.join(format!(
        "{}-{:08x}.cursor",
        short_path_hash(root),
        cursor.volume
    ));
    read_interval(&file, cursor, advance_cursor, |old| {
        journal.changes_since(old)
    })
}

fn read_interval(
    file: &Path,
    cursor: JournalCursor,
    advance_cursor: bool,
    changes_since: impl FnOnce(JournalCursor) -> Option<HashSet<u64>>,
) -> Option<HashSet<u64>> {
    let previous = read_cursor(file);
    let changes = previous.and_then(changes_since);
    if advance_cursor && previous != Some(cursor) {
        // A lost interval can establish a fresh starting point. If publishing
        // fails, retain any known changes and replay the interval next time.
        let _ = write_cursor(file, cursor);
    }
    changes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> std::path::PathBuf {
        let base = std::env::temp_dir().join(format!(
            "agyrs-cursor-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        fs::create_dir_all(&base).unwrap();
        base
    }

    #[test]
    fn concurrent_cursor_writers_do_not_share_or_reuse_stale_staging_files() {
        let base = fixture();
        let path = base.join("fixture.cursor");
        let stale = path.with_extension(format!("{}.tmp", std::process::id()));
        fs::write(&stale, "leftover").unwrap();
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for next in 0..8 {
                let (path, barrier) = (&path, &barrier);
                scope.spawn(move || {
                    let cursor = JournalCursor {
                        volume: 1,
                        journal: 2,
                        next,
                    };
                    barrier.wait();
                    write_cursor(path, cursor).unwrap();
                });
            }
        });
        let cursor = read_cursor(&path).expect("complete cursor");
        assert_eq!((cursor.volume, cursor.journal), (1, 2));
        assert!((0..8).contains(&cursor.next));
        assert_eq!(fs::read(&stale).unwrap(), b"leftover");
        assert_eq!(fs::read_dir(&base).unwrap().count(), 2);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn scoped_reads_do_not_create_or_consume_the_full_journal_interval() {
        let base = fixture();
        let file = base.join("fixture.cursor");
        let start = JournalCursor {
            volume: 1,
            journal: 2,
            next: 3,
        };
        let end = JournalCursor { next: 9, ..start };
        assert!(read_interval(&file, start, false, |_| unreachable!()).is_none());
        assert!(!file.exists());
        assert!(read_interval(&file, start, true, |_| unreachable!()).is_none());
        let since = |previous| {
            assert_eq!(previous, start);
            Some(HashSet::from([42]))
        };
        for advance in [false, true] {
            assert_eq!(
                read_interval(&file, end, advance, since),
                Some(HashSet::from([42]))
            );
            assert_eq!(read_cursor(&file), Some(if advance { end } else { start }));
        }
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn cursor_contains_only_volume_journal_and_position_and_rejects_bad_sizes() {
        let base = fixture();
        let path = base.join("fixture.cursor");
        assert_eq!(read_cursor(&path), None);
        let first = JournalCursor {
            volume: 0x0102_0304,
            journal: 5,
            next: 190,
        };
        write_cursor(&path, first).unwrap();
        assert_eq!(read_cursor(&path), Some(first));
        let next = JournalCursor {
            next: 1000,
            ..first
        };
        write_cursor(&path, next).unwrap();
        assert_eq!(read_cursor(&path), Some(next));
        assert_eq!(fs::metadata(&path).unwrap().len(), 20);
        fs::write(&path, [0; 21]).unwrap();
        assert_eq!(read_cursor(&path), None);
        fs::remove_dir_all(&base).unwrap();
    }
}
