//! File identity and a change clock independent of restorable modification times.
use super::FileFingerprint;
use std::fs::File;
use std::path::Path;

#[cfg(windows)]
type ChangeProbe = fn(&File) -> Option<[u64; 3]>;
#[cfg(windows)]
static PROBE: std::sync::OnceLock<ChangeProbe> = std::sync::OnceLock::new();

/// The Windows host supplies the native handle query before starting any workers.
#[cfg(windows)]
pub fn register_file_change_probe(probe: ChangeProbe) {
    let _ = PROBE.set(probe);
}

// The core test executable has no Windows host. Fixtures that need a reusable
// identity supply this probe. The ZIP workflow exercises the native change clock.
#[cfg(all(test, windows))]
pub(super) fn register_fixture_probe() {
    register_file_change_probe(|file| {
        use std::os::windows::fs::MetadataExt;
        Some([1, 1, file.metadata().ok()?.creation_time()])
    });
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FileChangeStamp(pub(super) [u64; 3]);

impl FileChangeStamp {
    pub(super) fn capture(_file: &File) -> Self {
        #[cfg(windows)]
        {
            PROBE
                .get()
                .and_then(|probe| probe(_file))
                .map(Self)
                .unwrap_or_default()
        }
        #[cfg(not(windows))]
        Self::default()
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
