mod reload;
mod retention;

pub(crate) use retention::sweep_expired_checkpoints_with_ttl;

use super::registry::CheckpointScope;
use super::{Record, digest, now_ms};
use crate::commit::fs_ops::{read_file_bytes_capped, retry_windows_sharing};
use agyrs_core::paths::{is_safe_private_storage_dir, resolve_plugin_data_dir};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::hash_map::RandomState;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File, OpenOptions};
use std::hash::BuildHasher;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use super::Session;

pub(super) enum ReadView {
    Changes,
    VerifyDelta,
}

pub const ENV_CHECKPOINT_MAX_BYTES: &str = "AGYRS_CHECKPOINT_MAX_BYTES";
pub const MIN_CHECKPOINT_MAX_BYTES: usize = 16 * 1024 * 1024;
pub const DEFAULT_CHECKPOINT_MAX_BYTES: usize = 128 * 1024 * 1024;
pub const MAX_CHECKPOINT_MAX_BYTES: usize = 1024 * 1024 * 1024;

pub(super) const SESSION_META_VERSION: u32 = 1;
const PERSISTENT_CHECKPOINT_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const PERIODIC_SWEEP_INTERVAL: Duration = Duration::from_secs(60);
const MAX_SESSION_RECORDS: usize = 512;
const SWEEP_STAMP_FILE: &str = ".sweep-stamp";
const DIRECTORY_LOCK: &str = ".directories.lock";
const SESSION_LEASE: &str = "session.lock";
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
    // Discarded (cleanly rolled-back) transactions and locked retired indices waiting for unlink.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub discarded: BTreeSet<u64>,
    #[serde(with = "labels_serde")]
    pub labels: BTreeMap<(PathBuf, String), u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) proofs: Vec<super::evidence::MarkProof>,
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

pub(super) fn configured_checkpoint_max_bytes() -> usize {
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

fn ensure_private_dir(path: &Path, canon_root: &Path) -> io::Result<()> {
    if !is_safe_private_storage_dir(path, canon_root) {
        return Err(io::Error::other(
            "Private checkpoint storage would fall inside this workspace",
        ));
    }
    ensure_real_dir(path)
}

fn open_lock(path: &Path) -> io::Result<File> {
    if fs::symlink_metadata(path).is_ok_and(|meta| !meta.is_file()) {
        return Err(io::Error::other("invalid checkpoint lock file"));
    }
    OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)
}

fn try_shared_existing(path: &Path) -> io::Result<Option<File>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return Err(io::Error::other("invalid checkpoint lock file")),
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    }
    let lease = File::open(path)?;
    lease.try_lock_shared()?;
    Ok(Some(lease))
}

pub(super) fn try_read_directories(dir: &Path) -> io::Result<Option<File>> {
    let root = dir
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| io::Error::other("missing checkpoint root"))?;
    try_shared_existing(&root.join(DIRECTORY_LOCK))
}

