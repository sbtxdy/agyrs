//! Rebuild live checkpoint history and reclaim retired records from persistent storage.

use super::{ReadView, SESSION_META_VERSION, Session, SessionMeta, parse_tx_filename};
use crate::commit::fs_ops::{CappedReadError, CreatedDirSpellings, read_file_bytes_capped};
use crate::journal::{Image, JournalSource, Record, digest};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

fn is_blob_name(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

// Only definite corruption/missing data can advance the history floor. A transient
// read failure aborts this refresh before it changes the previously usable history.
fn read_journal_file(path: &Path, limit: usize) -> io::Result<Option<Vec<u8>>> {
    match read_file_bytes_capped(path, limit as u64) {
        Ok((bytes, _)) => Ok(Some(bytes)),
        Err(CappedReadError::Io(err))
            if !matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::InvalidInput
            ) =>
        {
            Err(err)
        }
        Err(_) => Ok(None),
    }
}

// Older plan captures kept each caller's spelling for children of a new directory.
// Old Unicode lowercasing can sort a child before its parent. Visit by depth
// without changing journal order, and keep the recorded name if identity is unknown.
fn align_created_parents(record: &mut Record) {
    if record.source == JournalSource::Hook
        || !record
            .changes
            .iter()
            .any(|c| matches!(c.after, Image::Directory))
    {
        return;
    }
    let mut changes: Vec<_> = record.changes.iter_mut().collect();
    changes.sort_by_key(|change| change.after_path.components().count());
    let mut created = CreatedDirSpellings::default();
    for change in changes {
        match change.after {
            Image::Directory => created.record(&mut change.after_path),
            Image::File(_) | Image::Link(_) => created.align_parent(&mut change.after_path),
            Image::Absent => {}
        }
    }
    for (_, to) in &mut record.renames {
        created.align_parent(to);
    }
}

impl Session {
    pub(crate) fn reload_from_disk_locked(&mut self) -> io::Result<()> {
        self.load_records_locked(None)
    }

    pub(in crate::journal) fn load_records_locked(
        &mut self,
        read_view: Option<ReadView>,
    ) -> io::Result<()> {
        let meta_path = self.dir.join("meta.json");
        let (meta_opt, raw_meta_bytes) = match super::retry_windows_sharing(|| fs::read(&meta_path))
        {
            Ok(bytes) => match serde_json::from_slice::<SessionMeta>(&bytes) {
                Ok(meta) if meta.version == SESSION_META_VERSION => (Some(meta), Some(bytes)),
                _ => (None, None),
            },
            Err(err) if err.kind() == io::ErrorKind::NotFound => (None, None),
            Err(err) => return Err(err),
        };

        if read_view.is_some()
            && meta_opt.as_ref().is_none_or(|meta| {
                crate::journal::now_ms().saturating_sub(meta.updated_at_ms)
                    > super::PERSISTENT_CHECKPOINT_TTL.as_millis()
            })
        {
            return Err(io::Error::other(
                "Checkpoint expired or metadata unavailable",
            ));
        }
        let proofs = meta_opt
            .as_ref()
            .map(|meta| meta.proofs.clone())
            .unwrap_or_default();
        let mut tx_files: Vec<(u64, PathBuf)> = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            let name = entry.file_name();
            if let Some(s) = name.to_str()
                && let Some(id) = parse_tx_filename(s)
            {
                tx_files.push((id, entry.path()));
            }
        }
        tx_files.sort_by_key(|(id, _)| *id);

        let max_file_id = tx_files.iter().map(|(id, _)| *id).max().unwrap_or(0);
        let (latest, orig_floor, mut labels, discarded, mut meta_dirty) = match meta_opt {
            Some(meta) => {
                let dirty = max_file_id > meta.latest;
                (
                    meta.latest.max(max_file_id),
                    meta.floor,
                    meta.labels,
                    meta.discarded,
                    dirty,
                )
            }
            None => (max_file_id, 0, BTreeMap::new(), BTreeSet::new(), true),
        };

        let mut safe_floor = orig_floor;
        // Changes can report partial evidence across a gap. Verification and
        // rollback both require an unbroken tail of records or known discards.
        if !matches!(read_view, Some(ReadView::Changes)) && latest > orig_floor {
            let mut covered: Vec<u64> = tx_files
                .iter()
                .map(|(id, _)| *id)
                .chain(discarded.iter().copied())
                .filter(|&id| id > orig_floor && id <= latest)
                .collect();
            covered.sort_unstable();
            covered.dedup();
            let mut expected = latest;
            for &id in covered.iter().rev() {
                if id == expected {
                    expected -= 1;
                } else {
                    break;
                }
            }
            if expected > orig_floor {
                safe_floor = safe_floor.max(expected);
            }
        }
        let mut candidate_records: Vec<Record> = Vec::new();
        let mut verified_blobs: HashMap<String, Option<usize>> = HashMap::new();
        let mut broken_or_expired: Vec<(PathBuf, Option<Record>)> = Vec::new();

