//! File identity and a change clock independent of restorable modification times.
use super::FileFingerprint;
use std::fs::File;
use std::path::Path;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FileChangeStamp(pub(super) [u64; 3]);

impl FileChangeStamp {
    pub const fn has_probe() -> bool {
        cfg!(windows)
    }

    /// Capture the change clock on the same handle used to read a snapshot.
    /// A default stamp carries no evidence and requires a byte comparison.
    pub fn capture(_file: &File) -> Self {
        #[cfg(windows)]
        {
            agyrs_win32::win32::file_change_stamp(_file)
                .filter(|s| s[2] != 0)
                .map(Self)
                .unwrap_or_default()
        }
        #[cfg(not(windows))]
        Self::default()
    }

    /// Probes a regular file (never following symlinks/junctions) and returns its
    /// `(FileFingerprint, FileChangeStamp)` from a single handle when a native probe is active.
    pub fn probe_regular_file(path: &Path) -> Option<(FileFingerprint, Self)> {
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_READ_ATTRIBUTES: u32 = 0x80;
            const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
            let file = File::options()
                .access_mode(FILE_READ_ATTRIBUTES)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
                .open(path)
                .ok()?;
            let meta = file.metadata().ok()?;
            if meta.file_type().is_symlink() || !meta.is_file() {
                return None;
            }
            let fp = FileFingerprint::from_metadata(&meta);
            Some((fp, Self::capture(&file)))
        }
        #[cfg(not(windows))]
        {
            let meta = std::fs::symlink_metadata(path).ok()?;
            meta.is_file()
                .then(|| (FileFingerprint::from_metadata(&meta), Self::default()))
        }
    }

    pub fn for_path(path: &Path, expected: FileFingerprint) -> Option<Self> {
        #[cfg(windows)]
        let file = {
            use std::os::windows::fs::OpenOptionsExt;
            File::options()
                .access_mode(0x80 /* FILE_READ_ATTRIBUTES */)
                .open(path)
                .ok()?
        };
        #[cfg(not(windows))]
        let file = match crate::encoding::open_regular_file_nonblocking(path).ok()? {
            crate::encoding::OpenRegularOutcome::File(file, _) => file,
            crate::encoding::OpenRegularOutcome::NotRegularFile => return None,
        };
        let meta = file.metadata().ok()?;
        if !meta.is_file() || FileFingerprint::from_metadata(&meta) != expected {
            return None;
        }
        let stamp = Self::capture(&file);
        (stamp.0[2] != 0).then_some(stamp)
    }
}
