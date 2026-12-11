use super::registry::CheckpointScope;
use super::{Record, digest, now_ms};
use crate::commit::fs_ops::read_file_bytes_capped;
use agyrs_core::paths::{is_safe_private_storage_dir, resolve_plugin_data_dir};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::hash_map::RandomState;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::hash::BuildHasher;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use super::Session;

pub const ENV_CHECKPOINT_MAX_BYTES: &str = "AGYRS_CHECKPOINT_MAX_BYTES";
pub const MIN_CHECKPOINT_MAX_BYTES: usize = 16 * 1024 * 1024;
pub const DEFAULT_CHECKPOINT_MAX_BYTES: usize = 128 * 1024 * 1024;
pub const MAX_CHECKPOINT_MAX_BYTES: usize = 1024 * 1024 * 1024;

pub(super) const SESSION_META_VERSION: u32 = 1;
const PERSISTENT_CHECKPOINT_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const PERIODIC_SWEEP_INTERVAL: Duration = Duration::from_secs(60);
const SWEEP_STAMP_FILE: &str = ".sweep-stamp";
static META_TMP_SEQ: AtomicU64 = AtomicU64::new(1);
static LAST_SWEEP_AT: LazyLock<Mutex<HashMap<PathBuf, Instant>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn claim_periodic_sweep_in(
    state: &Mutex<HashMap<PathBuf, Instant>>,
    root: &Path,
    interval: Duration,
    now: Instant,
) -> bool {
    let mut guard = state.lock();
    if guard.len() > 256 {
        guard.retain(|_, ts| now.saturating_duration_since(*ts) < interval);
    }
    match guard.get(root) {
        Some(&prev) if now.saturating_duration_since(prev) < interval => false,
        _ => {
            guard.insert(root.to_path_buf(), now);
            true
        }
    }
}

fn claim_cross_process_sweep(root: &Path, interval: Duration) -> Option<File> {
    let stamp = root.join(SWEEP_STAMP_FILE);
    if let Ok(meta) = fs::symlink_metadata(&stamp) {
        if meta.file_type().is_symlink() || !meta.is_file() {
            return None;
        }
        if meta.len() > 0
            && meta
                .modified()
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|elapsed| elapsed < interval)
        {
            return None;
        }
    }
    let lock_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&stamp)
        .ok()?;
    if lock_file.try_lock().is_err() {
        return None;
    }
    if let Ok(meta) = lock_file.metadata()
        && meta.len() > 0
        && meta
            .modified()
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|elapsed| elapsed < interval)
    {
        return None;
    }
    if lock_file.metadata().is_ok_and(|m| m.len() == 0) {
        let _ = (&lock_file).write_all(b"1");
    } else {
        let _ = lock_file.set_modified(SystemTime::now());
    }
    Some(lock_file)
}

fn claim_periodic_sweep(root: &Path) -> Option<File> {
    if !claim_periodic_sweep_in(
        &LAST_SWEEP_AT,
        root,
        PERIODIC_SWEEP_INTERVAL,
        Instant::now(),
    ) {
        return None;
    }
    claim_cross_process_sweep(root, PERIODIC_SWEEP_INTERVAL)
}

mod labels_serde {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    #[derive(Serialize, Deserialize)]
    struct LabelEntry {
        root: PathBuf,
        label: String,
        id: u64,
    }

    pub fn serialize<S>(
        labels: &BTreeMap<(PathBuf, String), u64>,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let entries: Vec<LabelEntry> = labels
            .iter()
            .map(|((root, label), &id)| LabelEntry {
                root: root.clone(),
                label: label.clone(),
                id,
            })
            .collect();
        entries.serialize(serializer)
    }

    pub fn deserialize<'de, D>(
        deserializer: D,
    ) -> Result<BTreeMap<(PathBuf, String), u64>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let entries = Vec::<LabelEntry>::deserialize(deserializer)?;
        Ok(entries
            .into_iter()
            .map(|e| ((e.root, e.label), e.id))
            .collect())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SessionMeta {
    pub version: u32,
    pub latest: u64,
    pub floor: u64,
    #[serde(with = "labels_serde")]
    pub labels: BTreeMap<(PathBuf, String), u64>,
    pub updated_at_ms: u128,
}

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

fn ensure_real_dir(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    match builder.create(path) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err),
    }
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(io::Error::other(
            "checkpoint directory is not a real directory",
        ));
    }
    Ok(())
}

