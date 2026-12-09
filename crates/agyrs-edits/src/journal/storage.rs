use super::{Session, now_ms};
use std::collections::hash_map::RandomState;
use std::fs::{self, File, OpenOptions};
use std::hash::BuildHasher;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const ENV_CHECKPOINT_MAX_BYTES: &str = "AGYRS_CHECKPOINT_MAX_BYTES";
pub const MIN_CHECKPOINT_MAX_BYTES: usize = 16 * 1024 * 1024;
pub const DEFAULT_CHECKPOINT_MAX_BYTES: usize = 128 * 1024 * 1024;
pub const MAX_CHECKPOINT_MAX_BYTES: usize = 1024 * 1024 * 1024;

pub(crate) fn parse_checkpoint_max_bytes(raw: Option<&str>) -> usize {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return DEFAULT_CHECKPOINT_MAX_BYTES;
    };
    match trimmed.parse::<usize>() {
        Ok(n) => n.clamp(MIN_CHECKPOINT_MAX_BYTES, MAX_CHECKPOINT_MAX_BYTES),
        Err(err) if *err.kind() == std::num::IntErrorKind::PosOverflow => MAX_CHECKPOINT_MAX_BYTES,
        Err(_) => DEFAULT_CHECKPOINT_MAX_BYTES,
    }
}

fn configured_checkpoint_max_bytes() -> usize {
    let raw = std::env::var(ENV_CHECKPOINT_MAX_BYTES).ok();
    parse_checkpoint_max_bytes(raw.as_deref())
}

fn format_byte_limit(bytes: usize) -> String {
    const MIB: usize = 1024 * 1024;
    const KIB: usize = 1024;
    if bytes >= MIB && bytes.is_multiple_of(MIB) {
        format!("{} MiB", bytes / MIB)
    } else if bytes >= KIB && bytes.is_multiple_of(KIB) {
        format!("{} KiB", bytes / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn private_dir(path: &Path, recursive: bool) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(recursive);
    builder.create(path)?;
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(io::Error::other(
            "checkpoint directory is not a real directory",
        ));
    }
    Ok(())
}

const ORPHAN_TX_GRACE: Duration = Duration::from_secs(60);
fn collect_orphans(base: &Path) {
    collect_orphans_with_grace(base, ORPHAN_TX_GRACE);
}

fn collect_orphans_with_grace(base: &Path, grace: Duration) {
    let Ok(entries) = fs::read_dir(base) else {
        return;
    };
    for item in entries.flatten() {
        let name = item.file_name();
        let Some((pid, salt)) = name.to_str().and_then(|s| s.split_once('-')) else {
            continue;
        };
        if pid.parse::<u32>().is_err()
            || salt.len() != 16
            || !salt.bytes().all(|b| b.is_ascii_hexdigit())
        {
            continue;
        }
        let path = item.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_dir()
            || meta.file_type().is_symlink()
            || !meta
                .modified()
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|d| d > grace)
        {
            continue;
        }
        // The OS releases this lease on process death; a live session holds it even during idle hours.
        match File::open(path.join("owner.lock")) {
            Ok(lease) => {
                if lease.try_lock().is_err() {
                    continue;
                }
                drop(lease);
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(_) => continue,
        }
        let _ = fs::remove_dir_all(path);
    }
}

fn resolve_tx_store_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .map(|base| base.join("agyrs").join("tx"))
}

/// Sweeps orphaned checkpoint transaction directories left by exited processes.
pub fn sweep_orphan_tx_dirs() {
    let Some(store) = resolve_tx_store_dir() else {
        return;
    };
    if let Some(parent) = store.parent()
        && fs::symlink_metadata(parent).is_ok_and(|m| m.file_type().is_symlink() || !m.is_dir())
    {
        return;
    }
    let Ok(meta) = fs::symlink_metadata(&store) else {
        return;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return;
    }
    collect_orphans(&store);
}

pub(super) fn write_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new().create_new(true).write(true).open(path)?;
    if let Err(err) = file.write_all(bytes) {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(err);
    }
    Ok(())
}