pub(super) fn try_read_lease(dir: &Path) -> io::Result<Option<File>> {
    match try_shared_existing(&dir.join(SESSION_LEASE))? {
        Some(lease) => Ok(Some(lease)),
        None => try_read_directories(dir),
    }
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

/// Sweeps orphaned temporary transactions and enforces persistent checkpoint retention.
pub(super) fn maybe_periodic_sweep_for_scope(scope: &CheckpointScope) {
    let Some(plugin_data) = resolve_plugin_data_dir() else {
        return;
    };
    let checkpoints_root = plugin_data.join("checkpoints");
    if let Some(_guard) = claim_periodic_sweep(&checkpoints_root) {
        let current_dir = checkpoints_root
            .join(&scope.workspace_key)
            .join(&scope.session_key);
        sweep_expired_checkpoints_with_ttl(
            &checkpoints_root,
            PERSISTENT_CHECKPOINT_TTL,
            Some(&current_dir),
        );
    }
}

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

pub(super) fn write_atomic_file(dir: &Path, target_name: &str, bytes: &[u8]) -> io::Result<()> {
    let seq = META_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!("{target_name}.tmp.{}-{seq}", std::process::id()));
    let mut file = OpenOptions::new().create_new(true).write(true).open(&tmp)?;
    if let Err(err) = file.write_all(bytes) {
        drop(file);
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    drop(file);
    let target = dir.join(target_name);
    if let Err(err) =
        retry_windows_sharing(|| agyrs_win32::win32::replace_file_posix(&tmp, &target))
    {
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
            ensure_private_dir(&plugin_data, canon_root)?;
            let checkpoints_root = plugin_data.join("checkpoints");
            let dir = checkpoints_root
                .join(&scope.workspace_key)
                .join(&scope.session_key);
            let session =
                Self::open_persistent_in(&dir, canon_root, configured_checkpoint_max_bytes())?;
            if let Some(_guard) = claim_periodic_sweep(&checkpoints_root) {
                sweep_expired_checkpoints_with_ttl(
                    &checkpoints_root,
                    PERSISTENT_CHECKPOINT_TTL,
                    Some(&session.dir),
                );
            }
            return Ok(session);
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

    pub(super) fn open_persistent_in(
        dir: &Path,
        canon_root: &Path,
        limit: usize,
    ) -> io::Result<Self> {
        let workspace = dir
            .parent()
            .ok_or_else(|| io::Error::other("missing checkpoint workspace"))?;
        let root = workspace
            .parent()
            .ok_or_else(|| io::Error::other("missing checkpoint root"))?;
        ensure_private_dir(root, canon_root)?;
        let directories = open_lock(&root.join(DIRECTORY_LOCK))?;
        directories.lock_shared()?;
        ensure_private_dir(workspace, canon_root)?;
        ensure_private_dir(dir, canon_root)?;
        let lease = open_lock(&dir.join(SESSION_LEASE))?;
        lease.lock_shared()?;
        // A live session pins only its own directory, even while waiting for a writer.
        drop(directories);
        let mut session = Session::persistent_unopened(dir, limit);
        session.owner = Some(lease);
        let _tx = session.acquire_tx_lock()?;
        session.reload_from_disk_locked()?;
        Ok(session)
    }

    pub(super) fn persistent_unopened(dir: &Path, limit: usize) -> Self {
        Session {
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
            discarded: Default::default(),
            pending: Default::default(),
            labels: Default::default(),
            proofs: Vec::new(),
            last_meta_bytes: Vec::new(),
        }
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
            discarded: Default::default(),
            pending: Default::default(),
            labels: Default::default(),
            proofs: Vec::new(),
            last_meta_bytes: Vec::new(),
        })
    }

    pub(crate) fn acquire_tx_lock(&self) -> io::Result<Option<File>> {
        if !self.persistent {
            return Ok(None);
        }
        let file = open_lock(&self.dir.join("tx.lock"))?;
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
            discarded: self.discarded_ids(),
            labels: self.labels.clone(),
            proofs: self.proofs.clone(),
            updated_at_ms: now_ms(),
        };
        let bytes = serde_json::to_vec(&meta)?;
        write_atomic_file(&self.dir, "meta.json", &bytes)?;
        self.last_meta_bytes = bytes;
        Ok(())
    }

    pub(crate) fn sync_persistent_locked(&mut self) -> io::Result<()> {
        if self.persistent && self.persistent_changed_locked()? {
            self.reload_from_disk_locked()?;
        }
        Ok(())
    }

    pub(super) fn persistent_changed_locked(&self) -> io::Result<bool> {
        let meta_path = self.dir.join("meta.json");
        let meta_changed = match retry_windows_sharing(|| fs::read(&meta_path)) {
            Ok(bytes) => bytes != self.last_meta_bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => !self.last_meta_bytes.is_empty(),
            Err(err) => return Err(err),
        };
        let missing_tail = self
            .records
            .back()
            .is_some_and(|r| !self.dir.join(format!("t{:03}.json", r.id)).exists());
        // A peer may have committed the next transaction just before a failed
        // meta.json replacement. Discover its durable index before allocating an id.
        let next = self
            .dir
            .join(format!("t{:03}.json", self.latest.saturating_add(1)));
        Ok(meta_changed || missing_tail || self.last_meta_bytes.is_empty() || next.try_exists()?)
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

    // PreToolUse and PostToolUse can be separate processes. A before image can
    // even reuse a blob from an old journal without changing any directory entry.
    pub(super) fn protect_external_snapshot(&mut self) -> io::Result<()> {
        if self.persistent {
            let meta: SessionMeta = serde_json::from_slice(&self.last_meta_bytes)?;
            if now_ms().saturating_sub(meta.updated_at_ms) > retention::EMPTY_GRACE.as_millis() / 2
            {
                self.write_meta_locked()?;
            }
        }
        Ok(())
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

    fn discarded_ids(&self) -> BTreeSet<u64> {
        let mut ids: BTreeSet<u64> = self
            .discarded
            .iter()
            .copied()
            .filter(|&id| id > self.floor && id <= self.latest)
            .collect();
        ids.extend(
            self.pending_deletions
                .keys()
                .filter_map(|name| parse_tx_filename(name))
                .filter(|&id| id > self.floor && id <= self.latest),
        );
        ids
    }

    // A transaction index is the durable reference to its blobs. If any unlink is
    // blocked, keep the blobs until all retired indices are gone, including on reload.
    fn clean_pending_deletions(&mut self) {
        for deleting_indices in [true, false] {
            let mut blocked = false;
            self.pending_deletions.retain(|name, size| {
                if parse_tx_filename(name).is_some() != deleting_indices {
                    return true;
                }
                let path = self.dir.join(name);
                match retry_windows_sharing(|| fs::remove_file(&path)) {
                    Err(err) if err.kind() != io::ErrorKind::NotFound => {
                        blocked = true;
                        true
                    }
                    _ => {
                        self.bytes -= *size;
                        false
                    }
                }
            });
            if blocked {
                break;
            }
        }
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
        self.pending.lock().remove(&id);
        if prune_labels {
            self.labels.retain(|_, v| *v != id);
            if id > self.floor && id <= self.latest {
                self.discarded.insert(id);
            }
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
                    .map(|h| {
                        blob_size_for(h)
                            .saturating_sub(self.pending_deletions.get(*h).copied().unwrap_or(0))
                    })
                    .sum::<usize>();
            if needed > self.limit {
                return Err(io::Error::other(format!(
                    "transaction exceeds {} journal limit",
                    format_byte_limit(self.limit)
                )));
            }
            if needed + self.pending_deletions.values().sum::<usize>() > self.limit {
                return Err(io::Error::other(
                    "checkpoint storage is waiting for locked files to be removed",
                ));
            }
            if self.bytes + needed <= self.limit && self.records.len() < MAX_SESSION_RECORDS {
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
                    if self.pending_deletions.contains_key(*hash) {
                        self.write_blob_if_missing(hash, bytes)?;
                    } else if path.exists() {
                        let reused = read_file_bytes_capped(&path, self.limit as u64)
                            .ok()
                            .is_some_and(|(existing, _)| {
                                digest(&existing).ok().as_deref() == Some(*hash)
                            });
                        if !reused {
                            if self.persistent {
                                write_atomic_file(&self.dir, hash, bytes)?;
                            } else {
                                return Err(io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    format!(
                                        "Checkpoint blob {hash} already exists with mismatched content"
                                    ),
                                ));
                            }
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
            // A retired index may have kept this content alive. Transfer its quota
            // charge back to live references only after the new index was written.
            if let Some(pending_size) = self.pending_deletions.remove(hash) {
                self.bytes -= pending_size;
            }
            let size = blob_size_for(hash);
            let (tracked_size, refs) = self.blobs.entry(hash.to_owned()).or_insert((size, 0));
            if *refs == 0 {
                self.bytes += *tracked_size;
            }
            *refs += 1;
        }
        self.records.push_back(record);
        // The index and its blobs are already complete. Reload repairs a lagging
        // meta.json from the index. Expiring here would delete recoverable history.
        if self.write_meta_locked().is_err() {
            self.last_meta_bytes.clear();
        }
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
    fn ttl_sweep_claim_excludes_reopen_until_old_directory_is_gone() {
        use crate::tests::{TestDir, isolated_plugin_data};
        use std::sync::mpsc;

        if !isolated_plugin_data::in_child() {
            return;
        }
        let dir = TestDir::new("ttl-claim");
        let root = dir.path().join("checkpoints");
        let ws = dir.path().join("ws");
        let session = root.join("workspace/session");
        fs::create_dir(&ws).unwrap();
        fs::create_dir_all(&session).unwrap();
        let stale = SessionMeta {
            version: SESSION_META_VERSION,
            latest: 0,
            floor: 0,
            labels: BTreeMap::new(),
            discarded: Default::default(),
            proofs: Vec::new(),
            updated_at_ms: 0,
        };
        fs::write(
            session.join("meta.json"),
            serde_json::to_vec(&stale).unwrap(),
        )
        .unwrap();
        let path = root.join(DIRECTORY_LOCK);
        let reader = open_lock(&session.join("tx.lock")).unwrap();
        reader.lock_shared().unwrap();
        let candidate = retention::Candidate::scan(&session).unwrap();
        let claim = || candidate.claim(&path);
        assert!(claim().is_err());
        drop(reader);

        let guard = claim().unwrap().expect("expired legacy session");
        assert!(open_lock(&path).unwrap().try_lock_shared().is_err());
        std::thread::scope(|scope| {
            let (started, ready) = mpsc::channel();
            let (opened, result) = mpsc::channel();
            let reopen = || Session::open_persistent_in(&session, &ws, 64 * 1024).unwrap();
            scope.spawn(move || {
                started.send(()).unwrap();
                let mut new_session = reopen();
                new_session.write_meta_locked().unwrap();
                opened.send(new_session).unwrap();
            });
            ready.recv().unwrap();
            assert!(matches!(
                result.recv_timeout(Duration::from_millis(100)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ));
            fs::remove_dir_all(&session).unwrap();
            drop(guard);
            let new_session = result.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(
                fs::read(session.join("meta.json")).unwrap(),
                new_session.last_meta_bytes
            );
            assert!(session.join("tx.lock").is_file());
        });
        assert!(claim().unwrap().is_none(), "must recheck the new metadata");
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

    #[test]
    fn store_record_evicts_oldest_when_max_session_records_is_reached() {
        let dir = std::env::temp_dir().join(format!(
            "ag-max-records-{}-{}",
            std::process::id(),
            now_ms() % 100_000
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut session = Session::open_in(&dir, DEFAULT_CHECKPOINT_MAX_BYTES).unwrap();
        let empty_blobs = HashMap::new();
        let empty_pre = HashMap::new();
        for id in 1..=(MAX_SESSION_RECORDS as u64 + 3) {
            let rec = Record {
                id,
                root: dir.clone(),
                ..Default::default()
            };
            session
                .store_record(rec, &empty_blobs, &empty_pre)
                .expect("store record");
        }
        assert_eq!(session.records.len(), MAX_SESSION_RECORDS);
        assert_eq!(session.records.front().map(|r| r.id), Some(4));
        drop(session);
        let _ = fs::remove_dir_all(&dir);
    }
}