fn ensure_safe_dir_chain(base: &Path, tail: &[&str]) -> io::Result<PathBuf> {
    let mut cur = base.to_path_buf();
    ensure_real_dir(&cur)?;
    for seg in tail {
        cur.push(seg);
        ensure_real_dir(&cur)?;
    }
    Ok(cur)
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

fn is_session_dir_expired(session_dir: &Path, dir_meta: &fs::Metadata, ttl: Duration) -> bool {
    let meta_path = session_dir.join("meta.json");
    if let Ok(bytes) = fs::read(&meta_path)
        && let Ok(meta) = serde_json::from_slice::<SessionMeta>(&bytes)
    {
        return now_ms().saturating_sub(meta.updated_at_ms) > ttl.as_millis();
    }
    dir_meta
        .modified()
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|elapsed| elapsed > ttl)
}

pub(crate) fn sweep_expired_checkpoints_with_ttl(
    checkpoints_root: &Path,
    ttl: Duration,
    skip_dir: Option<&Path>,
) {
    let Ok(root_meta) = fs::symlink_metadata(checkpoints_root) else {
        return;
    };
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return;
    }
    let Ok(ws_entries) = fs::read_dir(checkpoints_root) else {
        return;
    };
    for ws_entry in ws_entries.flatten() {
        let ws_path = ws_entry.path();
        let Ok(ws_meta) = fs::symlink_metadata(&ws_path) else {
            continue;
        };
        if ws_meta.file_type().is_symlink() || !ws_meta.is_dir() {
            continue;
        }
        let Ok(sess_entries) = fs::read_dir(&ws_path) else {
            continue;
        };
        for sess_entry in sess_entries.flatten() {
            let sess_path = sess_entry.path();
            if skip_dir.is_some_and(|skip| skip == sess_path.as_path()) {
                continue;
            }
            let Ok(sess_meta) = fs::symlink_metadata(&sess_path) else {
                continue;
            };
            if sess_meta.file_type().is_symlink()
                || !sess_meta.is_dir()
                || !is_session_dir_expired(&sess_path, &sess_meta, ttl)
            {
                continue;
            }
            let lock_path = sess_path.join("tx.lock");
            let lock_file = match File::open(&lock_path) {
                Ok(file) => {
                    if file.try_lock().is_err() {
                        continue;
                    }
                    Some(file)
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => None,
                Err(_) => continue,
            };
            let still_expired = fs::symlink_metadata(&sess_path)
                .ok()
                .is_some_and(|m| is_session_dir_expired(&sess_path, &m, ttl));
            drop(lock_file);
            if still_expired {
                let _ = fs::remove_dir_all(&sess_path);
            }
        }
        let _ = fs::remove_dir(&ws_path);
    }
}

