//! File identity and a change clock independent of restorable modification times.
use super::FileFingerprint;
use std::fs::File;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const WINDOWS_EPOCH_100NS: i128 = 116_444_736_000_000_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FileChangeStamp(pub(super) [u64; 3]);

impl FileChangeStamp {
    pub const fn has_probe() -> bool {
        true
    }

    /// Equal-length writes in one Windows clock tick can share both timestamps.
    /// Use the edit CAS margin on both clocks, since mtime can be restored.
    /// Pass the start of the read when deciding whether to cache a new snapshot.
    pub fn is_stable_at(self, fingerprint: FileFingerprint, at: SystemTime) -> bool {
        const WINDOW: Duration = Duration::from_secs(2);
        let change_ns = (i128::from(self.0[2]) - WINDOWS_EPOCH_100NS) * 100;
        if change_ns <= 0 || fingerprint.mtime_ns <= 0 {
            return false;
        }
        let newest = change_ns.max(fingerprint.mtime_ns);
        at.duration_since(UNIX_EPOCH)
            .is_ok_and(|t| t.as_nanos() as i128 - newest >= WINDOW.as_nanos() as i128)
    }

    /// Capture the change clock on the same handle used to read a snapshot.
    /// A default stamp carries no evidence and requires a byte comparison.
    pub fn capture(file: &File) -> Self {
        agyrs_win32::win32::file_change_stamp(file)
            .filter(|s| s[2] != 0)
            .map(Self)
            .unwrap_or_default()
    }

    /// Probes a regular file (never following symlinks/junctions) and returns its
    /// `(FileFingerprint, FileChangeStamp)` from a single handle when a native probe is active.
    pub fn probe_regular_file(path: &Path) -> Option<(FileFingerprint, Self)> {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_READ_ATTRIBUTES: u32 = 0x80;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        let file = File::options()
            .access_mode(FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
            .ok()?;
        let snapshot = agyrs_win32::win32::file_snapshot(&file)?;
        if !snapshot.is_file {
            return None;
        }
        let unix_100ns = i128::from(snapshot.modified_100ns) - WINDOWS_EPOCH_100NS;
        let mtime_ns = if unix_100ns > 0 { unix_100ns * 100 } else { 0 };
        let fingerprint = FileFingerprint {
            len: snapshot.len,
            mtime_ns,
        };
        let stamp = snapshot
            .change_stamp
            .filter(|s| s[2] != 0)
            .map(Self)
            .unwrap_or_default();
        Some((fingerprint, stamp))
    }

    pub fn for_path(path: &Path, expected: FileFingerprint) -> Option<Self> {
        let file = {
            use std::os::windows::fs::OpenOptionsExt;
            File::options()
                .access_mode(0x80 /* FILE_READ_ATTRIBUTES */)
                .open(path)
                .ok()?
        };
        let meta = file.metadata().ok()?;
        if !meta.is_file() || FileFingerprint::from_metadata(&meta) != expected {
            return None;
        }
        let stamp = Self::capture(&file);
        (stamp.0[2] != 0).then_some(stamp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn metadata_reuse_requires_both_clocks_to_be_stable() {
        let at = UNIX_EPOCH + Duration::from_secs(10);
        let stamp = |ms: u64| FileChangeStamp([1, 2, WINDOWS_EPOCH_100NS as u64 + ms * 10_000]);
        let file = |ms| FileFingerprint {
            len: 11,
            mtime_ns: Duration::from_millis(ms).as_nanos() as i128,
        };
        assert!(stamp(8_000).is_stable_at(file(8_000), at));
        assert!(!FileChangeStamp::default().is_stable_at(file(1), at));
        assert!(!stamp(1).is_stable_at(file(0), at));
        assert!(!stamp(9_990).is_stable_at(file(1), at));
        assert!(!stamp(1).is_stable_at(file(9_990), at));
        assert!(!stamp(10_000).is_stable_at(file(10_000), at));
        assert!(!stamp(1).is_stable_at(file(10_001), at));
    }

    #[test]
    fn metadata_identity_matches_a_full_live_stamp_probe() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock after Unix epoch")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "agyrs-change-stamp-{}-{unique}.tmp",
            std::process::id()
        ));
        let mut output = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .expect("create fixture");
        output.write_all(b"stamp fixture").expect("write fixture");
        drop(output);

        let file = File::open(&path).expect("open fixture");
        let metadata = file.metadata().expect("read metadata");
        let expected = FileFingerprint::from_metadata(&metadata);
        let full = agyrs_win32::win32::file_change_stamp(&file).expect("full stamp");
        let (fingerprint, stamp) = FileChangeStamp::probe_regular_file(&path).expect("live probe");
        assert_eq!(fingerprint, expected);
        assert_eq!(stamp.0, full);

        drop(file);
        std::fs::remove_file(path).expect("remove fixture");
    }
}
