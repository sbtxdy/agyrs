//! Byte digests for verify_delta / changes. The caller still walks the current tree
//! and applies HEAD visibility, cancellation and coverage limits on every capture.
use agyrs_core::encoding::{OpenRegularOutcome, open_regular_file_nonblocking};
use agyrs_core::paths::{canonicalize_best_effort, rel_posix_under, to_windows_io_path};
use agyrs_core::rev::sha256_hex;
use agyrs_core::workspace::{FileChangeStamp, FileFingerprint, WorkspaceEngine};
use gix_hash::ObjectId;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

#[derive(Clone)]
pub(super) struct Digest {
    pub(super) len: usize,
    pub(super) sha256: String,
    pub(super) blob: Option<ObjectId>,
}

struct Entry {
    fingerprint: FileFingerprint,
    stamp: FileChangeStamp,
    digest: Digest,
}

#[derive(Default)]
struct Cache(Mutex<HashMap<String, Entry>>);

pub(super) struct Digests<'a> {
    root: &'a Path,
    cache: Option<Arc<Cache>>,
}

impl<'a> Digests<'a> {
    pub(super) fn new(root: &'a Path) -> Self {
        // Reuse the resident repository lifetime. A read-only CLI never starts a watcher.
        let cache = WorkspaceEngine::global()
            .get_tracked_repo(root)
            .map(|repo| repo.dep_graph_extension(Cache::default));
        Self { root, cache }
    }

    pub(super) fn read(
        &mut self,
        path: &Path,
        limit: usize,
        hash: Option<gix_hash::Kind>,
    ) -> Option<(String, Digest)> {
        let relative = rel_posix_under(self.root, path).filter(|_| path.to_str().is_some())?;
        rel_posix_under(self.root, &canonicalize_best_effort(path))?;
        let io_path = to_windows_io_path(path);
        let OpenRegularOutcome::File(mut file, meta) =
            open_regular_file_nonblocking(&io_path).ok()?
        else {
            return None;
        };
        let fingerprint = FileFingerprint::from_metadata(&meta);
        let len = usize::try_from(fingerprint.len)
            .ok()
            .filter(|len| *len <= limit)?;
        // Never trust a watcher generation or a restorable mtime alone. Bind the stamp
        // to the same readable handle used for the cold digest, including BOM / CRLF.
        let stamp = FileChangeStamp::capture(&file);
        let cache = self
            .cache
            .as_ref()
            .filter(|_| stamp != FileChangeStamp::default());
        if let Some(cache) = cache
            && let Some(entry) = cache.0.lock().get(&relative)
            && entry.fingerprint == fingerprint
            && entry.stamp == stamp
            && entry.digest.blob.map(|id| id.kind()) == hash
        {
            return Some((relative, entry.digest.clone()));
        }
        let mut bytes = Vec::with_capacity(len);
        file.by_ref()
            .take(fingerprint.len + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() != len || FileChangeStamp::capture(&file) != stamp {
            return None;
        }
        let blob = match hash {
            Some(kind) => {
                Some(gix_object::compute_hash(kind, gix_object::Kind::Blob, &bytes).ok()?)
            }
            None => None,
        };
        let digest = Digest {
            len,
            sha256: sha256_hex(&bytes),
            blob,
        };
        if let Some(cache) = cache {
            let mut entries = cache.0.lock();
            if entries.len() >= super::MAX_FILES && !entries.contains_key(&relative) {
                entries.clear();
            }
            entries.insert(
                relative.clone(),
                Entry {
                    fingerprint,
                    stamp,
                    digest: digest.clone(),
                },
            );
        }
        Some((relative, digest))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::TempDirGuard;
    use std::fs;

    #[test]
    fn warm_digests_preserve_bytes_recheck_limits_and_detect_restored_mtime() {
        let dir = TempDirGuard::new("verify-digest");
        let root = canonicalize_best_effort(dir.path());
        let path = root.join("a.txt");
        let old = b"\xef\xbb\xbfA\r\n";
        let new = b"\xef\xbb\xbfB\r\n";
        fs::write(&path, old).unwrap();
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        let mut digests = Digests {
            root: &root,
            cache: Some(Arc::new(Cache::default())),
        };
        let hash = Some(gix_hash::Kind::Sha1);
        let (relative, cold) = digests.read(&path, old.len(), hash).unwrap();
        assert_eq!(relative, "a.txt");
        assert_eq!(cold.sha256, sha256_hex(old));
        assert_eq!(
            cold.blob,
            gix_object::compute_hash(gix_hash::Kind::Sha1, gix_object::Kind::Blob, old).ok()
        );
        assert_eq!(
            digests.read(&path, old.len(), hash).unwrap().1.sha256,
            cold.sha256
        );
        assert!(digests.read(&path, old.len() - 1, hash).is_none());
        let replacement = root.join("replacement");
        fs::write(&replacement, new).unwrap();
        fs::File::options()
            .write(true)
            .open(&replacement)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        fs::rename(replacement, &path).unwrap();
        let changed = digests.read(&path, new.len(), hash).unwrap().1;
        assert_eq!(changed.sha256, sha256_hex(new));
        assert_ne!(changed.blob, cold.blob);
        assert!(
            digests
                .read(&path, new.len(), None)
                .unwrap()
                .1
                .blob
                .is_none()
        );
        fs::remove_file(&path).unwrap();
        assert!(digests.read(&path, new.len(), hash).is_none());
    }
}