/// Sweeps orphaned temporary transaction directories and expired persistent checkpoint scopes (>7 days).
pub fn sweep_orphan_tx_dirs(workspace_root: &Path) {
    if let Some(store) = resolve_tx_store_dir() {
        let parent_ok = store.parent().is_none_or(|parent| {
            !fs::symlink_metadata(parent).is_ok_and(|m| m.file_type().is_symlink() || !m.is_dir())
        });
        if parent_ok
            && is_safe_private_storage_dir(&store, workspace_root)
            && let Ok(meta) = fs::symlink_metadata(&store)
            && !meta.file_type().is_symlink()
            && meta.is_dir()
            && let Some(_guard) = claim_cross_process_sweep(&store, PERIODIC_SWEEP_INTERVAL)
        {
            collect_orphans(&store);
        }
    }
    if let Some(plugin_data) = resolve_plugin_data_dir() {
        let checkpoints_root = plugin_data.join("checkpoints");
        if is_safe_private_storage_dir(&plugin_data, workspace_root)
            && is_safe_private_storage_dir(&checkpoints_root, workspace_root)
            && let Ok(meta) = fs::symlink_metadata(&checkpoints_root)
            && !meta.file_type().is_symlink()
            && meta.is_dir()
            && let Some(_guard) =
                claim_cross_process_sweep(&checkpoints_root, PERIODIC_SWEEP_INTERVAL)
        {
            sweep_expired_checkpoints_with_ttl(&checkpoints_root, PERSISTENT_CHECKPOINT_TTL, None);
        }
    }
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

fn write_atomic_file(dir: &Path, target_name: &str, bytes: &[u8]) -> io::Result<()> {
    let seq = META_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!("{target_name}.tmp.{}-{seq}", std::process::id()));
    let mut file = OpenOptions::new().create_new(true).write(true).open(&tmp)?;
    if let Err(err) = file.write_all(bytes) {
        drop(file);
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    drop(file);
    if let Err(err) = fs::rename(&tmp, dir.join(target_name)) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

fn parse_tx_filename(name: &str) -> Option<u64> {
    let stem = name.strip_prefix('t')?.strip_suffix(".json")?;
    if stem.is_empty() || !stem.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    stem.parse::<u64>().ok()
}

impl Session {
    #[cfg(test)]
    pub(super) fn open(root: &Path) -> io::Result<Self> {
        let (_, canon_root) = crate::commit::fs_ops::anchor_workspace_boundary(root);
        let scope = super::registry::resolve_scope(&canon_root, None);
        Self::open_for_scope(&canon_root, &scope)
    }

    pub(crate) fn open_for_scope(canon_root: &Path, scope: &CheckpointScope) -> io::Result<Self> {
        if let Some(plugin_data) = resolve_plugin_data_dir() {
            if !is_safe_private_storage_dir(&plugin_data, canon_root) {
                return Err(io::Error::other(
                    "Private checkpoint storage would fall inside this workspace",
                ));
            }
            let session_dir = ensure_safe_dir_chain(
                &plugin_data,
                &["checkpoints", &scope.workspace_key, &scope.session_key],
            )?;
            if !is_safe_private_storage_dir(&session_dir, canon_root) {
                return Err(io::Error::other(
                    "Private checkpoint storage would fall inside this workspace",
                ));
            }
            let checkpoints_root = plugin_data.join("checkpoints");
            if let Some(_guard) = claim_periodic_sweep(&checkpoints_root) {
                sweep_expired_checkpoints_with_ttl(
                    &checkpoints_root,
                    PERSISTENT_CHECKPOINT_TTL,
                    Some(&session_dir),
                );
            }
            return Self::open_persistent_in(&session_dir, configured_checkpoint_max_bytes());
        }

        let store = resolve_tx_store_dir()
            .ok_or_else(|| io::Error::other("private runtime directory unavailable"))?;
        if crate::commit::fs_ops::inside_writable_workspace(
            &agyrs_core::paths::canonicalize_best_effort(&store),
            canon_root,
        ) {
            return Err(io::Error::other(
                "private checkpoint storage would fall inside the workspace",
            ));
        }
        Self::open_in(&store, configured_checkpoint_max_bytes())
    }

    pub(crate) fn open_persistent_in(dir: &Path, limit: usize) -> io::Result<Self> {
        ensure_real_dir(dir)?;
        let tx_lock = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(dir.join("tx.lock"))?;
        tx_lock.lock()?;
        let mut session = Session {
            dir: dir.to_path_buf(),
            owner: None,
            persistent: true,
            limit,
            latest: 0,
            floor: 0,
            bytes: 0,
            records: Default::default(),
            blobs: Default::default(),
            pending_deletions: Default::default(),
            pending: Default::default(),
            labels: Default::default(),
            last_meta_bytes: Vec::new(),
        };
        session.reload_from_disk_locked()?;
        drop(tx_lock);
        Ok(session)
    }

    pub fn open_in(base: &Path, limit: usize) -> io::Result<Self> {
        let parent = base
            .parent()
            .ok_or_else(|| io::Error::other("invalid checkpoint directory"))?;
        private_dir(parent, true)?;
        private_dir(base, true)?;
        if let Some(_guard) = claim_periodic_sweep(base) {
            collect_orphans(base);
        }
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
            persistent: false,
            limit,
            latest: 0,
            floor: 0,
            bytes: 0,
            records: Default::default(),
            blobs: Default::default(),
            pending_deletions: Default::default(),
            pending: Default::default(),
            labels: Default::default(),
            last_meta_bytes: Vec::new(),
        })
    }

    pub(crate) fn acquire_tx_lock(&self) -> io::Result<Option<File>> {
        if !self.persistent {
            return Ok(None);
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(self.dir.join("tx.lock"))?;
        file.lock()?;
        Ok(Some(file))
    }

    pub(crate) fn write_meta_locked(&mut self) -> io::Result<()> {
        if !self.persistent {
            return Ok(());
        }
        let meta = SessionMeta {
            version: SESSION_META_VERSION,
            latest: self.latest,
            floor: self.floor,
            labels: self.labels.clone(),
            updated_at_ms: now_ms(),
        };
        let bytes = serde_json::to_vec(&meta)?;
        write_atomic_file(&self.dir, "meta.json", &bytes)?;
        self.last_meta_bytes = bytes;
        Ok(())
    }

    pub(crate) fn sync_persistent_locked(&mut self) -> io::Result<()> {
        if !self.persistent {
            return Ok(());
        }
        let meta_path = self.dir.join("meta.json");
        let meta_changed = match fs::read(&meta_path) {
            Ok(bytes) => bytes != self.last_meta_bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => !self.last_meta_bytes.is_empty(),
            Err(err) => return Err(err),
        };
        let missing_tail = self
            .records
            .back()
            .is_some_and(|r| !self.dir.join(format!("t{:03}.json", r.id)).exists());
        if meta_changed || missing_tail {
            self.reload_from_disk_locked()?;
        }
        Ok(())
    }

    pub(crate) fn reload_from_disk_locked(&mut self) -> io::Result<()> {
        let meta_path = self.dir.join("meta.json");
        let (meta_opt, raw_meta_bytes) = match fs::read(&meta_path) {
            Ok(bytes) => match serde_json::from_slice::<SessionMeta>(&bytes) {
                Ok(meta) if meta.version == SESSION_META_VERSION => (Some(meta), Some(bytes)),
                _ => (None, None),
            },
            Err(err) if err.kind() == io::ErrorKind::NotFound => (None, None),
            Err(err) => return Err(err),
        };

        let mut tx_files: Vec<(u64, PathBuf)> = Vec::new();
        for entry in fs::read_dir(&self.dir)?.flatten() {
            let name = entry.file_name();
            if let Some(s) = name.to_str()
                && let Some(id) = parse_tx_filename(s)
            {
                tx_files.push((id, entry.path()));
            }
        }
        tx_files.sort_by_key(|(id, _)| *id);

        let max_file_id = tx_files.iter().map(|(id, _)| *id).max().unwrap_or(0);
        let (latest, orig_floor, mut labels, mut meta_dirty) = match meta_opt {
            Some(meta) => {
                let dirty = max_file_id > meta.latest;
                (meta.latest.max(max_file_id), meta.floor, meta.labels, dirty)
            }
            None => (max_file_id, 0, BTreeMap::new(), true),
        };

        let mut safe_floor = orig_floor;
        let mut candidate_records: Vec<Record> = Vec::new();
        let mut verified_blobs: HashMap<String, Option<usize>> = HashMap::new();
        let mut broken_or_expired: Vec<(PathBuf, Option<Record>)> = Vec::new();

        for (id, path) in tx_files {
            if id <= safe_floor {
                let parsed = fs::read(&path)
                    .ok()
                    .and_then(|b| serde_json::from_slice::<Record>(&b).ok());
                broken_or_expired.push((path, parsed));
                continue;
            }
            let Ok(bytes) = fs::read(&path) else {
                safe_floor = safe_floor.max(id);
                broken_or_expired.push((path, None));
                continue;
            };
            if bytes.len() > self.limit {
                safe_floor = safe_floor.max(id);
                broken_or_expired.push((path, None));
                continue;
            }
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
                    let check = read_file_bytes_capped(&self.dir.join(hash), self.limit as u64)
                        .ok()
                        .and_then(|(blob_bytes, _)| {
                            (digest(&blob_bytes).ok().as_deref() == Some(hash))
                                .then_some(blob_bytes.len())
                        });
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
        let mut total_bytes: usize = self.pending_deletions.values().sum();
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

        for (tx_path, maybe_rec) in broken_or_expired {
            let _ = fs::remove_file(&tx_path);
            if let Some(rec) = maybe_rec {
                for hash in rec.blob_hashes() {
                    if !blobs.contains_key(hash) {
                        let _ = fs::remove_file(self.dir.join(hash));
                    }
                }
            }
        }

        self.latest = latest;
        self.floor = safe_floor;
        self.bytes = total_bytes;
        self.records = surviving;
        self.blobs = blobs;
        self.labels = labels;
        self.pending
            .retain(|id| self.records.iter().any(|r| r.id == *id));
        self.clean_pending_deletions();

        if meta_dirty {
            self.write_meta_locked()?;
        } else if let Some(raw) = raw_meta_bytes {
            self.last_meta_bytes = raw;
        }
        Ok(())
    }

    pub(crate) fn write_blob_if_missing(&self, hash: &str, bytes: &[u8]) -> io::Result<()> {
        let path = self.dir.join(hash);
        if path.exists() {
            if let Ok((existing, _)) = read_file_bytes_capped(&path, self.limit as u64)
                && digest(&existing).ok().as_deref() == Some(hash)
            {
                return Ok(());
            }
            return write_atomic_file(&self.dir, hash, bytes);
        }
        write_new(&path, bytes)
    }

    pub(crate) fn verify_pre_blob(&self, hash: &str) -> io::Result<Vec<u8>> {
        let path = self.dir.join(hash);
        let (bytes, _) = read_file_bytes_capped(&path, self.limit as u64).map_err(|err| {
            io::Error::other(format!("Pre-write checkpoint blob unavailable: {err:?}"))
        })?;
        if digest(&bytes)?.as_str() != hash {
            return Err(io::Error::other("Pre-write checkpoint blob hash mismatch"));
        }
        Ok(bytes)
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
        let _ = self.write_meta_locked();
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

    pub fn store(&mut self, cap: super::capture::Capture<'_>) -> io::Result<()> {
        let empty_pre = HashMap::new();
        self.store_record(cap.record, &cap.blobs, &empty_pre)
    }

    pub(crate) fn store_record(
        &mut self,
        mut record: Record,
        new_blobs: &HashMap<String, &[u8]>,
        pre_existing_sizes: &HashMap<String, usize>,
    ) -> io::Result<()> {
        let metadata = serde_json::to_vec(&record)?;
        record.disk_bytes = metadata.len();
        let hashes: BTreeSet<&str> = record
            .changes
            .iter()
            .flat_map(|c| [&c.before, &c.after])
            .filter_map(|img| match img {
                super::Image::File(hash) => Some(hash.as_str()),
                _ => None,
            })
            .collect();
        self.clean_pending_deletions();

        let blob_size_for = |hash: &str| -> usize {
            new_blobs
                .get(hash)
                .map(|b| b.len())
                .or_else(|| pre_existing_sizes.get(hash).copied())
                .unwrap_or(0)
        };

        loop {
            let needed: usize = record.disk_bytes
                + hashes
                    .iter()
                    .filter(|h| !self.blobs.contains_key(**h))
                    .map(|h| blob_size_for(h))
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
            self.expire_through_in_memory(id);
        }

        let mut added = Vec::new();
        let result = (|| {
            for hash in &hashes {
                if !self.blobs.contains_key(*hash)
                    && let Some(bytes) = new_blobs.get(*hash)
                {
                    let path = self.dir.join(hash);
                    if self.persistent && path.exists() {
                        let reused = read_file_bytes_capped(&path, self.limit as u64)
                            .ok()
                            .is_some_and(|(existing, _)| {
                                digest(&existing).ok().as_deref() == Some(*hash)
                            });
                        if !reused {
                            write_atomic_file(&self.dir, hash, bytes)?;
                        }
                    } else {
                        write_new(&path, bytes)?;
                        added.push(((*hash).to_owned(), bytes.len()));
                    }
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
            let size = blob_size_for(hash);
            let (tracked_size, refs) = self.blobs.entry(hash.to_owned()).or_insert((size, 0));
            if *refs == 0 {
                self.bytes += *tracked_size;
            }
            *refs += 1;
        }
        self.records.push_back(record);
        self.write_meta_locked()?;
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

    #[test]
    fn periodic_sweep_throttles_repeat_walks_per_root_until_interval_elapses() {
        let state = Mutex::new(HashMap::new());
        let root_a = PathBuf::from("root-a");
        let root_b = PathBuf::from("root-b");
        let t0 = Instant::now();
        let interval = Duration::from_secs(60);

        assert!(claim_periodic_sweep_in(&state, &root_a, interval, t0));
        assert!(!claim_periodic_sweep_in(
            &state,
            &root_a,
            interval,
            t0 + Duration::from_secs(30)
        ));
        assert!(claim_periodic_sweep_in(
            &state,
            &root_b,
            interval,
            t0 + Duration::from_secs(30)
        ));
        assert!(claim_periodic_sweep_in(
            &state,
            &root_a,
            interval,
            t0 + Duration::from_secs(60)
        ));
    }

    #[test]
    fn cross_process_sweep_stamp_allows_single_winner_and_throttles_repeat_callers() {
        let dir = std::env::temp_dir().join(format!(
            "ag-sweep-stamp-{}-{}",
            std::process::id(),
            now_ms() % 100_000
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let first = claim_cross_process_sweep(&dir, Duration::from_secs(60));
        assert!(first.is_some(), "first caller must claim the sweep lock");
        assert!(
            claim_cross_process_sweep(&dir, Duration::from_secs(60)).is_none(),
            "concurrent caller while locked must back off immediately"
        );
        drop(first);
        assert!(
            claim_cross_process_sweep(&dir, Duration::from_secs(60)).is_none(),
            "subsequent caller within interval must skip via fresh mtime"
        );
        assert!(
            claim_cross_process_sweep(&dir, Duration::ZERO).is_some(),
            "caller after interval elapses must be allowed to sweep again"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