        for (id, path) in tx_files {
            let bytes = read_journal_file(&path, self.limit)?;
            if id <= safe_floor || discarded.contains(&id) {
                let parsed = bytes.and_then(|b| serde_json::from_slice::<Record>(&b).ok());
                broken_or_expired.push((path, parsed));
                continue;
            }
            let Some(bytes) = bytes else {
                safe_floor = safe_floor.max(id);
                broken_or_expired.push((path, None));
                continue;
            };
            let Ok(mut rec) = serde_json::from_slice::<Record>(&bytes) else {
                safe_floor = safe_floor.max(id);
                broken_or_expired.push((path, None));
                continue;
            };
            if rec.id != id {
                safe_floor = safe_floor.max(id);
                broken_or_expired.push((path, Some(rec)));
                continue;
            }
            rec.disk_bytes = bytes.len();

            let mut rec_broken = false;
            for hash in rec.blob_hashes() {
                let valid = if let Some(entry) = verified_blobs.get(hash) {
                    entry.is_some()
                } else {
                    let check = if is_blob_name(hash) {
                        match read_journal_file(&self.dir.join(hash), self.limit)? {
                            Some(bytes) if digest(&bytes)? == hash => Some(bytes.len()),
                            _ => None,
                        }
                    } else {
                        None
                    };
                    let ok = check.is_some();
                    verified_blobs.insert(hash.to_owned(), check);
                    ok
                };
                if !valid {
                    rec_broken = true;
                    break;
                }
            }
            if rec_broken {
                safe_floor = safe_floor.max(id);
                broken_or_expired.push((path, Some(rec)));
            } else {
                align_created_parents(&mut rec);
                candidate_records.push(rec);
            }
        }

        let mut surviving = VecDeque::new();
        for rec in candidate_records {
            if rec.id <= safe_floor {
                let path = self.dir.join(format!("t{:03}.json", rec.id));
                broken_or_expired.push((path, Some(rec)));
            } else {
                surviving.push_back(rec);
            }
        }

        let mut blobs: HashMap<String, (usize, usize)> = HashMap::new();
        let mut total_bytes: usize = 0;
        for rec in &surviving {
            total_bytes += rec.disk_bytes;
            for hash in rec.blob_hashes() {
                let size = verified_blobs.get(hash).and_then(|o| *o).unwrap_or(0);
                let entry = blobs.entry(hash.to_owned()).or_insert((size, 0));
                if entry.1 == 0 {
                    total_bytes += size;
                }
                entry.1 += 1;
            }
        }

        while total_bytes > self.limit {
            let Some(evicted) = surviving.pop_front() else {
                break;
            };
            safe_floor = safe_floor.max(evicted.id);
            total_bytes = total_bytes.saturating_sub(evicted.disk_bytes);
            for hash in evicted.blob_hashes() {
                if let Some((size, refs)) = blobs.get_mut(hash) {
                    if *refs > 1 {
                        *refs -= 1;
                    } else {
                        total_bytes = total_bytes.saturating_sub(*size);
                        blobs.remove(hash);
                    }
                }
            }
            let path = self.dir.join(format!("t{:03}.json", evicted.id));
            broken_or_expired.push((path, Some(evicted)));
        }

        let prev_label_len = labels.len();
        labels.retain(|_, anchor| *anchor >= safe_floor);
        if safe_floor > orig_floor || labels.len() != prev_label_len {
            meta_dirty = true;
        }

        // Another process may have retired the tombstone and reused its blob since our last refresh.
        self.pending_deletions.retain(|name, _| {
            !blobs.contains_key(name)
                && parse_tx_filename(name).is_none_or(|id| !surviving.iter().any(|r| r.id == id))
        });
        for (tx_path, maybe_rec) in broken_or_expired {
            if let Some(name) = tx_path.file_name().and_then(|name| name.to_str()) {
                self.pending_deletions.insert(
                    name.to_owned(),
                    fs::symlink_metadata(&tx_path).map_or(0, |m| m.len() as usize),
                );
            }
            if let Some(rec) = maybe_rec {
                for hash in rec.blob_hashes() {
                    if is_blob_name(hash) && !blobs.contains_key(hash) {
                        self.pending_deletions
                            .entry(hash.to_owned())
                            .or_insert_with(|| {
                                fs::symlink_metadata(self.dir.join(hash))
                                    .map_or(0, |m| m.len() as usize)
                            });
                    }
                }
            }
        }
        total_bytes += self.pending_deletions.values().sum::<usize>();

        self.latest = latest;
        self.floor = safe_floor;
        self.discarded = discarded
            .iter()
            .copied()
            .filter(|&id| id > safe_floor && id <= latest)
            .collect();
        self.bytes = total_bytes;
        self.records = surviving;
        self.blobs = blobs;
        self.labels = labels;
        self.proofs = proofs;
        self.pending
            .lock()
            .retain(|id| self.records.iter().any(|r| r.id == *id));
        if read_view.is_some() {
            self.last_meta_bytes = raw_meta_bytes.unwrap_or_default();
            return Ok(());
        }
        self.clean_pending_deletions();

        if meta_dirty || self.discarded_ids() != discarded {
            self.write_meta_locked()?;
        } else if let Some(raw) = raw_meta_bytes {
            self.last_meta_bytes = raw;
        }
        Ok(())
    }
}