impl Session {
    pub fn open(root: &Path) -> io::Result<Self> {
        let store = resolve_tx_store_dir()
            .ok_or_else(|| io::Error::other("private runtime directory unavailable"))?;
        if crate::commit::fs_ops::inside_writable_workspace(
            &agyrs_core::paths::canonicalize_best_effort(&store),
            root,
        ) {
            return Err(io::Error::other(
                "private checkpoint storage would fall inside the workspace",
            ));
        }
        Self::open_in(&store, configured_checkpoint_max_bytes())
    }

    pub fn open_in(base: &Path, limit: usize) -> io::Result<Self> {
        let parent = base
            .parent()
            .ok_or_else(|| io::Error::other("invalid checkpoint directory"))?;
        private_dir(parent, true)?;
        private_dir(base, true)?;
        collect_orphans(base);
        let salt = RandomState::new().hash_one((std::process::id(), now_ms()));
        let dir = base.join(format!("{}-{salt:016x}", std::process::id()));
        private_dir(&dir, false)?;
        let owner = OpenOptions::new()
            .create_new(true)
            .write(true)
            .read(true)
            .open(dir.join("owner.lock"))?;
        owner.lock()?;
        Ok(Session {
            dir,
            owner: Some(owner),
            limit,
            latest: 0,
            floor: 0,
            bytes: 0,
            records: Default::default(),
            blobs: Default::default(),
            pending_deletions: Default::default(),
            pending: Default::default(),
            labels: Default::default(),
        })
    }

    // Locked files still consume the session quota. Keep their sizes separately
    // from live references and try unlinking again on the next store.
    fn clean_pending_deletions(&mut self) {
        self.pending_deletions
            .retain(|name, size| match fs::remove_file(self.dir.join(name)) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => true,
                _ => {
                    self.bytes -= *size;
                    false
                }
            });
    }

    pub fn remove_record(&mut self, id: u64) {
        self.remove_record_with_label_prune(id, true);
    }

    fn remove_record_with_label_prune(&mut self, id: u64, prune_labels: bool) {
        let Some(pos) = self.records.iter().position(|r| r.id == id) else {
            return;
        };
        let record = self.records.remove(pos).expect("record found");
        self.pending.remove(&id);
        if prune_labels {
            self.labels.retain(|_, v| *v != id);
        }
        self.pending_deletions
            .insert(format!("t{id:03}.json"), record.disk_bytes);
        for hash in record.blob_hashes() {
            let Some((_, refs)) = self.blobs.get_mut(hash) else {
                continue;
            };
            if *refs > 1 {
                *refs -= 1;
            } else if let Some((name, (size, _))) = self.blobs.remove_entry(hash) {
                self.pending_deletions.insert(name, size);
            }
        }
        self.clean_pending_deletions();
    }

    pub fn store(&mut self, mut cap: super::capture::Capture<'_>) -> io::Result<()> {
        let record = &mut cap.record;
        let metadata = serde_json::to_vec(record)?;
        record.disk_bytes = metadata.len();
        let hashes = record.blob_hashes();
        self.clean_pending_deletions();
        loop {
            let needed: usize = record.disk_bytes
                + hashes
                    .iter()
                    .filter(|h| !self.blobs.contains_key(**h))
                    .map(|h| cap.blobs[*h].len())
                    .sum::<usize>();
            if needed > self.limit {
                return Err(io::Error::other(format!(
                    "transaction exceeds {} journal limit",
                    format_byte_limit(self.limit)
                )));
            }
            if needed + self.pending_deletions.values().sum::<usize>() > self.limit
                || hashes
                    .iter()
                    .any(|hash| self.pending_deletions.contains_key(*hash))
            {
                return Err(io::Error::other(
                    "checkpoint storage is waiting for locked files to be removed",
                ));
            }
            if self.bytes + needed <= self.limit {
                break;
            }
            let id = self
                .records
                .front()
                .ok_or_else(|| io::Error::other("journal capacity exceeded"))?
                .id;
            // Preserve labels pointing at `id` until `expire_through(id)` promotes `id` to `floor`.
            self.remove_record_with_label_prune(id, false);
            self.expire_through(id);
        }
        let mut added = Vec::new();
        let result = (|| {
            for hash in &hashes {
                if !self.blobs.contains_key(*hash) {
                    let path = self.dir.join(hash);
                    write_new(&path, cap.blobs[*hash])?;
                    added.push(((*hash).to_owned(), cap.blobs[*hash].len()));
                }
            }
            write_new(&self.dir.join(format!("t{:03}.json", record.id)), &metadata)
        })();
        if let Err(err) = result {
            for (hash, size) in added {
                self.bytes += size;
                self.pending_deletions.insert(hash, size);
            }
            self.clean_pending_deletions();
            return Err(err);
        }
        self.bytes += record.disk_bytes;
        for hash in hashes {
            let (size, refs) = self
                .blobs
                .entry(hash.to_owned())
                .or_insert((cap.blobs[hash].len(), 0));
            if *refs == 0 {
                self.bytes += *size;
            }
            *refs += 1;
        }
        self.records.push_back(cap.record);
        Ok(())
    }
}

#[cfg(test)]
mod limit_tests {
    use super::*;

    #[test]
    fn parses_clamps_and_formats_checkpoint_byte_limits() {
        assert_eq!(
            parse_checkpoint_max_bytes(None),
            DEFAULT_CHECKPOINT_MAX_BYTES
        );
        assert_eq!(
            parse_checkpoint_max_bytes(Some("invalid")),
            DEFAULT_CHECKPOINT_MAX_BYTES
        );
        assert_eq!(
            parse_checkpoint_max_bytes(Some("1024")),
            MIN_CHECKPOINT_MAX_BYTES
        );
        assert_eq!(
            parse_checkpoint_max_bytes(Some("268435456")),
            256 * 1024 * 1024
        );
        assert_eq!(
            parse_checkpoint_max_bytes(Some("999999999999")),
            MAX_CHECKPOINT_MAX_BYTES
        );
        assert_eq!(
            parse_checkpoint_max_bytes(Some("999999999999999999999999999999")),
            MAX_CHECKPOINT_MAX_BYTES
        );
        assert_eq!(format_byte_limit(128 * 1024 * 1024), "128 MiB");
        assert_eq!(format_byte_limit(64 * 1024), "64 KiB");
        assert_eq!(format_byte_limit(1500), "1500 B");
    }

    #[test]
    fn collect_orphans_reclaims_unlocked_and_missing_lock_dirs_while_keeping_live_and_fresh() {
        let base = std::env::temp_dir().join(format!(
            "ag-tx-orphan-{}-{}",
            std::process::id(),
            now_ms() % 100_000
        ));
        fs::create_dir_all(&base).unwrap();

        let unlocked_dir = base.join("11111-0123456789abcdef");
        let missing_lock_dir = base.join("22222-0123456789abcdef");
        let live_dir = base.join("33333-0123456789abcdef");
        fs::create_dir_all(&unlocked_dir).unwrap();
        fs::create_dir_all(&missing_lock_dir).unwrap();
        fs::create_dir_all(&live_dir).unwrap();

        fs::write(unlocked_dir.join("owner.lock"), b"").unwrap();
        let live_lock = OpenOptions::new()
            .create_new(true)
            .write(true)
            .read(true)
            .open(live_dir.join("owner.lock"))
            .unwrap();
        live_lock.lock().unwrap();

        // Advance clock past a tiny grace window, then sweep.
        std::thread::sleep(Duration::from_millis(30));
        collect_orphans_with_grace(&base, Duration::from_millis(10));
        assert!(!unlocked_dir.exists(), "unlocked orphan dir must be swept");
        assert!(
            !missing_lock_dir.exists(),
            "orphan dir missing owner.lock past grace must be swept"
        );
        assert!(live_dir.exists(), "locked live tx dir must be preserved");

        // Fresh directory missing owner.lock within 60s grace must be preserved.
        let fresh_dir = base.join("44444-0123456789abcdef");
        fs::create_dir_all(&fresh_dir).unwrap();
        collect_orphans(&base);
        assert!(
            fresh_dir.exists(),
            "fresh dir within 60s grace must not be removed"
        );

        drop(live_lock);
        let _ = fs::remove_dir_all(&base);
    }
}
